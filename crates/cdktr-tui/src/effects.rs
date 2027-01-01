/// Effects module handles side effects (I/O, network calls, etc.)
/// Effects are triggered by Actions and dispatch new Actions with results
use crate::actions::Action;
use crate::dispatcher::Dispatcher;
use crate::stores::{LogViewerStore, WorkflowsStore};
use cdktr_api::{
    LogQuery, PrincipalAPI,
    models::{ClientResponseMessage, WorkflowStatusUpdate},
    query_logs_paged,
};
use cdktr_core::{get_cdktr_setting, zmq_helpers::PrincipalConnection};
use cdktr_ipc::log_manager::{client::LogsClient, model::LogMessage};
use cdktr_workflow::Workflow;
use chrono::Utc;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::{self, JoinHandle};

/// Effects handler that executes side effects based on actions
pub struct Effects {
    dispatcher: Dispatcher,
    log_viewer_store: Option<LogViewerStore>,
    workflows_store: Option<WorkflowsStore>,
    connection: PrincipalConnection,
    /// Handle to the currently running live log tail task (if any)
    log_tail_handle: Mutex<Option<JoinHandle<()>>>,
}

impl Effects {
    pub fn new(dispatcher: Dispatcher) -> Self {
        let host = get_cdktr_setting!(CDKTR_PRINCIPAL_HOST);
        let port = get_cdktr_setting!(CDKTR_PRINCIPAL_PORT, usize);
        Self {
            dispatcher,
            log_viewer_store: None,
            workflows_store: None,
            connection: PrincipalConnection::new(&host, port),
            log_tail_handle: Mutex::new(None),
        }
    }

    pub fn set_log_viewer_store(&mut self, store: LogViewerStore) {
        self.log_viewer_store = Some(store);
    }

    pub fn set_workflows_store(&mut self, store: WorkflowsStore) {
        self.workflows_store = Some(store);
    }

    /// Spawn background tasks for status monitoring and workflow refresh
    pub fn spawn_background_tasks(&self) {
        self.spawn_workflow_refresh();
        self.spawn_status_monitor();
        self.spawn_workflow_status_monitor();
        self.spawn_agent_monitor();
    }

    /// Spawn a background task to monitor registered agents
    fn spawn_agent_monitor(&self) {
        let dispatcher = self.dispatcher.clone();
        let connection = self.connection.clone();
        let interval_ms = get_cdktr_setting!(CDKTR_TUI_STATUS_REFRESH_INTERVAL_MS, usize) as u64;

        task::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(interval_ms)).await;

