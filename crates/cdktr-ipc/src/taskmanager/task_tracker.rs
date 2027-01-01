use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
};

use cdktr_core::exceptions::GenericError;
use cdktr_workflow::{WorkFlowDAG, Workflow};
use std::sync::Mutex;
use tokio::sync::Notify;

pub trait TaskTracker
where
    Self: Sized,
{
    fn from_workflow(workflow: &Workflow) -> Result<Self, GenericError>;
    fn get_next_task(&mut self) -> Option<String>;
    fn mark_success(&mut self, task_id: &str) -> Result<(), GenericError>;
    fn mark_failed(&mut self, task_id: &str) -> Result<(), GenericError>;
    fn is_finished(&self) -> bool;
    fn all_tasks_successful(&self) -> bool;
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum TaskState {
    /// waiting on one or more parents
    Waiting,
    /// all parents succeeded; queued or running
    Ready,
    Succeeded,
    Failed,
    Skipped,
}
impl TaskState {
    fn is_terminal(&self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Skipped)
    }
}

/// Struct required to manage execution dependency.
/// required to track individual dependencies and outcomes
/// so that in the event of failure, tasks dependent on the failure
/// are skipped and those are not can continue.
///
/// A task only becomes ready once *all* of its parents have succeeded,
/// and every task reaches exactly one terminal state, so fan-in (diamond)
/// DAGs neither run a child early/twice nor over-count processed tasks.
struct BaseTaskTracker {
    dag: WorkFlowDAG,
    ready_q: VecDeque<String>,
    state: HashMap<String, TaskState>,
    remaining_parents: HashMap<String, usize>,
    failed_count: usize,
}
impl BaseTaskTracker {
    fn state_of(&self, task_id: &str) -> Result<TaskState, GenericError> {
        self.state.get(task_id).copied().ok_or_else(|| {
            GenericError::RuntimeError(format!("task id {} does not exist", task_id))
        })
    }

    fn processed_count(&self) -> usize {
        self.state.values().filter(|s| s.is_terminal()).count()
    }
}
impl TaskTracker for BaseTaskTracker {
    fn from_workflow(workflow: &Workflow) -> Result<Self, GenericError> {
        workflow.validate()?;
        let dag = workflow.get_dag().clone();
        let mut state = HashMap::new();
        let mut remaining_parents = HashMap::new();
        let mut ready_q = VecDeque::new();
        for task_id in dag.task_ids() {
            if dag.get_task(task_id).is_none() {
                return Err(GenericError::WorkflowError(format!(
                    "Workflow {} references task '{}' as a dependency but does not define it",
                    workflow.name(),
                    task_id
                )));
            }
            let n_parents = dag.get_parents(task_id)?.len();
            if n_parents == 0 {
                ready_q.push_back(task_id.clone());
                state.insert(task_id.clone(), TaskState::Ready);
            } else {
                state.insert(task_id.clone(), TaskState::Waiting);
            }
            remaining_parents.insert(task_id.clone(), n_parents);
        }
        Ok(Self {
            dag,
            ready_q,
            state,
            remaining_parents,
            failed_count: 0,
        })
    }

    fn get_next_task(&mut self) -> Option<String> {
        self.ready_q.pop_front()
    }

    fn mark_success(&mut self, task_id: &str) -> Result<(), GenericError> {
        if self.state_of(task_id)?.is_terminal() {
            return Ok(());
        }
        self.state.insert(task_id.to_string(), TaskState::Succeeded);
        let mut children = self.dag.get_dependents(task_id)?;
        children.dedup();
        for child in children {
            let remaining = self
                .remaining_parents
                .get_mut(child)
                .expect("child must be tracked");
            *remaining = remaining.saturating_sub(1);
            if *remaining == 0 && self.state.get(child) == Some(&TaskState::Waiting) {
                self.state.insert(child.clone(), TaskState::Ready);
                self.ready_q.push_back(child.clone());
            }
        }
        Ok(())
    }

