use std::time::Duration;

use crate::{
    exceptions::{GenericError, ZMQParseError},
    macros,
    utils::get_default_zmq_timeout,
};
use log::{debug, info, warn};
use std::{collections::HashMap, sync::OnceLock};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{Instant, sleep_until, timeout},
};
use zeromq::{
    DealerSendHalf, DealerSocket, PubSocket, PullSocket, PushSocket, RepSocket, ReqSocket,
    RouterSocket, Socket, SocketRecv, SocketSend, SubSocket, ZmqMessage,
};

pub static ZMQ_MESSAGE_DELIMITER: u8 = b'\x01';

pub async fn get_zmq_req(endpoint_uri: &str) -> Result<ReqSocket, GenericError> {
    let mut req = ReqSocket::new();
    req.connect(endpoint_uri)
        .await
        .map_err(|e| GenericError::ZMQParseError(ZMQParseError::ParseError(e.to_string())))?;
    Ok(req)
}

pub async fn get_zmq_rep(endpoint_uri: &str) -> Result<RepSocket, GenericError> {
    let mut rep = RepSocket::new();
    rep.bind(endpoint_uri)
        .await
        .map_err(|e| GenericError::ZMQParseError(ZMQParseError::ParseError(e.to_string())))?;
    Ok(rep)
}

/// Creates a DEALER socket and connects to the given URI.
/// For use as the client side of a long-lived DEALER-ROUTER connection.
pub async fn get_zmq_dealer(endpoint_uri: &str) -> Result<DealerSocket, GenericError> {
    let mut dealer = DealerSocket::new();
    dealer
        .connect(endpoint_uri)
        .await
        .map_err(|e| GenericError::ZMQError(e.to_string()))?;
    Ok(dealer)
}

/// Creates a ROUTER socket and binds to the given URI.
/// For use as the server side of a DEALER-ROUTER fan-in.
pub async fn get_zmq_router(endpoint_uri: &str) -> Result<RouterSocket, GenericError> {
    let mut router = RouterSocket::new();
    router
        .bind(endpoint_uri)
        .await
        .map_err(|e| GenericError::ZMQParseError(ZMQParseError::ParseError(e.to_string())))?;
    Ok(router)
}

/// Send a single ZMQ message and receive a reply using an ephemeral DEALER socket.
/// Functionally equivalent to send_recv_with_timeout but uses DEALER instead of REQ,
/// which means the connection is no longer tracked by the server after the response,
/// avoiding file-descriptor accumulation on the server side.
pub async fn send_recv_dealer_with_timeout(
    tcp_uri: String,
    zmq_msg: ZmqMessage,
    duration: Duration,
) -> Result<ZmqMessage, GenericError> {
    let join_res = tokio::spawn(timeout(duration, async move {
        let mut dealer = get_zmq_dealer(&tcp_uri).await?;
        dealer
            .send(zmq_msg)
            .await
            .map_err(|e| GenericError::ZMQError(e.to_string()))?;
        dealer
            .recv()
            .await
            .map_err(|e| GenericError::ZMQError(e.to_string()))
    }))
    .await;

    match join_res {
        Ok(time_r) => match time_r {
            Ok(zmq_r) => zmq_r,
            Err(_e) => Err(GenericError::ZMQTimeoutError),
        },
        Err(e) => Err(GenericError::RuntimeError(e.to_string())),
    }
}

pub async fn get_zmq_pub(endpoint_uri: &str) -> Result<PubSocket, GenericError> {
    let mut pub_socket = PubSocket::new();
    pub_socket
        .bind(endpoint_uri)
        .await
        .map_err(|e| GenericError::ZMQParseError(ZMQParseError::ParseError(e.to_string())))?;
    Ok(pub_socket)
}

pub async fn get_zmq_sub(endpoint_uri: &str, topic: &str) -> Result<SubSocket, GenericError> {
    let mut sub_socket = SubSocket::new();
    sub_socket
        .connect(endpoint_uri)
        .await
        .map_err(|e| GenericError::ZMQParseError(ZMQParseError::ParseError(e.to_string())))?;
    sub_socket
        .subscribe(topic)
        .await
        .map_err(|e| GenericError::ZMQParseError(ZMQParseError::ParseError(e.to_string())))?;
    Ok(sub_socket)
}

pub async fn get_zmq_pull(endpoint_uri: &str) -> Result<PullSocket, GenericError> {
    let mut pull_socket = PullSocket::new();
    pull_socket
        .bind(endpoint_uri)
        .await
        .map_err(|e| GenericError::ZMQParseError(ZMQParseError::ParseError(e.to_string())))?;
    Ok(pull_socket)
}

