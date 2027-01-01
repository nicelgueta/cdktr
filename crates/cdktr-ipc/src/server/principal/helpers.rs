use std::collections::HashMap;
use std::time::{Duration, SystemTime};

use cdktr_api::models::{
    AgentInfo, ClientResponseMessage, LogPage, LogPageRequest, TaskStatusUpdate,
    WorkflowStatusUpdate,
};
use cdktr_core::{
    get_cdktr_setting, models::AgentMeta, models::RunStatus, utils::data_structures::AgentRegistry,
};
use cdktr_db::DBClient;
use cdktr_workflow::{Workflow, WorkflowStore};
use chrono::Utc;
/// API module to provide all of the principal message handling
/// utilities
///
use log::{debug, info, trace, warn};
use tokio::time::timeout;

use super::state::PrincipalState;
use crate::log_manager::{LogCursor, read_logs};

/// Longest a request for work is held open, whatever the client asks for
const MAX_FETCH_WAIT: Duration = Duration::from_secs(30);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// Any message from an agent counts as a sign of life: refresh its heartbeat
/// timestamp, registering it if the principal doesn't know it (e.g. after a
/// principal restart or after the agent was timed out).
pub async fn touch_agent(live_agents: &AgentRegistry, agent_id: &str) {
    let now = Utc::now().timestamp_micros();
    if live_agents.update_timestamp(agent_id, now).await.is_err() {
        let mut live_agents = live_agents.clone();
        live_agents
            .push(AgentMeta::new(agent_id.to_string(), now))
            .await
    }
}

pub async fn handle_list_workflows(workflows: &WorkflowStore) -> (ClientResponseMessage, usize) {
    (
        ClientResponseMessage::SuccessWithPayload(workflows.to_string().await),
        0,
    )
}

pub async fn handle_agent_task_status_update(
    state: &PrincipalState,
    task_id: String,
    task_instance_id: String,
    workflow_instance_id: String,
    status: RunStatus,
) -> (ClientResponseMessage, usize) {
    let item = TaskStatusUpdate::new(
        task_id,
        task_instance_id,
        workflow_instance_id,
        status.to_string(),
        now_ms(),
    );
    match state.record_task_status(item).await {
        Ok(()) => (ClientResponseMessage::Success, 0),
        Err(e) => (
            ClientResponseMessage::ServerError(format!("Failed to update task status: {e}")),
            0,
        ),
    }
}

/// Track which workflows are running where (for crash detection), release the
/// fetch lease once the agent confirms it is running, and record the status.
pub async fn handle_agent_workflow_status_update(
    state: &PrincipalState,
    agent_id: String,
    workflow_id: String,
    workflow_instance_id: String,
    status: RunStatus,
) -> (ClientResponseMessage, usize) {
    let running_delta = match status {
        RunStatus::RUNNING => {
            state.release_lease(&agent_id, &workflow_id);
            state
                .agent_workflows
                .lock()
                .await
                .entry(agent_id.clone())
                .or_default()
                .insert(workflow_instance_id.clone(), workflow_id.clone());
            Some(true)
        }
        RunStatus::COMPLETED | RunStatus::FAILED | RunStatus::CRASHED => {
            if !matches!(status, RunStatus::CRASHED) {
                state.reset_crash_requeues(&workflow_id);
            }
            // in case the RUNNING update never arrived
            state.release_lease(&agent_id, &workflow_id);
            let mut agent_wf_map = state.agent_workflows.lock().await;
            if let Some(workflows) = agent_wf_map.get_mut(&agent_id) {
                workflows.remove(&workflow_instance_id);
                if workflows.is_empty() {
                    agent_wf_map.remove(&agent_id);
                }
            }
            Some(false)
        }
        _ => None, // PENDING, WAITING, etc - no tracking needed
    };
    // the agent_workflows lock is released before touching the registry
    if let Some(up) = running_delta {
        let mut live_agents = state.live_agents.clone();
        if let Err(e) = live_agents.update_running_tasks(&agent_id, up).await {
            warn!(
                "Failed to update running tasks for agent {}: {}",
                agent_id,
                e.to_string()
            );
        }
    }

    let item = WorkflowStatusUpdate::new(
        workflow_id,
        workflow_instance_id,
        status.to_string(),
        now_ms(),
    );
    match state.record_workflow_status(item).await {
        Ok(()) => (ClientResponseMessage::Success, 0),
        Err(e) => (
            ClientResponseMessage::ServerError(format!("Failed to update workflow status: {e}")),
            0,
        ),
    }
}

