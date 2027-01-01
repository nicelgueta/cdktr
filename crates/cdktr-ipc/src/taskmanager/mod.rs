use cdktr_core::models::{FlowExecutionResult, RunStatus};
use cdktr_core::utils::get_principal_uri;
use cdktr_core::{exceptions::GenericError, models::traits::Executor};
use cdktr_workflow::Task;
use log::{debug, error, info, warn};
use rustyrs::EternalSlugGenerator;
use std::sync::Arc;
use std::time::Duration;
use task_tracker::TaskTracker;
use task_tracker::ThreadSafeTaskTracker;
use tokio::sync::mpsc;
use tokio::sync::{Mutex, Semaphore};
use tokio::task::JoinHandle;
use tokio::task::JoinSet;
use tokio::time::sleep;

use crate::client::PrincipalClient;
use crate::log_manager::publisher::{LogShipper, LogsPublisher};
mod task_tracker;

#[derive(Debug)]
pub struct TaskExecutionHandle {
    #[allow(dead_code)]
    join_handle: JoinHandle<Result<(), TaskManagerError>>,
    stdout_receiver: mpsc::Receiver<String>,
    stderr_receiver: mpsc::Receiver<String>,
}
impl TaskExecutionHandle {
    pub fn new(
        join_handle: JoinHandle<Result<(), TaskManagerError>>,
        stdout_receiver: mpsc::Receiver<String>,
        stderr_receiver: mpsc::Receiver<String>,
    ) -> Self {
        Self {
            join_handle,
            stdout_receiver,
            stderr_receiver,
        }
    }

    /// Next line from either stream, whichever arrives first. Returns `None`
    /// once both streams are closed.
    pub async fn next_output(&mut self) -> Option<TaskOutput> {
        // a closed channel yields `None`, which disables its branch; `else`
        // runs once both are closed
        tokio::select! {
            Some(msg) = self.stdout_receiver.recv() => Some(TaskOutput::Stdout(msg)),
            Some(msg) = self.stderr_receiver.recv() => Some(TaskOutput::Stderr(msg)),
            else => None,
        }
    }
}

#[derive(Debug)]
pub enum TaskOutput {
    Stdout(String),
    Stderr(String),
}

#[derive(Debug, PartialEq)]
pub enum TaskManagerError {
    FailedTaskError(String),
}
impl TaskManagerError {
    #[allow(dead_code)]
    pub fn to_string(&self) -> String {
        match self {
            Self::FailedTaskError(e) => e.clone(),
        }
    }
}

/// `TaskManager` is a struct for managing and executing tasks concurrently within a specified limit of threads.
///
/// It is designed to queue tasks and manage their execution based on the availability of threads, ensuring that the number of concurrently running tasks does not exceed the specified maximum.
///
/// # Fields
/// - `instance_id`: A `String` identifier for the instance of `TaskManager`. This can be used to differentiate between multiple instances.
/// - `max_concurrent_workflows`: The maximum number of workflows that a single agent can handle simultaneously. Each workflow
///     may also run at most this many of its own tasks in parallel.
/// - `workflow_slots`: A semaphore with `max_concurrent_workflows` permits. Each running workflow owns one
///     permit, which is released when its task ends by any route (return, error or panic).
///
pub struct TaskManager {
    instance_id: String,
    max_concurrent_workflows: usize,
    workflow_slots: Arc<Semaphore>,
    principal_client: PrincipalClient,
    name_gen: Arc<Mutex<EternalSlugGenerator>>,
    log_shipper: LogShipper,
}

impl TaskManager {
    pub async fn new(
        instance_id: String,
        max_concurrent_workflows: usize,
    ) -> Result<Self, GenericError> {
        let principal_client = PrincipalClient::new(instance_id.clone());
        let log_shipper = LogShipper::connect().await.map_err(|e| {
            error!("Failed to connect to the principal's log manager: {}", e);
            e
        })?;
        Ok(Self {
            instance_id,
            max_concurrent_workflows,
            workflow_slots: Arc::new(Semaphore::new(max_concurrent_workflows)),
            principal_client,
            name_gen: Arc::new(Mutex::new(EternalSlugGenerator::new(2).unwrap())),
            log_shipper,
        })
    }