pub async fn get_zmq_push(endpoint_uri: &str) -> Result<PushSocket, GenericError> {
    let cnxn_timeout = macros::internal_get_cdktr_setting!(CDKTR_DEFAULT_ZMQ_TIMEOUT_MS, usize);
    let push_socket_res = timeout(Duration::from_millis(cnxn_timeout as u64), async {
        let mut push_socket = PushSocket::new();
        push_socket
            .connect(endpoint_uri)
            .await
            .map_err(|e| GenericError::ZMQParseError(ZMQParseError::ParseError(e.to_string())))?;
        Ok(push_socket)
    })
    .await
    .map_err(|_e| GenericError::ZMQTimeoutError)?;
    push_socket_res
}

pub fn get_server_tcp_uri(host: &str, port: usize) -> String {
    return format!("tcp://{host}:{port}");
}

/// calling .await on a ReqSocket.recv() or ReqSocket.send() could hang if the message receiver has died
/// so this function spawns the recv in a separate coroutine and
/// the calling process waits on a responds from the join handle. Given a certain
/// duration if no response is received it kills the spawned coroutine and
/// returns an error
pub async fn send_recv_with_timeout(
    tcp_uri: String,
    zmq_msg: ZmqMessage,
    duration: Duration,
) -> Result<ZmqMessage, GenericError> {
    // spawn the timeout coroutine
    let join_res = tokio::spawn(timeout(duration, async move {
        let mut req = get_zmq_req(&tcp_uri).await?;
        let send_res = req.send(zmq_msg).await;
        match send_res {
            Ok(_) => {
                let recv_res = req.recv().await;
                match recv_res {
                    Ok(zmq_msg) => Ok(zmq_msg),
                    Err(e) => Err(GenericError::ZMQParseError(ZMQParseError::ParseError(
                        e.to_string(),
                    ))),
                }
            }
            Err(e) => Err(GenericError::ZMQParseError(ZMQParseError::ParseError(
                e.to_string(),
            ))),
        }
    }))
    .await;

    // handle the outcome
    match join_res {
        Ok(time_r) => match time_r {
            Ok(zmq_r) => match zmq_r {
                Ok(msg) => Ok(msg),
                Err(e) => Err(GenericError::ZMQParseError(ZMQParseError::ParseError(
                    format!("ZMQ failure: {}", e.to_string()),
                ))),
            },
            Err(_e) => Err(GenericError::ZMQTimeoutError),
        },
        Err(e) => Err(GenericError::RuntimeError(e.to_string())),
    }
}

pub async fn push_with_timeout(
    push_socket: &mut PushSocket,
    duration: Duration,
    msg: ZmqMessage,
) -> Result<(), GenericError> {
    let push_res = timeout(duration, push_socket.send(msg)).await;
    match push_res {
        Ok(r) => match r {
            Ok(()) => Ok(()),
            Err(e) => Err(GenericError::ZMQParseError(ZMQParseError::ParseError(
                e.to_string(),
            ))),
        },
        Err(_e) => Err(GenericError::ZMQTimeoutError),
    }
}

pub async fn sub_with_timeout(
    sub_socket: &mut SubSocket,
    duration: Duration,
) -> Result<ZmqMessage, GenericError> {
    let push_res = timeout(duration, sub_socket.recv()).await;
    match push_res {
        Ok(r) => match r {
            Ok(zmq_msg) => Ok(zmq_msg),
            Err(e) => Err(GenericError::ZMQParseError(ZMQParseError::ParseError(
                e.to_string(),
            ))),
        },
        Err(_e) => Err(GenericError::ZMQTimeoutError),
    }
}

pub fn format_zmq_msg_str(args: Vec<&str>) -> String {
    let mut zmq_str = String::new();
    match args.len() {
        0 => zmq_str,
        1 => {
            zmq_str.push_str(args[0]);
            zmq_str
        }
        _ => {
            zmq_str.push_str(args[0]);
            for arg in &args[1..] {
                zmq_str.push(ZMQ_MESSAGE_DELIMITER as char);
                zmq_str.push_str(arg);
            }
            zmq_str
        }
    }
}

/// A request for a [`PrincipalConnection`] consumer: the message and where to
/// send the reply.
pub type ConnectionRequest = (
    ZmqMessage,
    oneshot::Sender<Result<ZmqMessage, GenericError>>,
);