/// handler to get the latest status updates for the 10 most recent workflows.
/// Answered from memory.
pub fn handle_get_recent_workflow_statuses(
    state: &PrincipalState,
) -> (ClientResponseMessage, usize) {
    let response = match serde_json::to_string(&state.recent_workflow_statuses(10)) {
        Ok(json) => ClientResponseMessage::SuccessWithPayload(json),
        Err(e) => ClientResponseMessage::ServerError(format!(
            "Failed to serialize status updates: {:?}",
            e
        )),
    };
    (response, 0)
}

/// Handler for log queries. Runs on the blocking pool with its own connection.
///
/// With `page`, responds with a [`LogPage`] of at most `page.limit` rows. Without
/// it (older clients), responds with a plain list. Either way no more than
/// `CDKTR_LOG_QUERY_MAX_ROWS` rows are read at once.
pub async fn handle_query_logs(
    db_client: DBClient,
    end_ts: Option<u64>,
    start_ts: Option<u64>,
    workflow_id: Option<String>,
    workflow_instance_id: Option<String>,
    verbose: bool,
    page: Option<LogPageRequest>,
) -> ClientResponseMessage {
    debug!("Fetching logs");
    let max_rows = get_cdktr_setting!(CDKTR_LOG_QUERY_MAX_ROWS, usize).max(1);
    let limit = page
        .as_ref()
        .map_or(max_rows, |p| p.limit.clamp(1, max_rows));
    let cursor = match page.as_ref().and_then(|p| p.cursor.as_deref()) {
        Some(c) => match c.parse::<LogCursor>() {
            Ok(c) => Some(c),
            Err(e) => return ClientResponseMessage::ClientError(e.to_string()),
        },
        None => None,
    };
    match read_logs(
        db_client,
        start_ts,
        end_ts,
        workflow_id,
        workflow_instance_id,
        limit,
        cursor,
    )
    .await
    {
        Ok((msgs, next)) => match {
            let mut logs: Vec<String> = msgs
                .into_iter()
                .map(|l| if verbose { l.format_full() } else { l.format() })
                .collect();
            if page.is_some() {
                serde_json::to_string(&LogPage {
                    logs,
                    next_cursor: next.map(|c| c.to_string()),
                })
            } else {
                if next.is_some() {
                    logs.push(format!(
                        "[output truncated at {limit} lines - narrow the query or upgrade the client to read more]"
                    ));
                }
                serde_json::to_string(&logs)
            }
        } {
            Ok(str_result) => ClientResponseMessage::SuccessWithPayload(str_result),
            Err(e) => ClientResponseMessage::ServerError(format!(
                "Failed to read logs from db: {}",
                e.to_string()
            )),
        },
        Err(e) => ClientResponseMessage::ServerError(format!(
            "Failed to read logs from db: {}",
            e.to_string()
        )),
    }
}

/// Handler to get all registered agents with their metadata
pub async fn handle_get_registered_agents(
    live_agents: AgentRegistry,
) -> (ClientResponseMessage, usize) {
    let agents = live_agents.get_all_agents().await;

    let agent_infos: Vec<AgentInfo> = agents
        .into_iter()
        .map(|agent| {
            AgentInfo::new(
                agent.agent_id(),
                agent.get_last_ping_ts(),
                agent.utilisation(),
            )
        })
        .collect();

    match serde_json::to_string(&agent_infos) {
        Ok(json) => (ClientResponseMessage::SuccessWithPayload(json), 0),
        Err(e) => (
            ClientResponseMessage::ServerError(format!("Failed to serialize agent info: {:?}", e)),
            0,
        ),
    }
}