                match fetch_registered_agents(connection.clone()).await {
                    Ok(agents) => {
                        dispatcher.dispatch(Action::RegisteredAgentsUpdated(agents));
                    }
                    Err(e) => {
                        log::debug!("Failed to fetch registered agents: {}", e);
                        // Don't dispatch error to avoid disrupting user experience
                    }
                }
            }
        });
    }

    /// Spawn a background task to monitor recent workflow statuses
    fn spawn_workflow_status_monitor(&self) {
        let dispatcher = self.dispatcher.clone();
        let connection = self.connection.clone();
        let interval_ms = get_cdktr_setting!(CDKTR_TUI_STATUS_REFRESH_INTERVAL_MS, usize) as u64;

        task::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(interval_ms)).await;

                match fetch_recent_workflow_statuses(connection.clone()).await {
                    Ok(status_updates) => {
                        dispatcher.dispatch(Action::RecentWorkflowStatusesUpdated(status_updates));
                    }
                    Err(e) => {
                        log::debug!("Failed to fetch recent workflow statuses: {}", e);
                        // Don't dispatch error to avoid disrupting user experience
                    }
                }
            }
        });
    }

    /// Spawn a background task to ping the principal and update status
    fn spawn_status_monitor(&self) {
        let dispatcher = self.dispatcher.clone();
        let connection = self.connection.clone();
        let interval_ms = get_cdktr_setting!(CDKTR_TUI_STATUS_REFRESH_INTERVAL_MS, usize) as u64;

        task::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(interval_ms)).await;
                let is_online = ping_principal(connection.clone()).await;
                dispatcher.dispatch(Action::PrincipalStatusUpdated(is_online));
            }
        });
    }

    /// Spawn a background task to refresh workflows periodically
    fn spawn_workflow_refresh(&self) {
        let dispatcher = self.dispatcher.clone();
        let connection = self.connection.clone();
        let interval_ms = get_cdktr_setting!(CDKTR_TUI_STATUS_REFRESH_INTERVAL_MS, usize) as u64;

        task::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(interval_ms)).await;

                log::debug!("Auto-refreshing workflows from principal...");
                match fetch_workflows_from_backend(connection.clone()).await {
                    Ok(workflows) => {
                        log::debug!("Auto-refresh: loaded {} workflows", workflows.len());
                        dispatcher.dispatch(Action::WorkflowListLoaded(workflows));
                    }
                    Err(e) => {
                        log::error!("Auto-refresh failed: {}", e);
                        // Don't dispatch error to avoid disrupting user experience
                    }
                }
            }
        });
    }
    /// Handle an action and execute any necessary side effects
    pub fn handle(&self, action: &Action) {
        match action {
            Action::RefreshWorkflows => {
                self.fetch_workflows();
            }
            Action::OpenLogViewer(_) => {
                // Viewer opens in query mode; make sure no stale tail is running
                self.stop_log_tail();
            }
            Action::CloseLogViewer => {
                self.stop_log_tail();
            }
            Action::ToggleLogMode => {
                // Store has already been reduced, so this reflects the new mode
                let live_workflow_id = self.log_viewer_store.as_ref().and_then(|store| {
                    let state = store.get_state();
                    if state.is_live_mode {
                        state.workflow_id
                    } else {
                        None
                    }
                });
                match live_workflow_id {
                    Some(workflow_id) => self.start_log_tail(workflow_id),
                    None => {
                        // Switched to query mode: stop tailing and run a query
                        self.stop_log_tail();
                        self.query_logs();
                    }
                }
            }
            Action::ExecuteLogQuery => {
                self.query_logs();
            }
            Action::ToggleVerboseLogging => {
                // In query mode, re-execute the log query with the new verbosity.
                // In live mode, the formatting of new lines is handled by the store.
                let is_live = self
                    .log_viewer_store
                    .as_ref()
                    .map(|store| store.get_state().is_live_mode)
                    .unwrap_or(false);
                if !is_live {
                    self.query_logs();
                }
            }

            // Future: handle other actions that require side effects
            // Action::StartWorkflow(id) => self.start_workflow(id),
            _ => {
                // Most actions don't require side effects
            }
        }
    }

    /// Fetch workflows from the backend via ZMQ
    fn fetch_workflows(&self) {
        let dispatcher = self.dispatcher.clone();
        let connection = self.connection.clone();

        task::spawn(async move {
            log::info!("Fetching workflows from backend...");
            let result = fetch_workflows_from_backend(connection).await;

            match result {
                Ok(workflows) => {
                    log::info!("Successfully loaded {} workflows", workflows.len());
                    dispatcher.dispatch(Action::WorkflowListLoaded(workflows));
                }
                Err(e) => {
                    log::error!("Failed to load workflows: {}", e);
                    dispatcher.dispatch(Action::WorkflowListLoadFailed(e));
                }
            }
        });
    }

    /// Start tailing logs for a workflow, replacing any existing tail
    fn start_log_tail(&self, workflow_id: String) {
        self.stop_log_tail();
        let dispatcher = self.dispatcher.clone();

        let handle = task::spawn(async move {
            log::info!("Starting log tail for workflow: {}", workflow_id);

            // Create a logs client and subscribe to the workflow
            let mut client = match LogsClient::new("tui".to_string(), &workflow_id).await {
                Ok(client) => client,
                Err(e) => {
                    log::error!("Failed to create logs client: {:?}", e);
                    return;
                }
            };
            let (tx, mut rx) = mpsc::channel::<LogMessage>(100);

            // Listen and forward within a single task so that aborting this
            // task tears down the subscription as well
            let forward = async {
                while let Some(log_msg) = rx.recv().await {
                    dispatcher.dispatch(Action::LogReceived(log_msg));
                }
            };
            tokio::select! {
                res = client.listen(tx, None) => {
                    if let Err(e) = res {
                        log::error!("Log listener error: {:?}", e);
                    }
                }
                _ = forward => {}
            }
        });

        *self.log_tail_handle.lock().unwrap() = Some(handle);
    }

    /// Stop the currently running log tail (if any)
    fn stop_log_tail(&self) {
        if let Some(handle) = self.log_tail_handle.lock().unwrap().take() {
            log::info!("Stopping log tail");
            handle.abort();
        }
    }

    /// Query logs from the backend based on time range
    fn query_logs(&self) {
        let dispatcher = self.dispatcher.clone();
        let connection = self.connection.clone();

        // Get time range and workflow_id from log viewer store
        let (start_ts, end_ts, workflow_id, verbose) =
            if let Some(ref store) = self.log_viewer_store {
                let state = store.get_state();
                let start_ts = state.start_time.timestamp_millis() as u64;
                let end_ts = state.end_time.timestamp_millis() as u64;
                (start_ts, end_ts, state.workflow_id.clone(), state.verbose)
            } else {
                // Fallback to default if store not set
                let end_time = Utc::now();
                let start_time = end_time - chrono::Duration::days(2);
                (
                    start_time.timestamp_millis() as u64,
                    end_time.timestamp_millis() as u64,
                    None,
                    false,
                )
            };

        task::spawn(async move {
            log::info!("Querying logs from {} to {}", start_ts, end_ts);

            match query_logs_from_backend(start_ts, end_ts, workflow_id, verbose, connection).await
            {
                Ok(logs) => {
                    log::info!("Successfully queried {} log entries", logs.len());
                    dispatcher.dispatch(Action::QueryLogsResult(logs));
                }
                Err(e) => {
                    log::error!("Failed to query logs: {}", e);
                    dispatcher.dispatch(Action::QueryLogsError(e));
                }
            }
        });
    }
}

