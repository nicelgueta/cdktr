use async_trait::async_trait;
use cdktr_api::PrincipalAPI;
use cdktr_api::models::ClientResponseMessage;
use cdktr_core::exceptions::GenericError;
use cdktr_core::get_cdktr_setting;
use cdktr_core::zmq_helpers::PrincipalConnection;
use cdktr_workflow::Workflow;
use chrono::{DateTime, Utc};
use cron::Schedule;
use log::{debug, error, info, warn};
use std::collections::{BinaryHeap, HashMap};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, Notify};
use tokio::time::{sleep, timeout};

use crate::traits::EventListener;

/// Longest the scheduler sleeps before checking the clock again. Sleeps are
/// measured on the monotonic clock, so this bounds how late a run can be after
/// the system clock is changed or the machine is suspended.
const MAX_SLEEP: Duration = Duration::from_secs(10);

/// Main scheduling component. This component has an internal task queue for tasks
/// that are to be scheduled within the next poll interval.
/// There are two main loops that this component runs.
/// The first sleeps until the first item in the queue is due, or until the second
/// loop changes the queue. Once time, the scheduler dequeues the task and sends it to the taskmanager.
/// The second loop runs on a separate thread (because currently cannot find a way
/// to read diesel async) to poll the DB for schedules and when it finds flows that
/// are supposed to start within the next poll interval it queues them in order of
/// earliest to latest
/// All mutable scheduler state lives behind one lock so the run loop and the
/// refresh loop can never take locks in different orders (and deadlock).
struct SchedulerState {
    workflows: HashMap<String, Workflow>,
    /// min-heap via negated unix-millis start time
    queue: BinaryHeap<(i64, String)>,
    /// the queue head that was last logged, so each upcoming run is logged once
    last_logged: Option<(i64, String)>,
}
impl SchedulerState {
    /// Pops the head of the queue if it is due.
    fn pop_if_due(&mut self, now_millis: i64) -> Option<String> {
        let (neg_ts, _) = self.queue.peek()?;
        if -*neg_ts <= now_millis {
            self.queue.pop().map(|(_, id)| id)
        } else {
            None
        }
    }

    /// How long until the head of the queue is due, up to `MAX_SLEEP`.
    fn time_to_next(&self, now_millis: i64) -> Duration {
        match self.queue.peek() {
            Some((neg_ts, _)) => {
                Duration::from_millis((-*neg_ts - now_millis).max(0) as u64).min(MAX_SLEEP)
            }
            None => MAX_SLEEP,
        }
    }

    fn log_next_once(&mut self) {
        if let Some(top) = self.queue.peek() {
            if self.last_logged.as_ref() != Some(top) {
                info!(
                    "Next task `{}` scheduled to run:  {}",
                    top.1,
                    DateTime::from_timestamp_millis(-top.0)
                        .map(|dt| dt.to_rfc2822())
                        .unwrap_or_else(|| "<invalid time>".to_string())
                );
                self.last_logged = Some(top.clone());
            }
        }
    }
}

#[derive(Clone)]
pub struct Scheduler {
    state: Arc<Mutex<SchedulerState>>,
    connection: PrincipalConnection,
    /// wakes the run loop when a refresh has replaced the queue
    queue_changed: Arc<Notify>,
}

#[async_trait]
impl EventListener for Scheduler {
    async fn start_listening(&mut self) -> Result<(), GenericError> {
        loop {
            let workflow_id = loop {
                let sleep_for = {
                    let mut state = self.state.lock().await;
                    let now = Utc::now().timestamp_millis();
                    if let Some(id) = state.pop_if_due(now) {
                        break id;
                    }
                    state.log_next_once();
                    state.time_to_next(now)
                }; // release the lock before sleeping
                let _ = timeout(sleep_for, self.queue_changed.notified()).await;
            };
            info!("Staging scheduled task: {}", &workflow_id);
            // one failed run (e.g. the task queue is full) must not end all
            // scheduling; the workflow is tried again at its next run time
            if let Err(e) = self.run_workflow(&workflow_id).await {
                error!("Failed to start scheduled workflow {workflow_id}: {e}");
            }

            // add the next run of the same workflow back to priority queue
            let mut state = self.state.lock().await;
            // a refresh while the run was being sent may already have re-queued it
            if state.queue.iter().any(|(_, id)| id == &workflow_id) {
                continue;
            }
            let cron = match state.workflows.get(&workflow_id).and_then(|w| w.cron()) {
                Some(cron) => cron.clone(),
                None => continue,
            };
            match Self::next_run_from_cron(&cron, Ok(Utc::now())) {
                // invert the timestamp to make a min heap
                Ok(next_run) => state
                    .queue
                    .push((-next_run.timestamp_millis(), workflow_id)),
                // e.g. a cron limited to a year that has passed
                Err(e) => warn!("Workflow {workflow_id} will not be scheduled again: {e}"),
            }
        }
    }

