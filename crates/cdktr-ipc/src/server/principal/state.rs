use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cdktr_api::models::{TaskStatusUpdate, WorkflowStatusUpdate};
use cdktr_core::{
    exceptions::GenericError,
    get_cdktr_setting,
    utils::data_structures::{AgentRegistry, AsyncQueue},
};
use cdktr_db::{DBClient, append_batch};
use cdktr_workflow::{Workflow, WorkflowStore};
use duckdb::Connection;
use log::{error, warn};
use tokio::sync::{Mutex, mpsc, oneshot};

/// How long a RunTask request token is remembered for duplicate detection.
const RUN_TOKEN_TTL: Duration = Duration::from_secs(600);

/// Maximum number of status records written to DuckDB in one append.
const STATUS_WRITE_BATCH: usize = 1000;

/// The latest status row of each workflow. Rows written in the same millisecond
/// are ordered by insertion.
const LATEST_STATUSES_QUERY: &str = "
    SELECT workflow_id, workflow_instance_id, CAST(status AS VARCHAR), timestamp_ms
    FROM workflow_run_status
    QUALIFY ROW_NUMBER() OVER (
        PARTITION BY workflow_id ORDER BY timestamp_ms DESC, rowid DESC
    ) = 1
";

fn load_latest_statuses(
    db_client: &DBClient,
) -> Result<HashMap<String, WorkflowStatusUpdate>, GenericError> {
    let db_err = |e: duckdb::Error| GenericError::DBError(e.to_string());
    let cnxn = db_client.new_connection()?;
    let mut stmt = cnxn.prepare(LATEST_STATUSES_QUERY).map_err(db_err)?;
    let rows = stmt
        .query_map([], |row| {
            Ok(WorkflowStatusUpdate::new(
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
            ))
        })
        .map_err(db_err)?;
    rows.map(|r| r.map(|s| (s.workflow_id().to_string(), s)).map_err(db_err))
        .collect()
}

/// A workflow handed to an agent by FetchWorkflow that hasn't been confirmed
/// with a RUNNING status update yet.
#[derive(Debug, Clone)]
pub struct Lease {
    pub workflow: Workflow,
    pub agent_id: String,
    pub expires: Instant,
}

/// State shared by the principal's request handlers and its background
/// monitors. Cheap to clone; every field is a shared handle.
#[derive(Clone)]
pub struct PrincipalState {
    pub live_agents: AgentRegistry,
    pub task_queue: AsyncQueue<Workflow>,
    pub workflows: WorkflowStore,
    pub db_client: DBClient,
    status_writer: StatusWriter,
    /// workflow_id -> its latest status. Loaded from the database at startup and
    /// kept current by `record_workflow_status`.
    latest_statuses: Arc<std::sync::Mutex<HashMap<String, WorkflowStatusUpdate>>>,
    /// agent_id -> (workflow_instance_id -> workflow_id) currently running on that agent
    pub agent_workflows: Arc<Mutex<HashMap<String, HashMap<String, String>>>>,
    pub leases: Arc<std::sync::Mutex<Vec<Lease>>>,
    /// RunTask request tokens already accepted, with when they were seen
    pub run_tokens: Arc<std::sync::Mutex<HashMap<String, Instant>>>,
    /// workflow_id -> times re-queued after a crash since a run last finished
    pub crash_requeues: Arc<std::sync::Mutex<HashMap<String, usize>>>,
    pub lease_timeout: Duration,
    /// RunTask is rejected while this many workflows are queued
    pub max_queued_workflows: usize,
}

impl PrincipalState {
    pub fn new(workflows: WorkflowStore, db_client: DBClient) -> Result<Self, GenericError> {
        let status_writer = StatusWriter::spawn(&db_client)?;
        let latest_statuses = load_latest_statuses(&db_client).unwrap_or_else(|e| {
            warn!("Could not load past workflow statuses - starting without them: {e}");
            HashMap::new()
        });
        Ok(Self {
            live_agents: AgentRegistry::new(),
            task_queue: AsyncQueue::new(),
            workflows,
            db_client,
            status_writer,
            latest_statuses: Arc::new(std::sync::Mutex::new(latest_statuses)),
            agent_workflows: Arc::new(Mutex::new(HashMap::new())),
            leases: Arc::new(std::sync::Mutex::new(Vec::new())),
            run_tokens: Arc::new(std::sync::Mutex::new(HashMap::new())),
            crash_requeues: Arc::new(std::sync::Mutex::new(HashMap::new())),
            max_queued_workflows: get_cdktr_setting!(CDKTR_MAX_QUEUED_WORKFLOWS, usize),
            lease_timeout: Duration::from_millis(get_cdktr_setting!(
                CDKTR_WORKFLOW_LEASE_TIMEOUT_MS,
                usize
            ) as u64),
        })
    }

    /// Make `status` the latest of its workflow (unless a newer one is known)
    /// and queue it to be written to the database.
    pub async fn record_workflow_status(
        &self,
        status: WorkflowStatusUpdate,
    ) -> Result<(), GenericError> {
        {
            let mut latest = self
                .latest_statuses
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match latest.get_mut(status.workflow_id()) {
                Some(known) if known.timestamp_ms() > status.timestamp_ms() => {}
                Some(known) => *known = status.clone(),
                None => {
                    latest.insert(status.workflow_id().to_string(), status.clone());
                }
            }
        }
        self.status_writer
            .write(StatusRecord::Workflow(status))
            .await
    }

    /// Queue a task status to be written to the database.
    pub async fn record_task_status(&self, status: TaskStatusUpdate) -> Result<(), GenericError> {
        self.status_writer.write(StatusRecord::Task(status)).await
    }

