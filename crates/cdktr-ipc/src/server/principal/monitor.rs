use std::time::{Duration, Instant};

use cdktr_core::get_cdktr_setting;
use chrono::Utc;
use log::{info, warn};
use tokio::time::sleep;

use super::helpers::crash_workflows;
use super::state::PrincipalState;

/// Remove every agent whose last heartbeat is older than `timeout_micros`.
/// Workflows that were running on it are marked CRASHED and (if enabled)
/// re-queued. Locks are never held across DB writes or queue operations.
pub async fn check_agent_heartbeats(state: &PrincipalState, now_micros: i64, timeout_micros: i64) {
    let mut live_agents = state.live_agents.clone();
    for agent in state.live_agents.get_all_agents().await {
        if now_micros - agent.get_last_ping_ts() <= timeout_micros {
            continue;
        }
        let agent_id = agent.agent_id();
        let _ = live_agents.remove(&agent_id).await;
        let running = state
            .agent_workflows
            .lock()
            .await
            .remove(&agent_id)
            .unwrap_or_default();
        if running.is_empty() {
            info!("Agent {agent_id} timed out with no running workflows - removed");
            continue;
        }
        warn!(
            "Agent {} timed out with {} active workflow(s). Marking as CRASHED.",
            agent_id,
            running.len()
        );
        crash_workflows(state, running).await;
    }
}

/// Put workflows whose fetch lease expired back at the front of the queue.
/// Returns how many were re-queued.
pub async fn requeue_expired_leases(state: &PrincipalState, now: Instant) -> usize {
    let expired = state.take_expired_leases(now);
    let n = expired.len();
    let mut queue = state.task_queue.clone();
    for lease in expired {
        warn!(
            "Agent {} did not confirm workflow {} within the lease timeout - re-queueing",
            lease.agent_id,
            lease.workflow.id()
        );
        queue.put_front(lease.workflow).await;
    }
    n
}

/// Monitors agent heartbeats and marks workflows as CRASHED when agents time out
pub async fn agent_heartbeat_monitor(state: PrincipalState) {
    let timeout_ms = get_cdktr_setting!(CDKTR_AGENT_HEARTBEAT_TIMEOUT_MS, usize) as i64;
    let timeout_micros = timeout_ms * 1000; // timestamps are in microseconds
    let check_interval = Duration::from_millis(5_000);
    info!(
        "Agent heartbeat monitor started (timeout: {}ms)",
        timeout_ms
    );
    loop {
        sleep(check_interval).await;
        check_agent_heartbeats(&state, Utc::now().timestamp_micros(), timeout_micros).await;
    }
}

