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
    pub status_writer: StatusWriter,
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
        Ok(Self {
            live_agents: AgentRegistry::new(),
            task_queue: AsyncQueue::new(),
            workflows,
            db_client,
            status_writer,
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