    /// Latest status of the `limit` most recently updated workflows, newest first.
    pub fn recent_workflow_statuses(&self, limit: usize) -> Vec<WorkflowStatusUpdate> {
        let mut statuses: Vec<WorkflowStatusUpdate> = self
            .latest_statuses
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        statuses.sort_by_key(|s| std::cmp::Reverse(s.timestamp_ms()));
        statuses.truncate(limit);
        statuses
    }

    /// Wait until every status recorded so far is in the database.
    #[cfg(test)]
    pub async fn sync_statuses(&self) {
        self.status_writer.sync().await.unwrap()
    }

    /// Record that `workflow` was handed to `agent_id` and is awaiting RUNNING.
    pub fn add_lease(&self, workflow: Workflow, agent_id: String) {
        self.leases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Lease {
                workflow,
                agent_id,
                expires: Instant::now() + self.lease_timeout,
            });
    }

    /// Release the oldest lease of `workflow_id` held by `agent_id`, if any.
    pub fn release_lease(&self, agent_id: &str, workflow_id: &str) -> bool {
        let mut leases = self.leases.lock().unwrap_or_else(|e| e.into_inner());
        match leases
            .iter()
            .position(|l| l.agent_id == agent_id && l.workflow.id() == workflow_id)
        {
            Some(ix) => {
                leases.remove(ix);
                true
            }
            None => false,
        }
    }

    /// Remove and return all leases that expired before `now`.
    pub fn take_expired_leases(&self, now: Instant) -> Vec<Lease> {
        let mut leases = self.leases.lock().unwrap_or_else(|e| e.into_inner());
        let (expired, live): (Vec<Lease>, Vec<Lease>) =
            leases.drain(..).partition(|l| l.expires <= now);
        *leases = live;
        expired
    }

    /// Count a crash re-queue of `workflow_id`. Returns false, without
    /// counting, if it has already been re-queued `max` times.
    pub fn try_crash_requeue(&self, workflow_id: &str, max: usize) -> bool {
        let mut counts = self
            .crash_requeues
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let count = counts.entry(workflow_id.to_string()).or_insert(0);
        if *count >= max {
            return false;
        }
        *count += 1;
        true
    }

    /// Forget past crashes of `workflow_id`, because a run of it finished.
    pub fn reset_crash_requeues(&self, workflow_id: &str) {
        self.crash_requeues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(workflow_id);
    }

    /// Returns true if `token` was already accepted (and not yet forgotten).
    pub fn is_duplicate_run(&self, token: &str) -> bool {
        let mut tokens = self.run_tokens.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        tokens.retain(|_, seen| now.duration_since(*seen) < RUN_TOKEN_TTL);
        tokens.contains_key(token)
    }

    pub fn remember_run(&self, token: String) {
        self.run_tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(token, Instant::now());
    }
}

pub enum StatusRecord {
    Workflow(WorkflowStatusUpdate),
    Task(TaskStatusUpdate),
    /// Acknowledged once every record sent before it has been written.
    #[allow(dead_code)]
    Sync(oneshot::Sender<()>),
}

/// Writes workflow and task status records to DuckDB on a dedicated thread
/// with its own connection, so request handlers only enqueue and return.
#[derive(Clone)]
pub struct StatusWriter {
    tx: mpsc::Sender<StatusRecord>,
}

impl StatusWriter {
    pub fn spawn(db_client: &DBClient) -> Result<Self, GenericError> {
        let cnxn = db_client.new_connection()?;
        let (tx, rx) = mpsc::channel(10_000);
        std::thread::Builder::new()
            .name("cdktr-status-writer".to_string())
            .spawn(move || status_writer_loop(cnxn, rx))
            .map_err(|e| {
                GenericError::RuntimeError(format!("Failed to start status writer: {e}"))
            })?;
        Ok(Self { tx })
    }

    pub async fn write(&self, record: StatusRecord) -> Result<(), GenericError> {
        self.tx
            .send(record)
            .await
            .map_err(|_| GenericError::RuntimeError("Status writer has stopped".to_string()))
    }

    /// Wait until everything written so far is in the database.
    #[allow(dead_code)] // used by tests; handy for read-after-write callers
    pub async fn sync(&self) -> Result<(), GenericError> {
        let (ack_tx, ack_rx) = oneshot::channel();
        self.write(StatusRecord::Sync(ack_tx)).await?;
        ack_rx
            .await
            .map_err(|_| GenericError::RuntimeError("Status writer has stopped".to_string()))
    }
}

fn status_writer_loop(cnxn: Connection, mut rx: mpsc::Receiver<StatusRecord>) {
    while let Some(first) = rx.blocking_recv() {
        let mut workflows = Vec::new();
        let mut tasks = Vec::new();
        let mut acks = Vec::new();
        let mut next = Some(first);
        while let Some(record) = next.take() {
            match record {
                StatusRecord::Workflow(w) => workflows.push(w),
                StatusRecord::Task(t) => tasks.push(t),
                StatusRecord::Sync(ack) => acks.push(ack),
            }
            if workflows.len() + tasks.len() >= STATUS_WRITE_BATCH {
                break;
            }
            next = rx.try_recv().ok();
        }
        if !workflows.is_empty() {
            let n = workflows.len();
            if append_batch(&cnxn, "workflow_run_status", workflows).is_err() {
                error!("Failed to write {n} workflow status update(s) to the database");
            }
        }
        if !tasks.is_empty() {
            let n = tasks.len();
            if append_batch(&cnxn, "task_run_status", tasks).is_err() {
                error!("Failed to write {n} task status update(s) to the database");
            }
        }
        for ack in acks {
            let _ = ack.send(());
        }
    }
    warn!("Status writer stopped");
}