    async fn run_workflow(&mut self, workflow_id: &str) -> Result<(), GenericError> {
        let msg = PrincipalAPI::run_task(workflow_id).into();
        let response = self.connection.request(msg).await?;
        match ClientResponseMessage::from(response) {
            ClientResponseMessage::Success => Ok(()),
            other => Err(GenericError::WorkflowError(format!(
                "Failed to start workflow {}. Response from principal: {}",
                workflow_id,
                other.to_string()
            ))),
        }
    }
}
impl Scheduler {
    /// `connection` is how the scheduler reaches the principal. When the
    /// scheduler runs inside the principal process this should be an
    /// in-process connection (see [`PrincipalConnection::in_process`]).
    pub async fn new(connection: PrincipalConnection) -> Result<Self, GenericError> {
        let workflows = Self::get_workflows(&connection).await?;
        let workflows_len = workflows.len();
        info!(
            "Scheduler found {} workflows with active schedules",
            workflows_len
        );
        let queue = Self::build_schedule_queue(&workflows);
        if queue.is_empty() {
            return Err(GenericError::NoDataException(
                "No workflows have valid schedules. Scheduler cannot run".to_string(),
            ));
        };
        Ok(Self {
            state: Arc::new(Mutex::new(SchedulerState {
                workflows,
                queue,
                last_logged: None,
            })),
            connection,
            queue_changed: Arc::new(Notify::new()),
        })
    }

    /// Build the schedules using a min-heap so that we always are looking at the latest schedule.
    /// Workflows whose schedule can't be worked out are logged and left out, so
    /// that one bad definition doesn't stop the others from running.
    fn build_schedule_queue(workflows: &HashMap<String, Workflow>) -> BinaryHeap<(i64, String)> {
        let mut heap = BinaryHeap::with_capacity(workflows.len());
        for (workflow_id, workflow) in workflows.iter() {
            let Some(cron) = workflow.cron() else {
                continue;
            };
            match Self::next_run_from_cron(cron, workflow.start_time_utc()) {
                // invert the timestamp to make a min heap
                Ok(next_run) => heap.push((-next_run.timestamp_millis(), workflow_id.clone())),
                Err(e) => warn!("Not scheduling workflow {workflow_id}: {e}"),
            }
        }
        heap
    }

    fn next_run_from_cron(
        cron: &String,
        start_time: Result<DateTime<Utc>, GenericError>,
    ) -> Result<DateTime<Utc>, GenericError> {
        let schedule = Schedule::from_str(cron).map_err(|e| {
            GenericError::ParseError(format!(
                "Schedule {} is not a valid crontab. Error: {}",
                cron,
                e.to_string()
            ))
        })?;
        let now = Utc::now();
        let start_time = start_time?;
        let actual_start = if start_time > now { start_time } else { now };
        let next_run = match schedule.after(&actual_start).next() {
            Some(dt) => Ok(dt),
            None => Err(GenericError::RuntimeError(format!(
                "Schedule {cron} has no future run times"
            ))),
        }?;
        Ok(next_run)
    }

    async fn get_workflows(
        connection: &PrincipalConnection,
    ) -> Result<HashMap<String, Workflow>, GenericError> {
        let msg = PrincipalAPI::ListWorkflowStore.into();
        let response = connection.request(msg).await?;
        match ClientResponseMessage::from(response) {
            ClientResponseMessage::SuccessWithPayload(wfs) => {
                serde_json::from_str(&wfs).map_err(|e| {
                    GenericError::ParseError(format!(
                        "Failed to read workflows from principal message. Not valid JSON: {}",
                        e.to_string()
                    ))
                })
            }
            other => Err(GenericError::WorkflowError(other.to_string())),
        }
    }

    pub async fn spawn_refresh_loop(&self) {
        info!("Spawning scheduler workflow refresh loop");
        let scheduler_ptr = self.clone();
        tokio::spawn(async move {
            refresh_loop(scheduler_ptr).await;
        });
    }

    async fn workflows_match(&self, incoming_workflows: &HashMap<String, Workflow>) -> bool {
        &self.state.lock().await.workflows == incoming_workflows
    }

