use std::time::Duration;

use async_trait::async_trait;
use cdktr_core::exceptions::GenericError;
use cdktr_db::DBClient;
use cdktr_workflow::WorkflowStore;

use cdktr_api::PrincipalAPI;
use log::trace;

use super::traits::{Dispatch, Server};
use cdktr_api::models::ClientResponseMessage;

pub mod helpers;
pub mod monitor;
pub mod state;

pub use state::PrincipalState;

pub struct PrincipalServer {
    #[allow(dead_code)]
    instance_id: String,
    state: PrincipalState,
}

impl PrincipalServer {
    pub fn new(
        instance_id: String,
        workflows: WorkflowStore,
        db_client: DBClient,
    ) -> Result<Self, GenericError> {
        Ok(Self {
            instance_id,
            state: PrincipalState::new(workflows, db_client)?,
        })
    }

    /// Registers the agent with the principal server. If it exists
    /// already then it simply updates with the latest timestamp
    async fn register_agent(&mut self, agent_id: &String) -> (ClientResponseMessage, usize) {
        helpers::touch_agent(&self.state.live_agents, agent_id).await;
        (ClientResponseMessage::Success, 0)
    }

    /// Shared state, for the background monitors
    pub fn state(&self) -> PrincipalState {
        self.state.clone()
    }
}

#[async_trait]
impl Server<PrincipalAPI> for PrincipalServer {
    /// Everything except log queries is answered from memory (status records are
    /// handed to the status writer), so the server loop is never blocked on the
    /// database. A request for work that finds the queue empty is held open off
    /// the loop until there is some.
    async fn dispatch(&mut self, cli_msg: PrincipalAPI) -> Dispatch {
        let state = &self.state;
        let (response, code) = match cli_msg {
            PrincipalAPI::Ping => (ClientResponseMessage::Pong, 0),
            PrincipalAPI::ListWorkflowStore => {
                helpers::handle_list_workflows(&state.workflows).await
            }
            PrincipalAPI::RunTask(task_id, token) => {
                helpers::handle_run_task(state, &task_id, token).await
            }
            PrincipalAPI::RegisterAgent(agent_id) => self.register_agent(&agent_id).await,
            PrincipalAPI::WorkflowStatusUpdate(
                agent_id,
                workflow_id,
                workflow_instance_id,
                status,
            ) => {
                helpers::touch_agent(&state.live_agents, &agent_id).await;
                helpers::handle_agent_workflow_status_update(
                    state,
                    agent_id,
                    workflow_id,
                    workflow_instance_id,
                    status,
                )
                .await
            }
            PrincipalAPI::TaskStatusUpdate(
                agent_id,
                task_id,
                task_instance_id,
                workflow_instance_id,
                status,
            ) => {
                helpers::touch_agent(&state.live_agents, &agent_id).await;
                helpers::handle_agent_task_status_update(
                    state,
                    task_id,
                    task_instance_id,
                    workflow_instance_id,
                    status,
                )
                .await
            }
            PrincipalAPI::FetchWorkflow(agent_id, wait_ms) => {
                helpers::touch_agent(&state.live_agents, &agent_id).await;
                match wait_ms {
                    Some(ms) if state.task_queue.is_empty().await => {
                        return Dispatch::Deferred(Box::pin(helpers::handle_fetch_task_wait(
                            state.clone(),
                            agent_id,
                            Duration::from_millis(ms),
                        )));
                    }
                    _ => helpers::handle_fetch_task(state, agent_id).await,
                }
            }
            PrincipalAPI::QueryLogs(end_ts, start_ts, wf_id, wf_ins_id, verbose, page) => {
                return Dispatch::Deferred(Box::pin(helpers::handle_query_logs(
                    state.db_client.clone(),
                    end_ts,
                    start_ts,
                    wf_id,
                    wf_ins_id,
                    verbose,
                    page,
                )));
            }
            PrincipalAPI::GetRecentWorkflowStatuses => {
                helpers::handle_get_recent_workflow_statuses(state)
            }
            PrincipalAPI::GetRegisteredAgents => {
                helpers::handle_get_registered_agents(state.live_agents.clone()).await
            }
        };
        trace!("Returning ({}): {}", code, response.to_string());
        Dispatch::Ready(response, code)
    }
}