/// Re-queues workflows whose fetch was never confirmed by the agent
pub async fn lease_monitor(state: PrincipalState) {
    let check_interval = Duration::from_millis(1_000);
    loop {
        sleep(check_interval).await;
        requeue_expired_leases(&state, Instant::now()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cdktr_api::models::ClientResponseMessage;
    use cdktr_core::models::{AgentMeta, RunStatus};
    use cdktr_db::DBClient;
    use cdktr_workflow::WorkflowStore;

    use crate::server::principal::helpers::{
        handle_agent_workflow_status_update, handle_fetch_task, handle_fetch_task_wait,
        handle_run_task,
    };

    /// A state whose workflow store holds one workflow, `requeue_me`.
    async fn state_with_workflow() -> (PrincipalState, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "cdktr-monitor-test-{}",
            cdktr_core::utils::new_request_token()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("requeue_me.yml"),
            "name: Requeue Me\nstart_time: 2025-01-01T00:00:00Z\ntasks:\n  t:\n    name: t\n    config:\n      !Subprocess\n      cmd: echo\n      args: [hi]\n",
        )
        .unwrap();
        let store = WorkflowStore::from_dir(dir.to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(store.count().await, 1, "test workflow failed to load");
        let state = PrincipalState::new(store, DBClient::new(None).unwrap()).unwrap();
        (state, dir)
    }

    /// The store key used by RunTask.
    async fn only_workflow_key(state: &PrincipalState) -> String {
        let wfs: serde_json::Value =
            serde_json::from_str(&state.workflows.to_string().await).unwrap();
        wfs.as_object().unwrap().keys().next().unwrap().clone()
    }

    /// `Workflow::id()`, which is what agents report in status updates.
    async fn only_workflow_id(state: &PrincipalState) -> String {
        let key = only_workflow_key(state).await;
        state.workflows.get(&key).await.unwrap().id().clone()
    }

    #[tokio::test]
    async fn test_idle_timed_out_agent_is_removed() {
        let (state, dir) = state_with_workflow().await;
        let mut agents = state.live_agents.clone();
        agents.push(AgentMeta::new("dead".to_string(), 0)).await;
        agents.push(AgentMeta::new("alive".to_string(), 100)).await;
        check_agent_heartbeats(&state, 100, 50).await;
        let ids: Vec<String> = state
            .live_agents
            .get_all_agents()
            .await
            .iter()
            .map(|a| a.agent_id())
            .collect();
        assert_eq!(ids, vec!["alive".to_string()]);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn test_crashed_agent_workflows_are_requeued() {
        let (state, dir) = state_with_workflow().await;
        let wf_id = only_workflow_id(&state).await;
        let mut agents = state.live_agents.clone();
        agents.push(AgentMeta::new("dead".to_string(), 0)).await;
        handle_agent_workflow_status_update(
            &state,
            "dead".to_string(),
            wf_id.clone(),
            "inst-1".to_string(),
            RunStatus::RUNNING,
        )
        .await;

        check_agent_heartbeats(&state, 1_000_000, 10).await;

        assert!(state.agent_workflows.lock().await.is_empty());
        assert!(state.live_agents.is_empty().await);
        let mut queue = state.task_queue.clone();
        assert_eq!(queue.size().await, 1);
        assert_eq!(queue.get().await.unwrap().id(), &wf_id);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn test_crash_requeues_are_capped_until_a_run_finishes() {
        let (state, dir) = state_with_workflow().await;
        let wf_id = only_workflow_id(&state).await;
        let max = get_cdktr_setting!(CDKTR_MAX_CRASH_REQUEUES, usize);
        let crash = || std::collections::HashMap::from([("inst".to_string(), wf_id.clone())]);
        for _ in 0..max + 2 {
            crash_workflows(&state, crash()).await;
        }
        assert_eq!(state.task_queue.size().await, max);

        handle_agent_workflow_status_update(
            &state,
            "agent".to_string(),
            wf_id.clone(),
            "inst-ok".to_string(),
            RunStatus::COMPLETED,
        )
        .await;
        crash_workflows(&state, crash()).await;
        assert_eq!(state.task_queue.size().await, max + 1);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn test_unconfirmed_fetch_is_requeued() {
        let (state, dir) = state_with_workflow().await;
        let key = only_workflow_key(&state).await;
        handle_run_task(&state, &key, None).await;
        let (resp, _) = handle_fetch_task(&state, "agent".to_string()).await;
        assert!(matches!(resp, ClientResponseMessage::SuccessWithPayload(_)));
        assert_eq!(state.task_queue.size().await, 0);

        // not yet expired
        assert_eq!(requeue_expired_leases(&state, Instant::now()).await, 0);
        // expired without a RUNNING update
        let later = Instant::now() + state.lease_timeout + Duration::from_millis(1);
        assert_eq!(requeue_expired_leases(&state, later).await, 1);
        assert_eq!(state.task_queue.size().await, 1);
        std::fs::remove_dir_all(dir).ok();
    }

    /// A held request is answered as soon as a workflow is queued, and the
    /// workflow is leased like any other.
    #[tokio::test]
    async fn test_long_poll_fetch() {
        let (state, dir) = state_with_workflow().await;
        let key = only_workflow_key(&state).await;
        let held = tokio::spawn(handle_fetch_task_wait(
            state.clone(),
            "agent".to_string(),
            Duration::from_secs(10),
        ));
        sleep(Duration::from_millis(50)).await;
        assert!(!held.is_finished());
        let queued_at = Instant::now();
        handle_run_task(&state, &key, None).await;
        let resp = held.await.unwrap();
        assert!(queued_at.elapsed() < Duration::from_millis(300));
        assert!(matches!(resp, ClientResponseMessage::SuccessWithPayload(_)));
        assert_eq!(state.leases.lock().unwrap().len(), 1);
        assert_eq!(state.task_queue.size().await, 0);

        // nothing queued: an empty reply once the wait is over
        let resp = handle_fetch_task_wait(
            state.clone(),
            "agent".to_string(),
            Duration::from_millis(20),
        )
        .await;
        assert_eq!(resp, ClientResponseMessage::Success);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn test_confirmed_fetch_is_not_requeued() {
        let (state, dir) = state_with_workflow().await;
        let key = only_workflow_key(&state).await;
        let wf_id = only_workflow_id(&state).await;
        handle_run_task(&state, &key, None).await;
        handle_fetch_task(&state, "agent".to_string()).await;
        handle_agent_workflow_status_update(
            &state,
            "agent".to_string(),
            wf_id,
            "inst".to_string(),
            RunStatus::RUNNING,
        )
        .await;
        let later = Instant::now() + state.lease_timeout + Duration::from_millis(1);
        assert_eq!(requeue_expired_leases(&state, later).await, 0);
        assert_eq!(state.task_queue.size().await, 0);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn test_run_task_is_rejected_while_queue_is_full() {
        let (mut state, dir) = state_with_workflow().await;
        state.max_queued_workflows = 1;
        let key = only_workflow_key(&state).await;
        let (r1, _) = handle_run_task(&state, &key, None).await;
        assert_eq!(r1, ClientResponseMessage::Success);
        let token = Some("tok".to_string());
        let (r2, _) = handle_run_task(&state, &key, token.clone()).await;
        assert!(matches!(r2, ClientResponseMessage::ServerError(_)));
        assert_eq!(state.task_queue.size().await, 1);

        // the rejected request wasn't remembered, so it can be retried
        state.task_queue.clone().get().await;
        let (r3, _) = handle_run_task(&state, &key, token).await;
        assert_eq!(r3, ClientResponseMessage::Success);
        assert_eq!(state.task_queue.size().await, 1);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn test_duplicate_run_task_is_queued_once() {
        let (state, dir) = state_with_workflow().await;
        let wf_id = only_workflow_key(&state).await;
        let token = Some("tok-1".to_string());
        let (r1, _) = handle_run_task(&state, &wf_id, token.clone()).await;
        let (r2, _) = handle_run_task(&state, &wf_id, token).await;
        assert_eq!(r1, ClientResponseMessage::Success);
        assert_eq!(r2, ClientResponseMessage::Success);
        assert_eq!(state.task_queue.size().await, 1);
        // a different token is a new run
        handle_run_task(&state, &wf_id, Some("tok-2".to_string())).await;
        assert_eq!(state.task_queue.size().await, 2);
        std::fs::remove_dir_all(dir).ok();
    }
}
