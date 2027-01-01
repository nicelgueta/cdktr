use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use async_trait::async_trait;
use cdktr_api::models::ClientResponseMessage;
use cdktr_core::exceptions::GenericError;
use cdktr_core::zmq_helpers::{ConnectionRequest, get_server_tcp_uri, get_zmq_router};
use log::{error, info, warn};
use tokio::sync::mpsc;

use zeromq::ZmqMessage;
use zeromq::{SocketRecv, SocketSend};

/// A response that is computed off the server loop (for example a slow DB
/// query) and sent back to the client when it completes.
pub type DeferredResponse = Pin<Box<dyn Future<Output = ClientResponseMessage> + Send + 'static>>;

/// What a server does with one request.
pub enum Dispatch {
    /// Reply now with this response and exit code. A non-zero exit code stops the server.
    Ready(ClientResponseMessage, usize),
    /// Reply when this future completes. The server loop keeps handling other
    /// requests in the meantime.
    Deferred(DeferredResponse),
}

/// Server trait implemented by the principal to handle incoming requests.
///
/// The transport is a ROUTER socket serving long-lived DEALER clients.
///
/// Frame protocol (DEALER → ROUTER, no empty delimiter):
/// - Incoming: `[identity][request_id][data]` (request-id clients) or
///   `[identity][data]` (legacy clients)
/// - Outgoing: the same envelope with the reply in place of `data`
///
/// Because every reply carries the client's request id, replies can be sent in
/// any order: fast requests are answered inline while slow ones
/// ([`Dispatch::Deferred`]) run concurrently and reply when done.
///
/// Implementors only see the decoded request via `dispatch`.
#[async_trait]
pub trait Server<RT>
where
    RT: TryFrom<ZmqMessage, Error = GenericError> + Send + 'static,
{
    /// Decide how to answer a request. This runs on the server loop, so it must
    /// be quick: anything slow should be returned as `Dispatch::Deferred`.
    async fn dispatch(&mut self, cli_msg: RT) -> Dispatch;

    /// Handle a request and wait for its response, including deferred ones.
    #[allow(dead_code)] // used in tests
    async fn handle_client_message(&mut self, cli_msg: RT) -> (ClientResponseMessage, usize) {
        match self.dispatch(cli_msg).await {
            Dispatch::Ready(resp, code) => (resp, code),
            Dispatch::Deferred(fut) => (fut.await, 0),
        }
    }

    /// Bind a ROUTER socket and run the request-handling loop until a non-zero
    /// exit code is returned.
    #[allow(dead_code)]
    async fn start(&mut self, current_host: &str, port: usize) -> Result<usize, GenericError> {
        self.start_with_local(current_host, port, None).await
    }

    /// Like `start`, but also serves requests from in-process callers through
    /// `local` (see `PrincipalConnection::in_process`).
    async fn start_with_local(
        &mut self,
        current_host: &str,
        port: usize,
        mut local: Option<mpsc::Receiver<ConnectionRequest>>,
    ) -> Result<usize, GenericError> {
        info!(
            "SERVER: Starting ROUTER server on tcp://{}:{}",
            current_host, port
        );
        let router = get_zmq_router(&get_server_tcp_uri(current_host, port)).await?;
        info!("SERVER: ROUTER socket bound successfully");
        let (mut router_tx, mut router_rx) = router.split();

        // read the socket on its own task so a pending recv is never cancelled
        let (incoming_tx, mut incoming) = mpsc::channel::<ZmqMessage>(1024);
        let reader = tokio::spawn(async move {
            loop {
                match router_rx.recv().await {
                    Ok(msg) => {
                        if incoming_tx.send(msg).await.is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        error!("ROUTER recv error: {}", e);
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }
            }
        });

        // replies from deferred handlers
        let (deferred_tx, mut deferred_rx) = mpsc::channel::<ZmqMessage>(1024);

        let exit_code = loop {
            tokio::select! {
                msg = incoming.recv() => {
                    let Some(mut zmq_recv) = msg else {
                        break 0;
                    };
                    // [identity, request_id, data] or legacy [identity, data]
                    let envelope_len = if zmq_recv.len() >= 3 { 2 } else { 1 };
                    let data_msg = zmq_recv.split_off(envelope_len);
                    let envelope = zmq_recv;

                    let dispatch = match RT::try_from(data_msg) {
                        Ok(cli_msg) => self.dispatch(cli_msg).await,
                        Err(e) => {
                            warn!("Failed to parse client message: {}", e);
                            Dispatch::Ready(ClientResponseMessage::ClientError(e.to_string()), 0)
                        }
                    };
                    match dispatch {
                        Dispatch::Ready(response, exit_code) => {
                            let mut reply_msg: ZmqMessage = response.into();
                            reply_msg.prepend(&envelope);
                            if let Err(e) = router_tx.send(reply_msg).await {
                                error!("ROUTER send error: {}", e);
                            }
                            if exit_code > 0 {
                                break exit_code;
                            }
                        }
                        Dispatch::Deferred(fut) => {
                            let deferred_tx = deferred_tx.clone();
                            tokio::spawn(async move {
                                let mut reply_msg: ZmqMessage = fut.await.into();
                                reply_msg.prepend(&envelope);
                                let _ = deferred_tx.send(reply_msg).await;
                            });
                        }
                    }
                }
                Some(reply_msg) = deferred_rx.recv() => {
                    if let Err(e) = router_tx.send(reply_msg).await {
                        error!("ROUTER send error: {}", e);
                    }
                }
                Some((msg, reply_tx)) = async {
                    match local.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    let dispatch = match RT::try_from(msg) {
                        Ok(cli_msg) => self.dispatch(cli_msg).await,
                        Err(e) => Dispatch::Ready(ClientResponseMessage::ClientError(e.to_string()), 0),
                    };
                    match dispatch {
                        Dispatch::Ready(response, exit_code) => {
                            let _ = reply_tx.send(Ok(response.into()));
                            if exit_code > 0 {
                                break exit_code;
                            }
                        }
                        Dispatch::Deferred(fut) => {
                            tokio::spawn(async move {
                                let _ = reply_tx.send(Ok(fut.await.into()));
                            });
                        }
                    }
                }
            }
        };
        reader.abort();
        Ok(exit_code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeromq::{DealerSocket, Socket, SocketRecv, SocketSend};

    /// Newtype so we can implement TryFrom<ZmqMessage> without conflicting with the
    /// blanket impl that already exists in the zeromq crate for String.
    struct TestCmd(String);

    impl TryFrom<ZmqMessage> for TestCmd {
        type Error = GenericError;
        fn try_from(msg: ZmqMessage) -> Result<Self, Self::Error> {
            String::try_from(msg)
                .map(TestCmd)
                .map_err(|e| GenericError::ZMQError(e.to_string()))
        }
    }

    struct EchoServer;

    #[async_trait::async_trait]
    impl Server<TestCmd> for EchoServer {
        async fn dispatch(&mut self, cli_msg: TestCmd) -> Dispatch {
            // "SLOW:<ms>:<payload>" replies after a delay without blocking the loop
            if let Some(rest) = cli_msg.0.strip_prefix("SLOW:") {
                let (ms, payload) = rest.split_once(':').unwrap();
                let ms: u64 = ms.parse().unwrap();
                let payload = payload.to_string();
                return Dispatch::Deferred(Box::pin(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                    ClientResponseMessage::SuccessWithPayload(payload)
                }));
            }
            // Echo the payload back; exit on "QUIT"
            let exit = if cli_msg.0 == "QUIT" { 1 } else { 0 };
            Dispatch::Ready(ClientResponseMessage::SuccessWithPayload(cli_msg.0), exit)
        }
    }

    fn free_port() -> usize {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port() as usize
    }

    /// A slow (deferred) request must not hold up fast requests on the same
    /// connection, and each reply must reach the request that asked for it.
    #[tokio::test]
    async fn test_slow_request_does_not_block_fast_ones() {
        use cdktr_core::zmq_helpers::PrincipalConnection;
        let port = free_port();
        tokio::spawn(async move { EchoServer.start("127.0.0.1", port).await.unwrap() });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let conn = PrincipalConnection::new("127.0.0.1", port);
        let slow_conn = conn.clone();
        let slow =
            tokio::spawn(
                async move { slow_conn.request(ZmqMessage::from("SLOW:1500:slow")).await },
            );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let started = std::time::Instant::now();
        let fast = conn.request(ZmqMessage::from("fast")).await.unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_millis(1000),
            "fast request waited behind the slow one"
        );
        assert_eq!(
            ClientResponseMessage::from(fast),
            ClientResponseMessage::SuccessWithPayload("fast".to_string())
        );
        let slow = slow.await.unwrap().unwrap();
        assert_eq!(
            ClientResponseMessage::from(slow),
            ClientResponseMessage::SuccessWithPayload("slow".to_string())
        );
    }

    /// A reply that arrives after its request timed out is discarded, not
    /// handed to the next caller.
    #[tokio::test]
    async fn test_late_reply_is_not_delivered_to_next_request() {
        use cdktr_core::zmq_helpers::PrincipalConnection;
        let port = free_port();
        tokio::spawn(async move { EchoServer.start("127.0.0.1", port).await.unwrap() });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let conn = PrincipalConnection::new("127.0.0.1", port);
        let timeout_ms = cdktr_core::utils::get_default_zmq_timeout().as_millis() as u64;
        let late = conn
            .request(ZmqMessage::from(format!("SLOW:{}:late", timeout_ms + 500)))
            .await;
        assert!(matches!(late, Err(GenericError::ZMQTimeoutError)));
        // the late reply lands while this request is in flight
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let next = conn
            .request(ZmqMessage::from("SLOW:800:next"))
            .await
            .unwrap();
        assert_eq!(
            ClientResponseMessage::from(next),
            ClientResponseMessage::SuccessWithPayload("next".to_string())
        );
    }

    /// A peer can vanish without the socket reporting it. One unanswered
    /// request must be enough to make the connection reconnect.
    #[tokio::test]
    async fn test_connection_recovers_after_peer_goes_silent() {
        use cdktr_core::zmq_helpers::PrincipalConnection;
        let port = free_port();
        tokio::spawn(async move { EchoServer.start("127.0.0.1", port).await });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        // a proxy whose first connection goes silent, but stays open, on demand
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_port = listener.local_addr().unwrap().port() as usize;
        let (silence, silenced) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let mut silenced = Some(silenced);
            while let Ok((mut client, _)) = listener.accept().await {
                let silenced = silenced.take();
                tokio::spawn(async move {
                    let mut server = tokio::net::TcpStream::connect(("127.0.0.1", port as u16))
                        .await
                        .unwrap();
                    let forward = tokio::io::copy_bidirectional(&mut client, &mut server);
                    match silenced {
                        Some(silenced) => {
                            tokio::select! { _ = forward => return, _ = silenced => {} }
                            std::future::pending::<()>().await
                        }
                        None => {
                            let _ = forward.await;
                        }
                    }
                });
            }
        });

        let conn = PrincipalConnection::new("127.0.0.1", proxy_port);
        conn.request(ZmqMessage::from("one")).await.unwrap();
        silence.send(()).unwrap();
        let lost = conn.request(ZmqMessage::from("two")).await;
        assert!(matches!(lost, Err(GenericError::ZMQTimeoutError)));
        let reply = conn.request(ZmqMessage::from("three")).await.unwrap();
        assert_eq!(
            ClientResponseMessage::from(reply),
            ClientResponseMessage::SuccessWithPayload("three".to_string())
        );
    }

    /// In-process requests are served by the same loop.
    #[tokio::test]
    async fn test_in_process_requests() {
        use cdktr_core::zmq_helpers::PrincipalConnection;
        let port = free_port();
        let (conn, rx) = PrincipalConnection::in_process(8);
        tokio::spawn(async move {
            EchoServer
                .start_with_local("127.0.0.1", port, Some(rx))
                .await
                .unwrap()
        });
        let r = conn.request(ZmqMessage::from("hello")).await.unwrap();
        assert_eq!(
            ClientResponseMessage::from(r),
            ClientResponseMessage::SuccessWithPayload("hello".to_string())
        );
        let r = conn
            .request(ZmqMessage::from("SLOW:10:later"))
            .await
            .unwrap();
        assert_eq!(
            ClientResponseMessage::from(r),
            ClientResponseMessage::SuccessWithPayload("later".to_string())
        );
    }

    #[tokio::test]
    async fn test_router_server_request_reply() {
        let port = free_port();

        tokio::spawn(async move {
            let mut server = EchoServer;
            server.start("127.0.0.1", port).await.unwrap();
        });

        // Give the server time to bind
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let mut dealer = DealerSocket::new();
        dealer
            .connect(&format!("tcp://127.0.0.1:{}", port))
            .await
            .unwrap();

        // PING → expect SuccessWithPayload("PING") on the wire ("SUCCESS\x01PING")
        dealer.send(ZmqMessage::from("PING")).await.unwrap();
        let reply = dealer.recv().await.unwrap();
        let reply_str = String::try_from(reply).unwrap();
        assert!(
            reply_str.contains("PING"),
            "Expected reply to contain PING, got: {}",
            reply_str
        );

        // Send QUIT to trigger server exit
        dealer.send(ZmqMessage::from("QUIT")).await.unwrap();
        let _ = dealer.recv().await;
    }
}
