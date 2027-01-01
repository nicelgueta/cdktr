use std::time::Duration;

use cdktr_core::{
    exceptions::{GenericError, cdktr_result},
    get_cdktr_setting,
    zmq_helpers::{ZMQ_MESSAGE_DELIMITER, get_server_tcp_uri, get_zmq_sub},
};
use log::warn;
use tokio::sync::mpsc::Sender;
use zeromq::{SocketRecv, SubSocket};

use crate::log_manager::model::LogMessage;

/// ZMQ subscriptions match by prefix and every log message starts with
/// `workflow_id` followed by the delimiter, so subscribing to the id plus the
/// delimiter matches that workflow exactly (`etl` no longer matches `etl_daily`).
/// An empty topic subscribes to everything.
fn subscription_for(workflow_id: &str) -> String {
    if workflow_id.is_empty() {
        String::new()
    } else {
        format!("{}{}", workflow_id, ZMQ_MESSAGE_DELIMITER as char)
    }
}

pub struct LogsClient {
    client_name: String,
    sub_socket: SubSocket,
}

impl LogsClient {
    /// Creates a new instance of the logs client
    /// Args:
    ///     client_name: name of the client instance
    ///     topic: id of the workflow to subscribe to.
    ///         This should be the file stem of the workflow yml, eg: <my_workflow.yml> (my_workflow)
    ///         Will subscribe to all running instances of the same workflow
    pub async fn new(client_name: String, topic: &str) -> Result<Self, GenericError> {
        let logs_pub_port = get_cdktr_setting!(CDKTR_LOGS_PUBLISHING_PORT, usize);
        let prin_host = get_cdktr_setting!(CDKTR_PRINCIPAL_HOST);
        Self::new_from_uri(
            client_name,
            &get_server_tcp_uri(&prin_host, logs_pub_port),
            topic,
        )
        .await
    }

    async fn new_from_uri(
        client_name: String,
        uri: &str,
        topic: &str,
    ) -> Result<Self, GenericError> {
        Ok(LogsClient {
            client_name,
            sub_socket: get_zmq_sub(uri, &subscription_for(topic)).await?,
        })
    }

    pub async fn listen(
        &mut self,
        tx: Sender<LogMessage>,
        loop_timeout: Option<Duration>,
    ) -> Result<(), GenericError> {
        if let Some(to) = loop_timeout {
            if let Err(_e) = tokio::time::timeout(to, self.listen_loop(tx)).await {
                return Err(GenericError::PrincipalTimeoutError);
            } else {
                Ok(())
            }
        } else {
            self.listen_loop(tx).await
        }
    }

    async fn listen_loop(&mut self, tx: Sender<LogMessage>) -> Result<(), GenericError> {
        loop {
            let msg = LogMessage::try_from(cdktr_result(self.sub_socket.recv().await)?)?;
            match tx.send(msg).await {
                Ok(_) => (),
                Err(_e) => {
                    warn!(
                        "Failed to send received log manager to {}",
                        &self.client_name
                    )
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeromq::{Endpoint, PubSocket, Socket, SocketSend};

    fn log_for(workflow_id: &str, payload: &str) -> LogMessage {
        LogMessage::new(
            workflow_id.to_string(),
            "name".to_string(),
            "ins".to_string(),
            "task".to_string(),
            "task_ins".to_string(),
            0,
            "INFO".to_string(),
            payload.to_string(),
        )
    }

    #[tokio::test]
    async fn test_tailing_a_workflow_ignores_ids_with_same_prefix() {
        let mut publisher = PubSocket::new();
        let port = match publisher.bind("tcp://127.0.0.1:0").await.unwrap() {
            Endpoint::Tcp(_, p) => p,
            _ => unreachable!(),
        };
        let mut client = LogsClient::new_from_uri(
            "test".to_string(),
            &format!("tcp://127.0.0.1:{port}"),
            "etl",
        )
        .await
        .unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        tokio::spawn(async move { client.listen(tx, None).await });
        // let the subscription reach the publisher
        tokio::time::sleep(Duration::from_millis(200)).await;

        publisher
            .send(log_for("etl_daily", "wrong").into())
            .await
            .unwrap();
        publisher
            .send(log_for("etl", "right").into())
            .await
            .unwrap();

        let got = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("no log received")
            .unwrap();
        assert_eq!(got.workflow_id, "etl");
        assert_eq!(got.payload, "right");
        assert!(
            tokio::time::timeout(Duration::from_millis(200), rx.recv())
                .await
                .is_err(),
            "received a log for another workflow"
        );
    }

    #[test]
    fn test_empty_topic_subscribes_to_everything() {
        assert_eq!(subscription_for(""), "");
    }
}