/// handler for the principal to place a workflow task on the queue ready for pick-up by a worker.
/// A request carrying a token that was already accepted is acknowledged without queueing again.
pub async fn handle_run_task(
    state: &PrincipalState,
    workflow_id: &str,
    request_token: Option<String>,
) -> (ClientResponseMessage, usize) {
    if let Some(token) = &request_token {
        if state.is_duplicate_run(token) {
            info!("Ignoring duplicate RunTask for {workflow_id} (request {token})");
            return (ClientResponseMessage::Success, 0);
        }
    }
    if let Some(wf) = state.workflows.get(workflow_id).await {
        info!("Staging task -> {}", &workflow_id);
        let mut queue = state.task_queue.clone();
        if queue.try_put(wf, state.max_queued_workflows).await.is_err() {
            warn!(
                "Task queue is full ({} workflows) - rejecting {workflow_id}",
                state.max_queued_workflows
            );
            return (
                ClientResponseMessage::ServerError(format!(
                    "Task queue is full ({} workflows). Try again later",
                    state.max_queued_workflows
                )),
                0,
            );
        }
        if let Some(token) = request_token {
            state.remember_run(token);
        }
        info!("Current task queue size: {}", queue.size().await);
        (ClientResponseMessage::Success, 0)
    } else {
        info!(
            "No workflow found with id {}. Cannot stage task",
            workflow_id
        );
        (
            ClientResponseMessage::ClientError(format!(
                "No workflow exists with id {}",
                workflow_id
            )),
            0,
        )
    }
}

/// Hand the next queued workflow to `agent_id`. The workflow stays leased to
/// the agent until it reports RUNNING; if it doesn't in time (e.g. this reply
/// was lost), the lease monitor puts the workflow back on the queue.
pub async fn handle_fetch_task(
    state: &PrincipalState,
    agent_id: String,
) -> (ClientResponseMessage, usize) {
    // TODO: do something with the agent ID like this agent is allowed to
    // process this type of task
    let mut queue = state.task_queue.clone();
    if let Some(task) = queue.get().await {
        info!("Current task queue size: {}", queue.size().await);
        (lease_to_agent(state, agent_id, task), 0)
    } else {
        trace!("No task found - sending empty success to client");
        (ClientResponseMessage::Success, 0)
    }
}

/// Long-poll version of [`handle_fetch_task`]: if the queue is empty, wait up to
/// `wait` for a workflow to be queued before replying.
pub async fn handle_fetch_task_wait(
    state: PrincipalState,
    agent_id: String,
    wait: Duration,
) -> ClientResponseMessage {
    let mut queue = state.task_queue.clone();
    match timeout(wait.min(MAX_FETCH_WAIT), queue.get_wait()).await {
        Ok(workflow) => lease_to_agent(&state, agent_id, workflow),
        Err(_) => ClientResponseMessage::Success,
    }
}

fn lease_to_agent(
    state: &PrincipalState,
    agent_id: String,
    workflow: Workflow,
) -> ClientResponseMessage {
    info!(
        "Agent {agent_id} requested workflow | Sending workflow -> {}",
        workflow.name(),
    );
    let payload = workflow.to_string();
    state.add_lease(workflow, agent_id);
    ClientResponseMessage::SuccessWithPayload(payload)
}