    pub async fn start(&mut self) -> Result<(), GenericError> {
        let register_result = self.principal_client.register_with_principal().await;
        if let Err(e) = register_result {
            error!(
                "Failed to register with principal host {}. Check host is available",
                get_principal_uri()
            );
            return Err(e);
        }

        // Spawn heartbeat task to keep agent registered
        let heartbeat_client = self.principal_client.clone();
        let heartbeat_handle = tokio::spawn(async move {
            loop {
                sleep(Duration::from_secs(5)).await;
                if let Err(e) = heartbeat_client.send_heartbeat().await {
                    error!("Failed to send heartbeat to principal: {}", e.to_string());
                }
            }
        });

        info!(
            "TASKMANAGER-{}: Beginning task execution loop",
            self.instance_id
        );
        let loop_res = self.workflow_execution_loop().await;

        // Abort heartbeat task when workflow loop exits
        heartbeat_handle.abort();

        if let Err(e) = loop_res {
            //TODO: currently just aborts on errors - maybe split errors up into those that we should fully
            // abort on and others that are fine to re-engage the loop on?
            error!("{}", e.to_string());
            while self.workflow_slots.available_permits() < self.max_concurrent_workflows {
                warn!(
                    "Tasks still running after principal loss - awaiting completion before aborting"
                );
                sleep(Duration::from_secs(10)).await;
            }
            if !self.log_shipper.flush(Duration::from_secs(5)).await {
                warn!("Stopping with task logs that could not be sent to the principal");
            }
            Err(e)
        } else {
            Ok(())
        }
    }