    fn mark_failed(&mut self, task_id: &str) -> Result<(), GenericError> {
        if self.state_of(task_id)?.is_terminal() {
            return Ok(());
        }
        self.state.insert(task_id.to_string(), TaskState::Failed);
        self.failed_count += 1;
        let mut skip_q: VecDeque<String> = self
            .dag
            .get_dependents(task_id)?
            .into_iter()
            .cloned()
            .collect();
        while let Some(task_to_skip) = skip_q.pop_front() {
            // only skip tasks that haven't been started or finished already;
            // this also stops shared descendants being skipped twice
            if self.state.get(&task_to_skip) != Some(&TaskState::Waiting) {
                continue;
            }
            self.state.insert(task_to_skip.clone(), TaskState::Skipped);
            for next_task_id in self.dag.get_dependents(&task_to_skip)? {
                skip_q.push_back(next_task_id.clone());
            }
        }
        Ok(())
    }

    fn is_finished(&self) -> bool {
        self.processed_count() >= self.dag.node_count()
    }

    fn all_tasks_successful(&self) -> bool {
        self.failed_count == 0
    }
}

#[derive(Clone)]
pub struct ThreadSafeTaskTracker {
    tt: Arc<Mutex<BaseTaskTracker>>,
    finished: Arc<Notify>,
}
impl ThreadSafeTaskTracker {
    /// Wait until a task has been marked as succeeded or failed since the last
    /// call. Returns immediately if that already happened, so checking
    /// `get_next_task` and then calling this can't miss a completion. Only one
    /// caller may wait at a time. May return when nothing new is ready.
    pub async fn task_finished(&self) {
        self.finished.notified().await
    }
}
impl TaskTracker for ThreadSafeTaskTracker {
    fn from_workflow(workflow: &Workflow) -> Result<Self, GenericError> {
        Ok(Self {
            tt: Arc::new(Mutex::new(BaseTaskTracker::from_workflow(workflow)?)),
            finished: Arc::new(Notify::new()),
        })
    }

    fn get_next_task(&mut self) -> Option<String> {
        (*self.tt.lock().unwrap()).get_next_task()
    }

    fn mark_success(&mut self, task_id: &str) -> Result<(), GenericError> {
        let res = self.tt.lock().unwrap().mark_success(task_id);
        self.finished.notify_one();
        res
    }

    fn mark_failed(&mut self, task_id: &str) -> Result<(), GenericError> {
        let res = self.tt.lock().unwrap().mark_failed(task_id);
        self.finished.notify_one();
        res
    }

    fn is_finished(&self) -> bool {
        (*self.tt.lock().unwrap()).is_finished()
    }

