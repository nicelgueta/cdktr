/// This config file lists out all the default values for the main CDKTR env configs
/// All can be overridden by either an ENV var of the same name. Some can also be overridden
/// from the command line. These should only be primitive types
///
///

/// default log level
pub static CDKTR_LOG_LEVEL: &'static str = "INFO";

/// default max number of concurrent workflows an agent can handle
pub static CDKTR_AGENT_MAX_CONCURRENCY: usize = 5;

/// number of times to re-attempt a zmq request
pub static CDKTR_RETRY_ATTEMPTS: usize = 20;

/// default timeout for a zmq request
pub static CDKTR_DEFAULT_ZMQ_TIMEOUT_MS: usize = 3_000;

/// hostname of the principal instance
pub static CDKTR_PRINCIPAL_HOST: &'static str = "0.0.0.0";

/// default port of the principal instance
pub static CDKTR_PRINCIPAL_PORT: usize = 5561;

/// listening port for the principal log manager
pub static CDKTR_LOGS_LISTENING_PORT: usize = 5562;

/// publishing port for the principal log manager
pub static CDKTR_LOGS_PUBLISHING_PORT: usize = 5563;

/// Default workflow directory
pub static CDKTR_WORKFLOW_DIR: &'static str = "workflows";

/// Interval to refresh the workflow directory with any changes
/// useful for CICD environments where new workflows are added without
/// having to bounce any services
pub static CDKTR_WORKFLOW_DIR_REFRESH_FREQUENCY_S: usize = 60;

/// Interval at which the Scheduler should check whether
/// a workflow is ready to start
pub static CDKTR_SCHEDULER_START_POLL_FREQUENCY_MS: usize = 500;

/// Task queue persistence interval. Used in case of failure of the principal
/// so it can pick up where it left off. Stored in APP DATA directory.
pub static CDKTR_Q_PERSISTENCE_INTERVAL_MS: usize = 1000;

/// App data directory for cdktr instances
pub static CDKTR_APP_DATA_DIRECTORY: &'static str = "$HOME/.cdktr";

/// Path to the location of the main database for the principal instance
pub static CDKTR_DB_PATH: &'static str = "$HOME/.cdktr/app.db";

/// TUI refresh interval for principal status checks (in milliseconds)
pub static CDKTR_TUI_STATUS_REFRESH_INTERVAL_MS: usize = 1000;

/// Agent heartbeat timeout in milliseconds. If an agent hasn't sent a heartbeat
/// within this duration, any running workflows will be marked as CRASHED
pub static CDKTR_AGENT_HEARTBEAT_TIMEOUT_MS: usize = 30_000;

/// How long a workflow handed to an agent by FetchWorkflow stays leased to it
/// waiting for the agent's RUNNING status update. If no RUNNING arrives in time
/// (for example the fetch reply was lost) the workflow is put back on the queue.
pub static CDKTR_WORKFLOW_LEASE_TIMEOUT_MS: usize = 30_000;

/// Whether workflows that were running on an agent that timed out are put back
/// on the task queue (1) or only marked CRASHED (0).
pub static CDKTR_REQUEUE_CRASHED_WORKFLOWS: usize = 1;

/// How many times in a row a workflow may be re-queued after its agent timed
/// out. Stops a workflow that kills its agent from being retried forever. The
/// count resets when a run of the workflow finishes (COMPLETED or FAILED).
pub static CDKTR_MAX_CRASH_REQUEUES: usize = 3;

/// Maximum number of workflows waiting on the principal's task queue. RunTask
/// requests are rejected while it is full. Re-queued workflows are exempt, since
/// they were already accepted once.
pub static CDKTR_MAX_QUEUED_WORKFLOWS: usize = 10_000;

/// Maximum number of log messages an agent buffers for the principal. If it
/// fills up during an outage the oldest messages are dropped.
pub static CDKTR_AGENT_LOG_BUFFER_SIZE: usize = 10_000;

/// Maximum number of log rows the principal returns in one QueryLogs response.
/// Clients read larger results page by page.
pub static CDKTR_LOG_QUERY_MAX_ROWS: usize = 10_000;
