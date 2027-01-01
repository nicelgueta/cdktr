use async_trait::async_trait;
use cdktr_api::{PrincipalAPI, models::ClientResponseMessage};
use cdktr_core::{
    exceptions::GenericError, utils::get_principal_uri, zmq_helpers::PrincipalConnection,
};

/// The event listener trait is for implementing components that
/// listen to external events and send to the principal to trigger workflows
#[async_trait]
pub trait EventListener {
    async fn start_listening(&mut self) -> Result<(), GenericError>;
    async fn run_workflow(&mut self, workflow_id: &str) -> Result<(), GenericError> {
        // one shared connection per process rather than a new socket per call
        let connection = PrincipalConnection::shared(get_principal_uri());
        let msg = PrincipalAPI::run_task(workflow_id).into();
        let response = connection.request(msg).await?;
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