#[cfg(test)]
mod tests {
    use std::thread::sleep;

    use cdktr_core::zmq_helpers::format_zmq_msg_str;
    use zeromq::ZmqMessage;

    use super::*;
    use cdktr_db::DBClient;

    async fn get_workflowstore() -> WorkflowStore {
        WorkflowStore::from_dir("./test_artifacts/workflows")
            .await
            .unwrap()
    }

    #[test]
    fn test_principal_request_from_zmq_str_all_happy() {
        let regis_str = format_zmq_msg_str(vec!["REGISTERAGENT", "8999", "2"]);
        let all_happies = vec!["PING", "LSWORKFLOWS", &regis_str];
        for zmq_s in all_happies {
            let zmq_msg = ZmqMessage::from(zmq_s);
            let res = PrincipalAPI::try_from(zmq_msg);
            dbg!(&res);
            assert!(res.is_ok())
        }
    }

    #[tokio::test]
    async fn test_handle_cli_message_all_happy() {
        // e2e integration test of db crudvia the server
        let test_params: Vec<(&str, Box<dyn Fn(ClientResponseMessage) -> bool>, usize)> = vec![
            // ("PING", Box::new(|r: ClientResponseMessage| r == ClientResponseMessage::Pong), 0),
            (
                "LSWORKFLOWS",
                Box::new(|r: ClientResponseMessage| {
                    r == ClientResponseMessage::SuccessWithPayload("[]".to_string())
                }),
                0,
            ),
            (
                "REGISTERAGENT\x01localhost-8999\x013",
                Box::new(|r: ClientResponseMessage| r == ClientResponseMessage::Success),
                0,
            ),
        ];

        let mut server = PrincipalServer::new(
            "fake_ins".to_string(),
            get_workflowstore().await,
            DBClient::new(None).unwrap(),
        )
        .unwrap();
        for (zmq_s, assertion_fn, exp_exit_code) in test_params {
            println!("Testing {zmq_s}");
            let zmq_msg = ZmqMessage::from(zmq_s);
            let ar = PrincipalAPI::try_from(zmq_msg)
                .expect("Should be able to unwrap the agent from ZMQ command");
            let (resp, exit_code) = server.handle_client_message(ar).await;
            dbg!(&resp);
            assertion_fn(resp);
            assert_eq!(exit_code, exp_exit_code);
        }
    }

    #[tokio::test]
    async fn test_register_agent_new() {
        let mut server = PrincipalServer::new(
            "fake_ins".to_string(),
            get_workflowstore().await,
            DBClient::new(None).unwrap(),
        )
        .unwrap();
        let agent_id = String::from("localhost-4567");
        let (resp, exit_code) = server.register_agent(&agent_id).await;
        {
            server.state.live_agents.pop().await.unwrap();
        }
        assert!(resp == ClientResponseMessage::Success);
        assert!(exit_code == 0)
    }

    #[tokio::test]
    async fn test_register_agent_already_exists() {
        let mut server = PrincipalServer::new(
            "fake_ins".to_string(),
            get_workflowstore().await,
            DBClient::new(None).unwrap(),
        )
        .unwrap();
        let agent_id = String::from("localhost-4567");
        server.register_agent(&agent_id).await;
        let old_timestamp = {
            server
                .state
                .live_agents
                .pop()
                .await
                .unwrap()
                .get_last_ping_ts()
        };
        sleep(Duration::from_micros(10));
        let (resp, exit_code) = server.register_agent(&agent_id).await;
        let new_timestamp = {
            server
                .state
                .live_agents
                .pop()
                .await
                .unwrap()
                .get_last_ping_ts()
        };
        assert!(new_timestamp > old_timestamp);
        assert!(resp == ClientResponseMessage::Success);
        assert!(exit_code == 0)
    }