    async fn workflow_execution_loop(&mut self) -> Result<(), GenericError> {
        loop {
            // wait for a free slot before asking the principal for work. The permit
            // moves into the workflow task and is released when that task ends,
            // whichever way it exits, so slots can't leak.
            if self.workflow_slots.available_permits() == 0 {
                debug!("Max workflows reached - waiting for free slot before requesting");
            }
            let permit = self
                .workflow_slots
                .clone()
                .acquire_owned()
                .await
                .expect("workflow slot semaphore is never closed");
            let log_shipper = self.log_shipper.clone();
            let workflow: cdktr_workflow::Workflow =
                match self.principal_client.wait_next_workflow().await {
                    Ok(workflow) => workflow,
                    Err(e) => {
                        error!("{}", e.to_string());
                        return Err(e);
                    }
                };

            let client = self.principal_client.clone();
            let agent_id = self.instance_id.clone();
            let workflow_id = workflow.id().clone();
            let name_gen_cl = self.name_gen.clone();
            // limits how many of this workflow's tasks run at once
            let task_slots = Arc::new(Semaphore::new(self.max_concurrent_workflows));
            let _wf_handle: JoinHandle<Result<(), GenericError>> = tokio::spawn(async move {
                let _permit = permit;
                let workflow_instance_id = { name_gen_cl.lock().await.next() };
                if let Err(e) = client
                    .notify_workflow_status(
                        &agent_id,
                        &workflow_id,
                        &workflow_instance_id,
                        RunStatus::RUNNING,
                    )
                    .await
                {
                    error!(
                        "Failed to send status update of RUNNING to principal for: {workflow_id}/{workflow_instance_id}. Error: {e}"
                    )
                };
                let mut task_tracker = match ThreadSafeTaskTracker::from_workflow(&workflow) {
                    Ok(tt) => tt,
                    Err(e) => {
                        error!(
                            "Unable to run workflow {}->{}: {}",
                            workflow.name(),
                            workflow_instance_id,
                            e
                        );
                        if let Err(e) = client
                            .notify_workflow_status(
                                &agent_id,
                                &workflow_id,
                                &workflow_instance_id,
                                RunStatus::FAILED,
                            )
                            .await
                        {
                            error!(
                                "Failed to send status update of FAILED to principal for: {workflow_id}/{workflow_instance_id}. Error: {e}"
                            )
                        };
                        return Err(e);
                    }
                };
                if task_tracker.is_finished() {
                    warn!(
                        "Workflow {} doesn't have any tasks defined - skipping",
                        workflow.name()
                    );
                    if let Err(e) = client
                        .notify_workflow_status(
                            &agent_id,
                            &workflow_id,
                            &workflow_instance_id,
                            RunStatus::COMPLETED,
                        )
                        .await
                    {
                        error!(
                            "Failed to send status update of COMPLETED to principal for: {workflow_id}/{workflow_instance_id}. Error: {e}"
                        )
                    };
                    return Ok(());
                }
                let mut read_handles = JoinSet::new();
                while !task_tracker.is_finished() {
                    let task_id = if let Some(task_id) = task_tracker.get_next_task() {
                        task_id
                    } else {
                        debug!("All tasks busy - waiting for one to finish");
                        task_tracker.task_finished().await;
                        continue;
                    };
                    let task = (&workflow).get_task(&task_id).expect(
                        "Passed an incorrect task id to the workflow from the task mgr - this is a bug",
                    );
                    let task_execution_id = { name_gen_cl.lock().await.next() };
                    let task_name = task.name().to_string();
                    if let Err(e) = client
                        .notify_task_status(
                            &agent_id,
                            &task_id,
                            &task_execution_id,
                            &workflow_instance_id,
                            RunStatus::PENDING,
                        )
                        .await
                    {
                        error!(
                            "Failed to send status update of PENDING to principal for task: {task_id}/{task_execution_id}. Error: {e}"
                        )
                    };
                    // waits here while the workflow is at its task limit
                    let mut task_exe = run_in_executor(
                        &task_slots,
                        task_tracker.clone(),
                        client.clone(),
                        agent_id.clone(),
                        task_id,
                        task.clone(),
                        task_execution_id.clone(),
                        workflow_instance_id.clone(),
                    )
                    .await;
                    // need to spawn the reading of the logs of the run task in order to free this thread
                    // to go back to looking at the queue
                    let logs_pub = LogsPublisher::new(
                        workflow.id().clone(),
                        workflow.name().clone(),
                        workflow_instance_id.clone(),
                        log_shipper.clone(),
                    );
                    read_handles.spawn(async move {
                        let task_logger = logs_pub.get_task_logger(&task_name, &task_execution_id);
                        // drain both streams together: reading one to EOF first would
                        // let the other's channel fill and stall the child process
                        while let Some(output) = task_exe.next_output().await {
                            match output {
                                TaskOutput::Stdout(msg) => {
                                    let log_msg = format!("STDOUT {msg}");
                                    info!("{}", &log_msg);
                                    task_logger.info(&log_msg).await;
                                }
                                TaskOutput::Stderr(msg) => {
                                    let log_msg = format!("STDERR {msg}");
                                    error!("{}", &log_msg);
                                    task_logger.error(&log_msg).await;
                                }
                            }
                        }
                        info!("Ended task {task_execution_id} ({task_name})");
                    });
                }
                read_handles.join_all().await;
                info!(
                    "All tasks for workflow {}->{} complete",
                    workflow.name(),
                    workflow_instance_id,
                );
                match task_tracker.all_tasks_successful() {
                    true => {
                        info!(
                            "Workflow {}->{} completed successfully",
                            workflow.name(),
                            workflow_instance_id,
                        );
                        if let Err(e) = client
                            .notify_workflow_status(
                                &agent_id,
                                &workflow_id,
                                &workflow_instance_id,
                                RunStatus::COMPLETED,
                            )
                            .await
                        {
                            error!(
                                "Failed to send status update of COMPLETED to principal for: {workflow_id}/{workflow_instance_id}. Error: {e}"
                            )
                        };
                        Ok(())
                    }
                    false => {
                        warn!(
                            "Workflow {}->{} completed with failures",
                            workflow.name(),
                            workflow_instance_id,
                        );
                        if let Err(e) = client
                            .notify_workflow_status(
                                &agent_id,
                                &workflow_id,
                                &workflow_instance_id,
                                RunStatus::FAILED,
                            )
                            .await
                        {
                            error!(
                                "Failed to send status update of FAILED to principal for: {workflow_id}/{workflow_instance_id}. Error: {e}"
                            )
                        };
                        Ok(())
                    }
                }
            });
        }
    }
}