    /// Replace the known workflows and their schedule, so that workflows deleted
    /// from the principal are dropped here too. The schedule may end up empty;
    /// the scheduler then idles until a later refresh brings in a schedule.
    async fn replace_workflows(&self, incoming_workflows: HashMap<String, Workflow>) {
        debug!("Updating workflow scheduling priority queue");
        let queue = Scheduler::build_schedule_queue(&incoming_workflows);
        if queue.is_empty() {
            warn!("No workflows have valid schedules. Nothing will run until one is added");
        }
        let mut state = self.state.lock().await;
        state.queue = queue;
        state.workflows = incoming_workflows;
        drop(state);
        self.queue_changed.notify_one();
        debug!("PQ rebuilt");
    }
}

async fn refresh_loop(scheduler: Scheduler) {
    let workflow_refresh_seconds =
        get_cdktr_setting!(CDKTR_WORKFLOW_DIR_REFRESH_FREQUENCY_S, usize) as u64;
    loop {
        let _ = sleep(Duration::from_secs(workflow_refresh_seconds)).await;
        debug!("checking internal workflow store for new workflows defs");
        match Scheduler::get_workflows(&scheduler.connection).await {
            Ok(wfs) => {
                if !scheduler.workflows_match(&wfs).await {
                    info!("Found workflows to refresh from principal");
                    scheduler.replace_workflows(wfs).await;
                    info!("Successfully refreshed workflows from principal");
                }
            }
            Err(e) => {
                error!(
                    "Failed to retrieve workflows from principal: {}",
                    e.to_string()
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};
    use std::collections::HashMap;

    fn get_workflow(cron: Option<&str>, start_time: Option<&str>) -> Workflow {
        let cron_str = match cron {
            Some(v) => &format!(r#"cron: "{}""#, v),
            None => "",
        };
        let start_time_str = match start_time {
            Some(v) => &format!(r#"start_time: {}"#, v),
            None => "",
        };
        let yaml = format!(
            r#"
name: Dummy Flow
{}
{}
tasks:
  task1:
    name: Task 1
    description: Runs first task
    config:
      !Subprocess
      cmd: echo
      args:
        - hello
        - world
        "#,
            cron_str, start_time_str
        );
        let yml_str = yaml.as_str();
        Workflow::new("fake/path.yml".to_string(), yml_str).unwrap()
    }

    /// A rejected run must not end scheduling.
    #[tokio::test]
    async fn test_scheduler_keeps_going_after_a_failed_run() {
        let wf = get_workflow(Some("* * * * * *"), Some("2025-01-01T00:00:00+00:00"));
        let store = serde_json::to_string(&HashMap::from([("wf1", wf)])).unwrap();
        let (conn, mut rx) = PrincipalConnection::in_process(8);
        let (run_tx, mut runs) = tokio::sync::mpsc::channel(8);
        tokio::spawn(async move {
            while let Some((msg, reply)) = rx.recv().await {
                let resp = match PrincipalAPI::try_from(msg).unwrap() {
                    PrincipalAPI::RunTask(..) => {
                        let _ = run_tx.send(()).await;
                        ClientResponseMessage::ServerError("queue full".to_string())
                    }
                    _ => ClientResponseMessage::SuccessWithPayload(store.clone()),
                };
                let _ = reply.send(Ok(resp.into()));
            }
        });
        let mut scheduler = Scheduler::new(conn).await.unwrap();
        tokio::spawn(async move { scheduler.start_listening().await });
        for _ in 0..2 {
            tokio::time::timeout(Duration::from_secs(10), runs.recv())
                .await
                .expect("scheduler stopped after a failed run")
                .unwrap();
        }
    }

    /// A cron with no runs left must not end scheduling for the other workflows.
    #[tokio::test]
    async fn test_scheduler_keeps_going_after_a_cron_runs_out() {
        use chrono::{Datelike, Timelike};
        let at = Utc::now() + chrono::Duration::seconds(2);
        let once = format!(
            "{} {} {} {} {} * {}",
            at.second(),
            at.minute(),
            at.hour(),
            at.day(),
            at.month(),
            at.year()
        );
        let start = Some("2025-01-01T00:00:00+00:00");
        let workflows = HashMap::from([
            ("once", get_workflow(Some(&once), start)),
            ("often", get_workflow(Some("* * * * * *"), start)),
        ]);
        let store = serde_json::to_string(&workflows).unwrap();
        let (conn, mut rx) = PrincipalConnection::in_process(8);
        let (run_tx, mut runs) = tokio::sync::mpsc::channel(8);
        tokio::spawn(async move {
            while let Some((msg, reply)) = rx.recv().await {
                let resp = match PrincipalAPI::try_from(msg).unwrap() {
                    PrincipalAPI::RunTask(id, _) => {
                        let _ = run_tx.send(id).await;
                        ClientResponseMessage::Success
                    }
                    _ => ClientResponseMessage::SuccessWithPayload(store.clone()),
                };
                let _ = reply.send(Ok(resp.into()));
            }
        });
        let mut scheduler = Scheduler::new(conn).await.unwrap();
        tokio::spawn(async move { scheduler.start_listening().await });
        timeout(Duration::from_secs(10), async {
            while runs.recv().await.expect("scheduler stopped") != "once" {}
            // both may be due in the same second, so look past that one
            for _ in 0..2 {
                assert_eq!(runs.recv().await.expect("scheduler stopped"), "often");
            }
        })
        .await
        .expect("scheduler stopped after a cron ran out");
    }

    /// Workflows deleted from the principal are forgotten, including the last one.
    #[tokio::test]
    async fn test_refresh_removes_deleted_workflows() {
        let wf = || get_workflow(Some("0 0 * * * *"), Some("2025-01-01T00:00:00+00:00"));
        let both = HashMap::from([("keep".to_string(), wf()), ("gone".to_string(), wf())]);
        let (connection, _rx) = PrincipalConnection::in_process(1);
        let scheduler = Scheduler {
            state: Arc::new(Mutex::new(SchedulerState {
                queue: Scheduler::build_schedule_queue(&both),
                workflows: both,
                last_logged: None,
            })),
            connection,
            queue_changed: Arc::new(Notify::new()),
        };

        let one = HashMap::from([("keep".to_string(), wf())]);
        scheduler.replace_workflows(one.clone()).await;
        // otherwise every later refresh would rebuild the queue again
        assert!(scheduler.workflows_match(&one).await);
        assert_eq!(scheduler.state.lock().await.queue.len(), 1);

        scheduler.replace_workflows(HashMap::new()).await;
        assert!(scheduler.workflows_match(&HashMap::new()).await);
        assert!(scheduler.state.lock().await.queue.is_empty());
    }

    #[tokio::test]
    async fn test_build_schedule_queue_with_valid_cron() {
        let mut workflows = HashMap::new();
        let start_time = Utc::now();
        workflows.insert(
            "wf1".to_string(),
            get_workflow(Some("*/2 * * * * *"), Some(&start_time.to_rfc3339())),
        );
        let queue = Scheduler::build_schedule_queue(&workflows);
        assert_eq!(queue.len(), 1);
    }

    #[tokio::test]
    async fn test_build_schedule_queue_with_invalid_cron() {
        let mut workflows = HashMap::new();
        let start_time = Utc::now();
        workflows.insert(
            "wf1".to_string(),
            get_workflow(Some("invalid cron"), Some(&start_time.to_rfc3339())),
        );
        workflows.insert(
            "wf2".to_string(),
            get_workflow(Some("*/2 * * * * *"), Some(&start_time.to_rfc3339())),
        );
        // the bad workflow is left out and the good one is still scheduled
        let ids: Vec<String> = Scheduler::build_schedule_queue(&workflows)
            .into_iter()
            .map(|(_, id)| id)
            .collect();
        assert_eq!(ids, vec!["wf2"]);
    }

    #[tokio::test]
    async fn test_build_schedule_queue_with_no_cron() {
        let mut workflows = HashMap::new();
        let start_time = Utc::now();
        let wf = get_workflow(None, Some(&start_time.to_rfc3339()));
        workflows.insert("wf1".to_string(), wf);
        let queue = Scheduler::build_schedule_queue(&workflows);
        assert_eq!(queue.len(), 0); // error when no workflows to create a heap from
    }

    #[tokio::test]
    async fn test_next_run_from_cron_future_start() {
        let cron = "0 0 * * * *".to_string();
        let future = Utc::now() + chrono::Duration::days(1);
        let result = Scheduler::next_run_from_cron(&cron, Ok(future));
        assert!(result.is_ok());
        assert!(result.unwrap() > Utc::now());
    }

    #[tokio::test]
    async fn test_next_run_from_cron_invalid_cron() {
        let cron = "invalid cron".to_string();
        let now = Utc::now();
        let result = Scheduler::next_run_from_cron(&cron, Ok(now));
        assert!(matches!(result, Err(GenericError::ParseError(_))));
    }

    #[tokio::test]
    async fn test_next_run_from_cron_past_start() {
        let cron = "0 0 * * * *".to_string();
        let past = Utc.with_ymd_and_hms(2000, 1, 1, 0, 0, 0).unwrap();
        let result = Scheduler::next_run_from_cron(&cron, Ok(past));
        assert!(result.is_ok());
        assert!(result.unwrap() > Utc::now());
    }

    #[tokio::test]
    async fn test_scheduler_new_no_workflows() {
        // Patch get_principal_uri and PrincipalAPI::ListWorkflowStore to return empty workflows
        // This is a placeholder; in real code, use a mocking framework or dependency injection.
        // Here, just check the error handling logic directly.
        let workflows: HashMap<String, Workflow> = HashMap::new();
        let queue = Scheduler::build_schedule_queue(&workflows);
        assert!(queue.is_empty());
    }

    #[test]
    fn test_pop_if_due() {
        let mut queue = BinaryHeap::new();
        queue.push((-2000, "later".to_string()));
        queue.push((-1000, "sooner".to_string()));
        let mut state = SchedulerState {
            workflows: HashMap::new(),
            queue,
            last_logged: None,
        };
        assert_eq!(state.pop_if_due(999), None);
        assert_eq!(state.pop_if_due(1000), Some("sooner".to_string()));
        assert_eq!(state.pop_if_due(1500), None);
        assert_eq!(state.pop_if_due(5000), Some("later".to_string()));
        assert_eq!(state.pop_if_due(5000), None);
    }

    #[test]
    fn test_time_to_next() {
        let mut state = SchedulerState {
            workflows: HashMap::new(),
            queue: BinaryHeap::new(),
            last_logged: None,
        };
        assert_eq!(state.time_to_next(0), MAX_SLEEP);
        state.queue.push((-i64::MAX, "far".to_string()));
        assert_eq!(state.time_to_next(0), MAX_SLEEP);
        state.queue.push((-1000, "soon".to_string()));
        assert_eq!(state.time_to_next(400), Duration::from_millis(600));
        assert_eq!(state.time_to_next(2000), Duration::ZERO);
    }

    /// A refresh that brings in an earlier run wakes the sleeping run loop.
    #[tokio::test]
    async fn test_refresh_wakes_scheduler() {
        // not due for decades, so the run loop sleeps
        let far = HashMap::from([(
            "far".to_string(),
            get_workflow(Some("0 0 0 1 1 *"), Some("2090-06-01T00:00:00+00:00")),
        )]);
        let store = serde_json::to_string(&far).unwrap();
        let (conn, mut rx) = PrincipalConnection::in_process(8);
        let (run_tx, mut runs) = tokio::sync::mpsc::channel(8);
        tokio::spawn(async move {
            while let Some((msg, reply)) = rx.recv().await {
                let resp = match PrincipalAPI::try_from(msg).unwrap() {
                    PrincipalAPI::RunTask(id, _) => {
                        let _ = run_tx.send(id).await;
                        ClientResponseMessage::Success
                    }
                    _ => ClientResponseMessage::SuccessWithPayload(store.clone()),
                };
                let _ = reply.send(Ok(resp.into()));
            }
        });
        let mut scheduler = Scheduler::new(conn).await.unwrap();
        let refresher = scheduler.clone();
        tokio::spawn(async move { scheduler.start_listening().await });
        sleep(Duration::from_millis(100)).await;

        let soon = get_workflow(Some("* * * * * *"), Some("2025-01-01T00:00:00+00:00"));
        refresher
            .replace_workflows(HashMap::from([("soon".to_string(), soon)]))
            .await;
        // due within 1s; without the wake-up it would be MAX_SLEEP
        let id = timeout(Duration::from_secs(3), runs.recv())
            .await
            .expect("scheduler was not woken by the refresh");
        assert_eq!(id.as_deref(), Some("soon"));
    }

    #[tokio::test]
    async fn test_scheduler_builds_min_heap() {
        let mut workflows = HashMap::new();
        let now = Utc::now();
        workflows.insert(
            "wf1".to_string(),
            get_workflow(Some("0 0 * * * *"), Some(&now.to_rfc3339())),
        );
        workflows.insert(
            "wf2".to_string(),
            get_workflow(Some("0 12 * * * *"), Some(&now.to_rfc3339())),
        );
        let queue = Scheduler::build_schedule_queue(&workflows);
        assert_eq!(queue.len(), 2);
        // The heap should have the earliest run at the top (min-heap by inverted timestamp)
        let mut timestamps: Vec<i64> = queue.iter().map(|(ts, _)| -*ts).collect();
        timestamps.sort();
        assert!(timestamps[0] <= timestamps[1]);
    }
}