    fn all_tasks_successful(&self) -> bool {
        (*self.tt.lock().unwrap()).all_tasks_successful()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wf(tasks_yaml: &str) -> Workflow {
        let yaml = format!(
            "name: Test Flow\nstart_time: 2025-01-01T00:00:00Z\ntasks:\n{}",
            tasks_yaml
        );
        Workflow::new("test/flow.yml".to_string(), &yaml).unwrap()
    }

    fn task(id: &str, depends: &[&str]) -> String {
        let deps = if depends.is_empty() {
            String::new()
        } else {
            format!("    depends: [{}]\n", depends.join(", "))
        };
        format!(
            "  {id}:\n    name: {id}\n{deps}    config:\n      !Subprocess\n      cmd: echo\n      args: [hi]\n"
        )
    }

    /// A, B -> C
    fn fan_in() -> Workflow {
        wf(&[task("a", &[]), task("b", &[]), task("c", &["a", "b"])].concat())
    }

    fn drain(tt: &mut BaseTaskTracker) -> Vec<String> {
        let mut v = Vec::new();
        while let Some(t) = tt.get_next_task() {
            v.push(t);
        }
        v.sort();
        v
    }

    #[test]
    fn test_fan_in_waits_for_all_parents() {
        let mut tt = BaseTaskTracker::from_workflow(&fan_in()).unwrap();
        assert_eq!(drain(&mut tt), vec!["a", "b"]);
        tt.mark_success("a").unwrap();
        assert_eq!(tt.get_next_task(), None, "c must not run before b finishes");
        tt.mark_success("b").unwrap();
        assert_eq!(drain(&mut tt), vec!["c"], "c is queued exactly once");
        tt.mark_success("c").unwrap();
        assert!(tt.is_finished());
        assert!(tt.all_tasks_successful());
    }

    #[test]
    fn test_fan_in_one_parent_fails() {
        let mut tt = BaseTaskTracker::from_workflow(&fan_in()).unwrap();
        drain(&mut tt);
        tt.mark_failed("a").unwrap();
        assert!(!tt.is_finished());
        tt.mark_success("b").unwrap();
        assert_eq!(tt.get_next_task(), None, "c was skipped and must not run");
        assert!(tt.is_finished());
        assert!(!tt.all_tasks_successful());
    }

    #[test]
    fn test_fan_in_both_parents_fail_skips_once() {
        let mut tt = BaseTaskTracker::from_workflow(&fan_in()).unwrap();
        drain(&mut tt);
        tt.mark_failed("a").unwrap();
        tt.mark_failed("b").unwrap();
        assert_eq!(tt.processed_count(), 3);
        assert!(tt.is_finished());
    }

    #[test]
    fn test_diamond() {
        // a -> b, a -> c, (b, c) -> d
        let w = wf(&[
            task("a", &[]),
            task("b", &["a"]),
            task("c", &["a"]),
            task("d", &["b", "c"]),
        ]
        .concat());
        let mut tt = BaseTaskTracker::from_workflow(&w).unwrap();
        assert_eq!(drain(&mut tt), vec!["a"]);
        tt.mark_success("a").unwrap();
        assert_eq!(drain(&mut tt), vec!["b", "c"]);
        tt.mark_success("b").unwrap();
        assert_eq!(tt.get_next_task(), None);
        tt.mark_success("c").unwrap();
        assert_eq!(drain(&mut tt), vec!["d"]);
        tt.mark_success("d").unwrap();
        assert!(tt.is_finished());

        // root failure skips the whole diamond exactly once
        let mut tt = BaseTaskTracker::from_workflow(&w).unwrap();
        drain(&mut tt);
        tt.mark_failed("a").unwrap();
        assert_eq!(tt.processed_count(), 4);
        assert!(tt.is_finished());
    }

    #[test]
    fn test_duplicate_marks_are_idempotent() {
        let w = wf(&[task("a", &[]), task("b", &["a"])].concat());
        let mut tt = BaseTaskTracker::from_workflow(&w).unwrap();
        drain(&mut tt);
        tt.mark_success("a").unwrap();
        tt.mark_success("a").unwrap();
        assert_eq!(drain(&mut tt), vec!["b"]);
    }

    #[test]
    fn test_undefined_dependency_is_rejected() {
        let w = wf(&task("a", &["missing"]));
        assert!(BaseTaskTracker::from_workflow(&w).is_err());
    }

    /// A completion wakes the waiting workflow loop, whether it lands before or
    /// during the wait.
    #[tokio::test]
    async fn test_task_finished_wakes_waiter() {
        use std::time::Duration;
        let w = wf(&[task("a", &[]), task("b", &["a"]), task("c", &["b"])].concat());
        let mut tt = ThreadSafeTaskTracker::from_workflow(&w).unwrap();
        let limit = Duration::from_millis(200);

        // before
        assert_eq!(tt.get_next_task().as_deref(), Some("a"));
        assert_eq!(tt.get_next_task(), None);
        tt.mark_success("a").unwrap();
        tokio::time::timeout(limit, tt.task_finished())
            .await
            .expect("missed a completion that happened before the wait");
        assert_eq!(tt.get_next_task().as_deref(), Some("b"));

        // during, and a failure also wakes it
        let mut other = tt.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            other.mark_failed("b").unwrap();
        });
        tokio::time::timeout(limit, tt.task_finished())
            .await
            .expect("not woken by a completion");
        assert!(tt.is_finished());
    }

    #[test]
    fn test_no_tasks_is_finished() {
        let w = Workflow::new(
            "test/empty.yml".to_string(),
            "name: Empty\nstart_time: 2025-01-01T00:00:00Z\ntasks: {}\n",
        )
        .unwrap();
        let tt = BaseTaskTracker::from_workflow(&w).unwrap();
        assert!(tt.is_finished());
    }
}