/// This function takes a given task and runs it in the relevant executor depending on the type
/// of member of the Task enum it pertains to.
///
/// Waits for a free permit in `task_slots` before starting the task. The permit is
/// held until the executor ends by any route (success, failure or panic).
async fn run_in_executor(
    task_slots: &Arc<Semaphore>,
    mut task_tracker: ThreadSafeTaskTracker,
    client: PrincipalClient,
    agent_id: String,
    task_id: String,
    task: Task,
    task_execution_id: String,
    workflow_instance_id: String,
) -> TaskExecutionHandle {
    let slot = task_slots
        .clone()
        .acquire_owned()
        .await
        .expect("task slot semaphore is never closed");
    let (handle, stdout_rx, stderr_rx) = {
        let (stdout_tx, stdout_rx) = mpsc::channel(32);
        let (stderr_tx, stderr_rx) = mpsc::channel(32);
        let executable_task = task.get_exe_task();
        let handle = tokio::spawn(async move {
            info!("Spawning task {task_execution_id}");
            if let Err(e) = client
                .notify_task_status(
                    &agent_id,
                    &task_id,
                    &task_execution_id,
                    &workflow_instance_id,
                    RunStatus::RUNNING,
                )
                .await
            {
                error!(
                    "Failed to send status update of RUNNING to principal for task: {task_id}/{task_execution_id}. Error: {e}"
                )
            };
            // run the executor in its own task so a panic inside it is caught and
            // the task is still marked as finished in the tracker (otherwise the
            // workflow loop would wait on it forever)
            let flow_result = match tokio::spawn(async move {
                let _slot = slot;
                executable_task.run(stdout_tx, stderr_tx).await
            })
            .await
            {
                Ok(res) => res,
                Err(e) => FlowExecutionResult::CRASHED(format!("Executor panicked: {e}")),
            };
            match flow_result {
                FlowExecutionResult::SUCCESS => {
                    info!(
                        "Successfully completed task: {}->{}",
                        &task_id, &task_execution_id
                    );
                    if let Err(e) = client
                        .notify_task_status(
                            &agent_id,
                            &task_id,
                            &task_execution_id,
                            &workflow_instance_id,
                            RunStatus::COMPLETED,
                        )
                        .await
                    {
                        error!(
                            "Failed to send status update of COMPLETED to principal for task: {task_id}/{task_execution_id}. Error: {e}"
                        )
                    };
                    match task_tracker.mark_success(&task_id) {
                        Ok(_) => Ok(()),
                        Err(e) => Err(TaskManagerError::FailedTaskError(format!(
                            "Failed to mark task as success. Error: {}",
                            e.to_string()
                        ))),
                    }
                }
                FlowExecutionResult::FAILURE(err_msg) => {
                    error!(
                        "Task {}->{} experienced a critical failure. Error: {}",
                        &task_id, &task_execution_id, err_msg
                    );
                    if let Err(e) = client
                        .notify_task_status(
                            &agent_id,
                            &task_id,
                            &task_execution_id,
                            &workflow_instance_id,
                            RunStatus::FAILED,
                        )
                        .await
                    {
                        error!(
                            "Failed to send status update of FAILED to principal for task: {task_id}/{task_execution_id}. Error: {e}"
                        )
                    };
                    match task_tracker.mark_failed(&task_id) {
                        Ok(_) => {
                            warn!("Marked {}->{} as failure", &task_id, &task_execution_id);
                            Ok(())
                        }
                        Err(e) => Err(TaskManagerError::FailedTaskError(format!(
                            "Failed to mark task as failure. Error: {}",
                            e.to_string()
                        ))),
                    }
                }
                FlowExecutionResult::CRASHED(err_msg) => {
                    error!(
                        "Task {}->{} crashed. Error: {}",
                        &task_id, &task_execution_id, err_msg
                    );
                    if let Err(e) = client
                        .notify_task_status(
                            &agent_id,
                            &task_id,
                            &task_execution_id,
                            &workflow_instance_id,
                            RunStatus::FAILED,
                        )
                        .await
                    {
                        error!(
                            "Failed to send status update of CRASHED to principal for task: {task_id}/{task_execution_id}. Error: {e}"
                        )
                    };
                    match task_tracker.mark_failed(&task_id) {
                        Ok(_) => {
                            warn!("Marked {}->{} as failure", &task_id, &task_execution_id);
                            Ok(())
                        }
                        Err(e) => Err(TaskManagerError::FailedTaskError(format!(
                            "Failed to mark task as failure. Error: {}",
                            e.to_string()
                        ))),
                    }
                }
            }
        });
        (handle, stdout_rx, stderr_rx)
    };
    // pass the join handle and receiver up to the calling function for control of
    // the spawned coroutine
    TaskExecutionHandle::new(handle, stdout_rx, stderr_rx)
}