/// A cheaply-cloneable handle for sending requests to the principal.
///
/// Over TCP, all clones share one long-lived DEALER socket owned by an actor
/// task. Every request carries a request-ID frame (`[id][payload]`) which the
/// server echoes back, so many requests can be in flight at once and replies
/// may arrive in any order. A reply that arrives after its request timed out
/// is matched by ID and discarded, so it can never be handed to a different
/// caller.
///
/// A connection can also be in-process (see [`PrincipalConnection::in_process`]),
/// in which case requests go straight to the server loop over a channel.
#[derive(Clone)]
pub struct PrincipalConnection {
    tx: mpsc::Sender<ConnectionRequest>,
}

impl PrincipalConnection {
    pub fn new(host: &str, port: usize) -> Self {
        Self::new_from_uri(get_server_tcp_uri(host, port))
    }

    /// Create a connection from a full TCP URI string (e.g. "tcp://127.0.0.1:5555").
    pub fn new_from_uri(uri: String) -> Self {
        let (tx, rx) = mpsc::channel(256);
        tokio::spawn(connection_actor(uri, rx));
        Self { tx }
    }

    /// Returns a process-wide connection for `uri`, creating it on first use.
    ///
    /// Use this for one-off calls instead of creating a new connection (and
    /// socket) per request. If the runtime that owned a cached connection has
    /// gone away, a fresh one is created.
    pub fn shared(uri: String) -> Self {
        static SHARED: OnceLock<std::sync::Mutex<HashMap<String, PrincipalConnection>>> =
            OnceLock::new();
        let mut map = SHARED
            .get_or_init(|| std::sync::Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(conn) = map.get(&uri) {
            if !conn.tx.is_closed() {
                return conn.clone();
            }
        }
        let conn = Self::new_from_uri(uri.clone());
        map.insert(uri, conn.clone());
        conn
    }

    /// An in-process connection. Requests sent through the returned handle are
    /// delivered unchanged to the returned receiver (no request-ID framing); the
    /// consumer is expected to answer each one on its oneshot.
    pub fn in_process(buffer: usize) -> (Self, mpsc::Receiver<ConnectionRequest>) {
        let (tx, rx) = mpsc::channel(buffer);
        (Self { tx }, rx)
    }

    /// Send a request and await the reply.
    ///
    /// Always resolves within roughly the connect timeout plus the request
    /// timeout (`CDKTR_DEFAULT_ZMQ_TIMEOUT_MS` each).
    pub async fn request(&self, msg: ZmqMessage) -> Result<ZmqMessage, GenericError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send((msg, reply_tx))
            .await
            .map_err(|_| GenericError::ZMQError("Connection actor has stopped".to_string()))?;
        reply_rx.await.map_err(|_| {
            GenericError::ZMQError("Connection actor reply channel closed".to_string())
        })?
    }
}