/// Most log lines loaded into the log viewer by one query
const MAX_LOG_LINES: usize = 50_000;

/// Query logs from the backend (ZMQ calls to PrincipalAPI, one per page)
async fn query_logs_from_backend(
    start_ts: u64,
    end_ts: u64,
    workflow_id: Option<String>,
    verbose: bool,
    connection: PrincipalConnection,
) -> Result<Vec<String>, String> {
    let query = LogQuery {
        start_timestamp_ms: Some(start_ts),
        end_timestamp_ms: Some(end_ts),
        workflow_id,
        workflow_instance_id: None,
        verbose,
        limit: Some(MAX_LOG_LINES),
    };
    let mut logs = Vec::new();
    let more = query_logs_paged(&connection, query, |page| logs.extend(page))
        .await
        .map_err(|e| format!("Log query failed: {}", e))?;
    if more {
        logs.push(format!(
            "[showing the first {MAX_LOG_LINES} lines - narrow the time range to see later ones]"
        ));
    }
    Ok(logs)
}

/// Fetch workflows from the backend (ZMQ call to PrincipalAPI)
async fn fetch_workflows_from_backend(
    connection: PrincipalConnection,
) -> Result<Vec<Workflow>, String> {
    let msg = PrincipalAPI::ListWorkflowStore.into();

    match connection.request(msg).await {
        Ok(zmq_m) => {
            let payload = ClientResponseMessage::from(zmq_m).payload();

            log::debug!("Got payload from backend: {:?}", payload);

            let parsed_payload = serde_json::from_str::<HashMap<String, Workflow>>(&payload);

            // Parse JSON response
            match parsed_payload {
                Ok(workflows) => {
                    let workflow_list = workflows.into_values().collect();
                    Ok(workflow_list)
                }
                Err(e) => Err(format!("Failed to parse workflow data: {}", e)),
            }
        }
        Err(e) => Err(format!("ZMQ request failed: {}", e)),
    }
}

/// Ping the principal to check if it's online
async fn ping_principal(connection: PrincipalConnection) -> bool {
    connection.request(PrincipalAPI::Ping.into()).await.is_ok()
}

/// Fetch the latest status updates for recent workflows
async fn fetch_recent_workflow_statuses(
    connection: PrincipalConnection,
) -> Result<Vec<WorkflowStatusUpdate>, String> {
    let msg = PrincipalAPI::GetRecentWorkflowStatuses.into();
    match connection.request(msg).await {
        Ok(zmq_m) => {
            let payload = ClientResponseMessage::from(zmq_m).payload();

            match serde_json::from_str::<Vec<WorkflowStatusUpdate>>(&payload) {
                Ok(status_updates) => Ok(status_updates),
                Err(e) => Err(format!("Failed to parse status updates: {}", e)),
            }
        }
        Err(e) => Err(format!("ZMQ request failed: {}", e)),
    }
}

/// Fetch the list of registered agents
async fn fetch_registered_agents(
    connection: PrincipalConnection,
) -> Result<Vec<cdktr_api::models::AgentInfo>, String> {
    let msg = PrincipalAPI::GetRegisteredAgents.into();
    match connection.request(msg).await {
        Ok(zmq_m) => {
            let payload = ClientResponseMessage::from(zmq_m).payload();

            match serde_json::from_str::<Vec<cdktr_api::models::AgentInfo>>(&payload) {
                Ok(agents) => Ok(agents),
                Err(e) => Err(format!("Failed to parse agent info: {}", e)),
            }
        }
        Err(e) => Err(format!("ZMQ request failed: {}", e)),
    }
}

// Placeholder for future log fetching effect
// async fn fetch_logs_from_backend(workflow_id: &str, step_id: &str) -> Result<Vec<LogLine>, String> {
//     // TODO: Implement using PrincipalAPI::QueryLogs
//     Ok(Vec::new())
// }