/// Mark workflows as CRASHED and, if enabled, put them back on the task queue
/// (at most `CDKTR_MAX_CRASH_REQUEUES` times in a row per workflow).
/// `running` maps workflow_instance_id -> workflow_id.
pub async fn crash_workflows(state: &PrincipalState, running: HashMap<String, String>) {
    let requeue = get_cdktr_setting!(CDKTR_REQUEUE_CRASHED_WORKFLOWS, usize) != 0;
    let max_requeues = get_cdktr_setting!(CDKTR_MAX_CRASH_REQUEUES, usize);
    let timestamp_ms = now_ms();
    for (wf_instance_id, workflow_id) in running {
        let item = WorkflowStatusUpdate::new(
            workflow_id.clone(),
            wf_instance_id.clone(),
            RunStatus::CRASHED.to_string(),
            timestamp_ms,
        );
        if let Err(e) = state.record_workflow_status(item).await {
            log::error!("Failed to mark workflow instance {wf_instance_id} as CRASHED: {e}");
        }
        if requeue {
            match state.workflows.find(&workflow_id).await {
                Some(_) if !state.try_crash_requeue(&workflow_id, max_requeues) => warn!(
                    "Not re-queueing crashed workflow {workflow_id}: already re-queued {max_requeues} times in a row"
                ),
                Some(wf) => {
                    state.task_queue.clone().put_front(wf).await;
                    info!("Re-queued crashed workflow {workflow_id} (was {wf_instance_id})");
                }
                None => warn!(
                    "Cannot re-queue crashed workflow {workflow_id}: no longer in the workflow store"
                ),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cdktr_core::models::RunStatus;

    pub(crate) async fn test_state() -> PrincipalState {
        PrincipalState::new(
            WorkflowStore::from_dir("./test_artifacts/workflows")
                .await
                .unwrap(),
            DBClient::new(None).unwrap(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn test_fetch_task_no_tasks() {
        let state = test_state().await;
        assert_eq!(state.task_queue.size().await, 0);

        let (cli_msg, code) = handle_fetch_task(&state, "1234".to_string()).await;

        assert_eq!(state.task_queue.size().await, 0);
        assert_eq!(cli_msg, ClientResponseMessage::Success);
        assert_eq!(code, 0);
        assert!(state.leases.lock().unwrap().is_empty());
    }

    fn status(wf: &str, instance: &str, status: RunStatus, ts: u64) -> WorkflowStatusUpdate {
        WorkflowStatusUpdate::new(wf.to_string(), instance.to_string(), status.to_string(), ts)
    }

    fn recent(state: &PrincipalState) -> Vec<WorkflowStatusUpdate> {
        match handle_get_recent_workflow_statuses(state).0 {
            ClientResponseMessage::SuccessWithPayload(payload) => {
                serde_json::from_str(&payload).unwrap()
            }
            other => panic!("Expected SuccessWithPayload, got {:?}", other),
        }
    }

    /// Statuses from before a restart are loaded from the database, then
    /// updated in memory.
    #[tokio::test]
    async fn test_get_recent_workflow_statuses() {
        let db_client = DBClient::new(None).unwrap();
        db_client
            .batch_load(
                "workflow_run_status",
                vec![
                    status("workflow_1", "1a", RunStatus::RUNNING, 100),
                    // same millisecond: the later row wins
                    status("workflow_1", "1b", RunStatus::RUNNING, 200),
                    status("workflow_1", "1b", RunStatus::COMPLETED, 200),
                    status("workflow_2", "2a", RunStatus::FAILED, 150),
                ],
            )
            .await
            .expect("Failed to insert status updates");
        let state = PrincipalState::new(
            WorkflowStore::from_dir("./test_artifacts/workflows")
                .await
                .unwrap(),
            db_client,
        )
        .unwrap();
        assert_eq!(
            recent(&state),
            vec![
                status("workflow_1", "1b", RunStatus::COMPLETED, 200),
                status("workflow_2", "2a", RunStatus::FAILED, 150),
            ]
        );

        let newer = status("workflow_2", "2b", RunStatus::RUNNING, 300);
        state.record_workflow_status(newer.clone()).await.unwrap();
        // an out-of-date update doesn't replace a newer one
        let stale = status("workflow_2", "2a", RunStatus::CRASHED, 250);
        state.record_workflow_status(stale).await.unwrap();
        assert_eq!(recent(&state)[0], newer);
    }

    #[tokio::test]
    async fn test_get_recent_workflow_statuses_limit() {
        let state = test_state().await;
        assert!(recent(&state).is_empty());
        for i in 0..12 {
            state
                .record_workflow_status(status(&format!("wf{i}"), "i", RunStatus::RUNNING, i))
                .await
                .unwrap();
        }
        let rows = recent(&state);
        assert_eq!(rows.len(), 10);
        assert_eq!(rows[0].workflow_id(), "wf11");
    }

    /// Status updates reach the database through the status writer.
    #[tokio::test]
    async fn test_status_update_is_persisted() {
        let state = test_state().await;
        handle_agent_workflow_status_update(
            &state,
            "agent".to_string(),
            "wf".to_string(),
            "inst".to_string(),
            RunStatus::RUNNING,
        )
        .await;
        state.sync_statuses().await;
        let instance: String = state
            .db_client
            .lock_inner_client()
            .await
            .query_row(
                "SELECT workflow_instance_id FROM workflow_run_status",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(instance, "inst");
        assert_eq!(recent(&state)[0].workflow_instance_id(), "inst");
    }

    #[tokio::test]
    async fn test_crash_workflows_empty() {
        let state = test_state().await;
        crash_workflows(&state, HashMap::new()).await;
        assert_eq!(state.task_queue.size().await, 0);
    }

    #[tokio::test]
    async fn test_crash_workflows_unknown_workflow_is_not_requeued() {
        let state = test_state().await;
        let mut running = HashMap::new();
        running.insert("inst-1".to_string(), "not-in-store".to_string());
        crash_workflows(&state, running).await;
        assert_eq!(state.task_queue.size().await, 0);
        // still recorded as crashed
        assert_eq!(recent(&state)[0].status(), &RunStatus::CRASHED.to_string());
    }
}