/// A connected DEALER: the send half, plus a channel fed by a task that owns
/// the recv half.
struct LiveDealer {
    send: DealerSendHalf,
    incoming: mpsc::Receiver<Result<ZmqMessage, GenericError>>,
    reader: JoinHandle<()>,
}
impl Drop for LiveDealer {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

async fn connect_dealer(uri: &str) -> Result<LiveDealer, GenericError> {
    // zeromq's connect() retries refused connections forever, so it must be
    // bounded or every caller hangs while the principal is down.
    let dealer = match timeout(get_default_zmq_timeout(), get_zmq_dealer(uri)).await {
        Ok(res) => res?,
        Err(_) => return Err(GenericError::ZMQTimeoutError),
    };
    let (send, mut recv) = dealer.split();
    let (in_tx, incoming) = mpsc::channel(256);
    let reader = tokio::spawn(async move {
        loop {
            let res = recv
                .recv()
                .await
                .map_err(|e| GenericError::ZMQError(e.to_string()));
            let failed = res.is_err();
            if in_tx.send(res).await.is_err() || failed {
                break;
            }
        }
    });
    Ok(LiveDealer {
        send,
        incoming,
        reader,
    })
}

fn fail_all(
    pending: &mut HashMap<u64, (oneshot::Sender<Result<ZmqMessage, GenericError>>, Instant)>,
    err: &GenericError,
) {
    for (_, (reply_tx, _)) in pending.drain() {
        let _ = reply_tx.send(Err(err.clone()));
    }
}

async fn connection_actor(uri: String, mut rx: mpsc::Receiver<ConnectionRequest>) {
    let request_timeout = get_default_zmq_timeout();
    let mut dealer: Option<LiveDealer> = None;
    let mut pending: HashMap<u64, (oneshot::Sender<Result<ZmqMessage, GenericError>>, Instant)> =
        HashMap::new();
    let mut next_id: u64 = 0;
    let mut last_reply: Option<Instant> = None;

    loop {
        // wake exactly when the oldest in-flight request is due to time out
        let next_deadline = pending.values().map(|(_, deadline)| *deadline).min();
        tokio::select! {
            req = rx.recv() => {
                let Some((msg, reply_tx)) = req else { break };
                if dealer.is_none() {
                    info!("(Re)connecting DEALER to {}", uri);
                    match connect_dealer(&uri).await {
                        Ok(d) => dealer = Some(d),
                        Err(e) => {
                            warn!("Failed to connect DEALER to {}: {}", uri, e);
                            // requests that queued up during the attempt share its
                            // outcome, rather than each waiting for its own
                            while let Ok((_, queued_tx)) = rx.try_recv() {
                                let _ = queued_tx.send(Err(e.clone()));
                            }
                            let _ = reply_tx.send(Err(e));
                            continue;
                        }
                    }
                }
                let id = next_id;
                next_id = next_id.wrapping_add(1);
                let mut framed = msg;
                framed.prepend(&ZmqMessage::from(id.to_be_bytes().to_vec()));
                let live = dealer.as_mut().expect("dealer connected above");
                let send_res = match timeout(request_timeout, live.send.send(framed)).await {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(e)) => Err(GenericError::ZMQError(e.to_string())),
                    Err(_) => Err(GenericError::ZMQTimeoutError),
                };
                match send_res {
                    Ok(()) => {
                        pending.insert(id, (reply_tx, Instant::now() + request_timeout));
                    }
                    Err(e) => {
                        warn!("DEALER send failed ({}) - resetting connection", e);
                        let _ = reply_tx.send(Err(e.clone()));
                        fail_all(&mut pending, &e);
                        dealer = None;
                    }
                }
            }
            incoming = async { dealer.as_mut().expect("guarded").incoming.recv().await }, if dealer.is_some() => {
                match incoming {
                    Some(Ok(mut reply)) => {
                        last_reply = Some(Instant::now());
                        if reply.len() < 2 {
                            warn!("Discarding reply without a request id frame");
                            continue;
                        }
                        let body = reply.split_off(1);
                        let id_frame = reply.get(0).expect("len checked");
                        let Ok(id_bytes) = <[u8; 8]>::try_from(id_frame.as_ref()) else {
                            warn!("Discarding reply with a malformed request id frame");
                            continue;
                        };
                        match pending.remove(&u64::from_be_bytes(id_bytes)) {
                            Some((reply_tx, _)) => { let _ = reply_tx.send(Ok(body)); }
                            None => debug!("Discarding late reply for a request that already timed out"),
                        }
                    }
                    Some(Err(e)) => {
                        warn!("DEALER recv failed ({}) - resetting connection", e);
                        fail_all(&mut pending, &e);
                        dealer = None;
                    }
                    None => {
                        let e = GenericError::ZMQError("DEALER reader stopped".to_string());
                        fail_all(&mut pending, &e);
                        dealer = None;
                    }
                }
            }
            _ = sleep_until(next_deadline.unwrap_or_else(Instant::now)), if next_deadline.is_some() => {
                let now = Instant::now();
                let expired: Vec<u64> = pending
                    .iter()
                    .filter(|(_, (_, deadline))| *deadline <= now)
                    .map(|(id, _)| *id)
                    .collect();
                // deadlines are all send time + request_timeout
                let oldest_sent = next_deadline.map(|d| d - request_timeout);
                for id in expired {
                    if let Some((reply_tx, _)) = pending.remove(&id) {
                        let _ = reply_tx.send(Err(GenericError::ZMQTimeoutError));
                    }
                }
                // Nothing at all received since the oldest request was sent: the
                // peer is probably gone. A dead socket isn't reported on recv,
                // and the first write to it can appear to succeed, so reconnect.
                if last_reply < oldest_sent {
                    warn!("No replies from {} - resetting connection", uri);
                    fail_all(&mut pending, &GenericError::ZMQTimeoutError);
                    dealer = None;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::sleep;
    use zeromq::{SocketRecv, SocketSend};

    async fn get_req_timeout(
        host: &str,
        port: usize,
        duration: Duration,
    ) -> Result<ReqSocket, GenericError> {
        let uri = get_server_tcp_uri(host, port);
        let res = tokio::spawn(timeout(duration, async move {
            get_zmq_req(&uri).await.unwrap()
        }))
        .await
        .expect("Encountered join error");
        match res {
            Ok(req) => Ok(req),
            Err(_e) => Err(GenericError::ZMQTimeoutError),
        }
    }

    async fn get_req(host: &str, port: usize) -> Result<ReqSocket, GenericError> {
        get_req_timeout(host, port, Duration::from_millis(500)).await
    }

    #[tokio::test]
    async fn test_get_req_ok() {
        let host = String::from("0.0.0.0");
        let port = 9999;
        let endpoint = get_server_tcp_uri(&host, port);
        let mut rep = get_zmq_rep(&endpoint).await.unwrap();
        tokio::spawn(async move {
            rep.recv().await.unwrap();
            rep.send("OK".into()).await.unwrap()
        });
        assert!(get_req(&host, port).await.is_ok());
    }

    #[tokio::test]
    async fn test_get_req_timeout() {
        let host = String::from("0.0.0.0");
        let port = 9998;
        assert!(get_req(&host, port).await.is_err());
    }

    #[tokio::test]
    async fn test_send_recv_with_timeout_good() {
        let host = String::from("0.0.0.0");
        let port = 9997;
        let endpoint = get_server_tcp_uri(&host, port);
        let mut rep = get_zmq_rep(&endpoint).await.unwrap();
        tokio::spawn(async move {
            rep.recv().await.unwrap();
            rep.send("OK".into()).await.unwrap()
        });
        assert!(
            send_recv_with_timeout(endpoint, ZmqMessage::from("hello"), Duration::from_secs(1))
                .await
                .is_ok()
        )
    }

    #[tokio::test]
    async fn test_send_recv_with_timeout_times_out() {
        let host = String::from("0.0.0.0");
        let port = 9996;
        let endpoint = get_server_tcp_uri(&host, port);
        let mut rep = get_zmq_rep(&endpoint).await.unwrap();
        tokio::spawn(async move {
            rep.recv().await.unwrap();
            sleep(Duration::from_millis(500)).await;
            rep.send("OK".into()).await.unwrap()
        });
        assert!(
            send_recv_with_timeout(
                endpoint,
                ZmqMessage::from("hello"),
                Duration::from_millis(1)
            )
            .await
            .is_err()
        )
    }

    #[test]
    fn test_get_agent_tcp_uri() {
        let host = "localhost";
        let port = 1234 as usize;
        assert_eq!(get_server_tcp_uri(host, port), "tcp://localhost:1234")
    }

    #[tokio::test]
    async fn test_push_with_timeout_good() {
        let host = String::from("0.0.0.0");
        let port = 9995;
        let endpoint = get_server_tcp_uri(&host, port);
        let mut pull = get_zmq_pull(&endpoint).await.unwrap();
        let mut push = get_zmq_push(&endpoint).await.unwrap();
        tokio::spawn(async move {
            let msg = pull.recv().await.unwrap();
            assert_eq!(String::try_from(msg).unwrap(), "OK")
        });
        assert!(
            push_with_timeout(&mut push, Duration::from_secs(1), "OK".into())
                .await
                .is_ok()
        )
    }

    #[tokio::test]
    async fn test_create_push_with_timeout_bad() {
        let host = String::from("0.0.0.0");
        let port = 10001;
        let endpoint = get_server_tcp_uri(&host, port);
        // push created before pull so won't connect properly to pull-bound port
        assert!(get_zmq_push(&endpoint).await.is_err())
    }

    /// With nothing listening, `request()` must fail rather than hang in
    /// zeromq's connect-forever loop.
    #[tokio::test]
    async fn test_principal_connection_errors_when_server_down() {
        // grab a free port, then release it so nothing is listening
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port() as usize;
        let conn = PrincipalConnection::new("127.0.0.1", port);
        let deadline = get_default_zmq_timeout() + Duration::from_secs(2);
        let res = timeout(deadline, conn.request(ZmqMessage::from("PING")))
            .await
            .expect("request() hung instead of returning an error");
        assert!(matches!(res, Err(GenericError::ZMQTimeoutError)));
    }

    /// Requests queued behind a failing connect share its outcome, so many
    /// callers don't wait one connect timeout after another.
    #[tokio::test]
    async fn test_queued_requests_fail_together_when_server_down() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port() as usize;
        let conn = PrincipalConnection::new("127.0.0.1", port);
        let mut set = tokio::task::JoinSet::new();
        for _ in 0..5 {
            let conn = conn.clone();
            set.spawn(async move { conn.request(ZmqMessage::from("PING")).await });
        }
        // well under the time five consecutive connect attempts would take
        let all = timeout(get_default_zmq_timeout() * 2, set.join_all())
            .await
            .expect("queued requests waited for separate connect attempts");
        assert!(all.iter().all(|r| r.is_err()));
    }

    #[test]
    fn test_format_zmq_msg() {
        assert_eq!(
            format_zmq_msg_str(vec!["abc1", "de1f"]),
            String::from_utf8(b"abc1\x01de1f".to_vec()).unwrap()
        )
    }
}