    #[tokio::test]
    async fn test_workflow_tracking_on_running_status() {
        let mut server = PrincipalServer::new(
            "fake_ins".to_string(),
            get_workflowstore().await,
            DBClient::new(None).unwrap(),
        )
        .unwrap();

        let agent_id = "test-agent-001".to_string();
        let workflow_id = "test-workflow".to_string();
        let workflow_instance_id = "test-instance-001".to_string();

        // Send RUNNING status update
        let msg = PrincipalAPI::WorkflowStatusUpdate(
            agent_id.clone(),
            workflow_id.clone(),
            workflow_instance_id.clone(),
            cdktr_core::models::RunStatus::RUNNING,
        );

        server.handle_client_message(msg).await;

        // Verify workflow is tracked
        let agent_wf_map = server.state.agent_workflows.lock().await;
        assert!(agent_wf_map.contains_key(&agent_id));
        assert!(
            agent_wf_map
                .get(&agent_id)
                .unwrap()
                .contains_key(&workflow_instance_id)
        );
    }

    #[tokio::test]
    async fn test_workflow_tracking_multiple_workflows() {
        let mut server = PrincipalServer::new(
            "fake_ins".to_string(),
            get_workflowstore().await,
            DBClient::new(None).unwrap(),
        )
        .unwrap();

        let agent_id = "test-agent-001".to_string();
        let workflow_id = "test-workflow".to_string();

        // Add multiple workflow instances
        for i in 1..=3 {
            let msg = PrincipalAPI::WorkflowStatusUpdate(
                agent_id.clone(),
                workflow_id.clone(),
                format!("test-instance-00{}", i),
                cdktr_core::models::RunStatus::RUNNING,
            );
            server.handle_client_message(msg).await;
        }

        // Verify all workflows are tracked
        let agent_wf_map = server.state.agent_workflows.lock().await;
        assert_eq!(agent_wf_map.get(&agent_id).unwrap().len(), 3);
    }

    #[tokio::test]
    async fn test_workflow_tracking_removal_on_completed() {
        let mut server = PrincipalServer::new(
            "fake_ins".to_string(),
            get_workflowstore().await,
            DBClient::new(None).unwrap(),
        )
        .unwrap();

        let agent_id = "test-agent-001".to_string();
        let workflow_id = "test-workflow".to_string();
        let workflow_instance_id = "test-instance-001".to_string();

        // Add workflow
        let msg_running = PrincipalAPI::WorkflowStatusUpdate(
            agent_id.clone(),
            workflow_id.clone(),
            workflow_instance_id.clone(),
            cdktr_core::models::RunStatus::RUNNING,
        );
        server.handle_client_message(msg_running).await;

        // Complete workflow
        let msg_completed = PrincipalAPI::WorkflowStatusUpdate(
            agent_id.clone(),
            workflow_id.clone(),
            workflow_instance_id.clone(),
            cdktr_core::models::RunStatus::COMPLETED,
        );
        server.handle_client_message(msg_completed).await;

        // Verify workflow is removed and agent entry is cleaned up
        let agent_wf_map = server.state.agent_workflows.lock().await;
        assert!(!agent_wf_map.contains_key(&agent_id));
    }

    #[tokio::test]
    async fn test_workflow_tracking_removal_on_failed() {
        let mut server = PrincipalServer::new(
            "fake_ins".to_string(),
            get_workflowstore().await,
            DBClient::new(None).unwrap(),
        )
        .unwrap();

        let agent_id = "test-agent-001".to_string();
        let workflow_id = "test-workflow".to_string();
        let workflow_instance_id = "test-instance-001".to_string();

        // Add workflow
        let msg_running = PrincipalAPI::WorkflowStatusUpdate(
            agent_id.clone(),
            workflow_id.clone(),
            workflow_instance_id.clone(),
            cdktr_core::models::RunStatus::RUNNING,
        );
        server.handle_client_message(msg_running).await;

        // Fail workflow
        let msg_failed = PrincipalAPI::WorkflowStatusUpdate(
            agent_id.clone(),
            workflow_id.clone(),
            workflow_instance_id.clone(),
            cdktr_core::models::RunStatus::FAILED,
        );
        server.handle_client_message(msg_failed).await;

        // Verify workflow is removed
        let agent_wf_map = server.state.agent_workflows.lock().await;
        assert!(!agent_wf_map.contains_key(&agent_id));
    }