// TODO: fix the broken pipe error
#[cfg(test)]
mod tests {
    use super::*;
    use cdktr_api::models::ClientResponseMessage;
    use cdktr_workflow::Workflow;
    use std::time::Instant;

    /// Runs four independent 300ms tasks, one of which fails, and returns how
    /// long they took with `limit` slots.
    async fn run_four_tasks(limit: usize) -> Duration {
        let tasks: String = ["exit 1", "exit 0", "exit 0", "exit 0"]
            .iter()
            .enumerate()
            .map(|(i, end)| {
                format!(
                    "  t{i}:\n    name: t{i}\n    config:\n      !Subprocess\n      cmd: sh\n      args: [\"-c\", \"sleep 0.3; {end}\"]\n"
                )
            })
            .collect();
        let workflow = Workflow::new(
            "test/limit.yml".to_string(),
            &format!("name: Limit\nstart_time: 2025-01-01T00:00:00Z\ntasks:\n{tasks}"),
        )
        .unwrap();

        let (client, mut requests) = PrincipalClient::in_process("agent".to_string());
        tokio::spawn(async move {
            while let Some((_, reply)) = requests.recv().await {
                let _ = reply.send(Ok(ClientResponseMessage::Success.into()));
            }
        });

        let slots = Arc::new(Semaphore::new(limit));
        let mut tracker = ThreadSafeTaskTracker::from_workflow(&workflow).unwrap();
        let started = Instant::now();
        let mut handles = Vec::new();
        while let Some(task_id) = tracker.get_next_task() {
            let task = workflow.get_task(&task_id).unwrap().clone();
            let handle = run_in_executor(
                &slots,
                tracker.clone(),
                client.clone(),
                "agent".to_string(),
                task_id.clone(),
                task,
                format!("{task_id}-run"),
                "instance".to_string(),
            )
            .await;
            handles.push(handle);
        }
        for handle in handles {
            handle.join_handle.await.unwrap().unwrap();
        }
        assert!(tracker.is_finished());
        assert!(!tracker.all_tasks_successful());
        assert_eq!(slots.available_permits(), limit, "a slot was leaked");
        started.elapsed()
    }

    #[tokio::test]
    async fn test_task_concurrency_is_limited() {
        // two at a time needs at least two rounds of 300ms
        let limited = tokio::time::timeout(Duration::from_secs(20), run_four_tasks(2))
            .await
            .expect("tasks never got a slot");
        assert!(limited >= Duration::from_millis(600), "took {limited:?}");
        // one at a time needs four
        let serial = tokio::time::timeout(Duration::from_secs(20), run_four_tasks(1))
            .await
            .expect("tasks never got a slot");
        assert!(serial >= Duration::from_millis(1200), "took {serial:?}");
    }
}