    #[tokio::test]
    async fn test_workflow_tracking_partial_cleanup() {
        let mut server = PrincipalServer::new(
            "fake_ins".to_string(),
            get_workflowstore().await,
            DBClient::new(None).unwrap(),
        )
        .unwrap();

        let agent_id = "test-agent-001".to_string();
        let workflow_id = "test-workflow".to_string();

        // Add two workflows
        for i in 1..=2 {
            let msg = PrincipalAPI::WorkflowStatusUpdate(
                agent_id.clone(),
                workflow_id.clone(),
                format!("test-instance-00{}", i),
                cdktr_core::models::RunStatus::RUNNING,
            );
            server.handle_client_message(msg).await;
        }

        // Complete one workflow
        let msg_completed = PrincipalAPI::WorkflowStatusUpdate(
            agent_id.clone(),
            workflow_id.clone(),
            "test-instance-001".to_string(),
            cdktr_core::models::RunStatus::COMPLETED,
        );
        server.handle_client_message(msg_completed).await;

        // Verify agent still exists with one workflow
        let agent_wf_map = server.state.agent_workflows.lock().await;
        assert!(agent_wf_map.contains_key(&agent_id));
        assert_eq!(agent_wf_map.get(&agent_id).unwrap().len(), 1);
        assert!(
            agent_wf_map
                .get(&agent_id)
                .unwrap()
                .contains_key("test-instance-002")
        );
    }

    #[tokio::test]
    async fn test_state_starts_empty() {
        let server = PrincipalServer::new(
            "fake_ins".to_string(),
            get_workflowstore().await,
            DBClient::new(None).unwrap(),
        )
        .unwrap();

        let state = server.state();
        tokio::spawn(async move {
            let map = state.agent_workflows.lock().await;
            assert_eq!(map.len(), 0); // Initially empty
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn test_get_registered_agents_empty() {
        let mut server = PrincipalServer::new(
            "fake_ins".to_string(),
            get_workflowstore().await,
            DBClient::new(None).unwrap(),
        )
        .unwrap();

        let (response, exit_code) = server
            .handle_client_message(PrincipalAPI::GetRegisteredAgents)
            .await;

        assert_eq!(exit_code, 0);
        match response {
            ClientResponseMessage::SuccessWithPayload(payload) => {
                let agents: Vec<cdktr_api::models::AgentInfo> =
                    serde_json::from_str(&payload).unwrap();
                assert_eq!(agents.len(), 0);
            }
            _ => panic!("Expected SuccessWithPayload"),
        }
    }

    #[tokio::test]
    async fn test_get_registered_agents_with_agents() {
        let mut server = PrincipalServer::new(
            "fake_ins".to_string(),
            get_workflowstore().await,
            DBClient::new(None).unwrap(),
        )
        .unwrap();

        // Register two agents
        let agent1_id = "agent-test-001".to_string();
        let agent2_id = "agent-test-002".to_string();

        server
            .handle_client_message(PrincipalAPI::RegisterAgent(agent1_id.clone()))
            .await;
        server
            .handle_client_message(PrincipalAPI::RegisterAgent(agent2_id.clone()))
            .await;

        // Get registered agents
        let (response, exit_code) = server
            .handle_client_message(PrincipalAPI::GetRegisteredAgents)
            .await;

        assert_eq!(exit_code, 0);
        match response {
            ClientResponseMessage::SuccessWithPayload(payload) => {
                let agents: Vec<cdktr_api::models::AgentInfo> =
                    serde_json::from_str(&payload).unwrap();
                assert_eq!(agents.len(), 2);

                let agent_ids: Vec<String> = agents.iter().map(|a| a.agent_id.clone()).collect();
                assert!(agent_ids.contains(&agent1_id));
                assert!(agent_ids.contains(&agent2_id));
            }
            _ => panic!("Expected SuccessWithPayload"),
        }
    }
}
