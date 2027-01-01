use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use cdktr_core::{
    exceptions::GenericError,
    get_cdktr_setting,
    utils::get_default_zmq_timeout,
    zmq_helpers::{get_server_tcp_uri, get_zmq_push},
};
use log::{info, warn};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use zeromq::{PushSocket, SocketSend};

use crate::log_manager::model::LogMessage;

const RECONNECT_BACKOFF_MIN: Duration = Duration::from_millis(250);
const RECONNECT_BACKOFF_MAX: Duration = Duration::from_secs(5);

/// Ships log messages to the principal from one bounded buffer shared by every
/// task on an agent. Cheap to clone; the background task that owns the socket
/// stops when the last clone is dropped.
///
/// When the buffer is full:
/// - while connected, [`LogShipper::push`] waits for space, so a chatty task is
///   slowed down rather than losing output
/// - while disconnected, the oldest message is dropped, so an outage neither
///   stalls tasks nor grows memory
#[derive(Clone)]
pub struct LogShipper {
    shared: Arc<Shared>,
    _task: Arc<AbortOnDrop>,
}

struct AbortOnDrop(JoinHandle<()>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct Shared {
    buffer: Mutex<VecDeque<LogMessage>>,
    capacity: usize,
    connected: AtomicBool,
    /// messages dropped since the last successful reconnect
    dropped: AtomicU64,
    /// signalled when a message is added
    added: Notify,
    /// signalled when space is freed or the connection state changes
    changed: Notify,
}

impl Shared {
    fn buffer(&self) -> MutexGuard<'_, VecDeque<LogMessage>> {
        self.buffer.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set_connected(&self, connected: bool) {
        self.connected.store(connected, Ordering::SeqCst);
        self.changed.notify_waiters();
    }
}

impl LogShipper {
    /// Connect to the principal's log manager. Call once per agent process and
    /// share clones between publishers.
    pub async fn connect() -> Result<Self, GenericError> {
        let uri = get_server_tcp_uri(
            &get_cdktr_setting!(CDKTR_PRINCIPAL_HOST),
            get_cdktr_setting!(CDKTR_LOGS_LISTENING_PORT, usize),
        );
        let capacity = get_cdktr_setting!(CDKTR_AGENT_LOG_BUFFER_SIZE, usize);
        Self::connect_to(uri, capacity).await
    }

    async fn connect_to(uri: String, capacity: usize) -> Result<Self, GenericError> {
        let socket = get_zmq_push(&uri).await?;
        let shared = Arc::new(Shared {
            buffer: Mutex::new(VecDeque::new()),
            capacity: capacity.max(1),
            connected: AtomicBool::new(true),
            dropped: AtomicU64::new(0),
            added: Notify::new(),
            changed: Notify::new(),
        });
        let task = tokio::spawn(ship_loop(shared.clone(), uri, socket));
        Ok(Self {
            shared,
            _task: Arc::new(AbortOnDrop(task)),
        })
    }

    /// Queue a message for sending. See the type docs for what happens when
    /// the buffer is full.
    pub async fn push(&self, msg: LogMessage) {
        loop {
            // register interest before checking, so a wake-up can't be missed
            let changed = self.shared.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let mut buffer = self.shared.buffer();
                let full = buffer.len() >= self.shared.capacity;
                if full && !self.shared.connected.load(Ordering::SeqCst) {
                    buffer.pop_front();
                    if self.shared.dropped.fetch_add(1, Ordering::Relaxed) == 0 {
                        warn!(
                            "Log buffer full ({} messages) while disconnected from the principal - dropping the oldest",
                            self.shared.capacity
                        );
                    }
                }
                if buffer.len() < self.shared.capacity {
                    buffer.push_back(msg);
                    drop(buffer);
                    self.shared.added.notify_one();
                    return;
                }
            }
            changed.await;
        }
    }

    /// Wait for the buffer to empty, for at most `max_wait`. Returns whether it did.
    pub async fn flush(&self, max_wait: Duration) -> bool {
        timeout(max_wait, async {
            loop {
                let changed = self.shared.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if self.shared.buffer().is_empty() {
                    return;
                }
                changed.await;
            }
        })
        .await
        .is_ok()
    }
}

/// Sends buffered messages in order. A message stays at the front of the buffer
/// until it is sent: `push` only evicts from the front while disconnected, and
/// this loop never has a send in progress then.
async fn ship_loop(shared: Arc<Shared>, uri: String, mut socket: PushSocket) {
    loop {
        let next = shared.buffer().front().cloned();
        let Some(msg) = next else {
            shared.added.notified().await;
            continue;
        };
        let error = match timeout(get_default_zmq_timeout(), socket.send(msg.into())).await {
            Ok(Ok(())) => {
                shared.buffer().pop_front();
                shared.changed.notify_waiters();
                continue;
            }
            Ok(Err(e)) => e.to_string(),
            Err(_) => "timed out".to_string(),
        };
        warn!("Lost connection to the principal's log manager ({error}) - buffering logs");
        shared.set_connected(false);
        socket = reconnect(&uri).await;
        shared.set_connected(true);
        match shared.dropped.swap(0, Ordering::Relaxed) {
            0 => info!("Reconnected to the principal's log manager"),
            n => warn!("Reconnected to the principal's log manager - {n} log message(s) were lost"),
        }
    }
}

async fn reconnect(uri: &str) -> PushSocket {
    let mut backoff = RECONNECT_BACKOFF_MIN;
    loop {
        if let Ok(socket) = get_zmq_push(uri).await {
            return socket;
        }
        sleep(backoff).await;
        backoff = (backoff * 2).min(RECONNECT_BACKOFF_MAX);
    }
}

pub struct TaskLogger<'a, 'b> {
    task_name: &'a str,
    task_instance_id: &'a str,
    publisher: &'b LogsPublisher,
}

impl<'a, 'b> TaskLogger<'a, 'b> {
    pub async fn info(&self, msg: &str) {
        self.publisher
            .pub_msg("INFO", self.task_name, self.task_instance_id, msg)
            .await
    }

    pub async fn warn(&self, msg: &str) {
        self.publisher
            .pub_msg("WARNING", self.task_name, self.task_instance_id, msg)
            .await
    }

    pub async fn error(&self, msg: &str) {
        self.publisher
            .pub_msg("ERROR", self.task_name, self.task_instance_id, msg)
            .await
    }
}

/// Publishes the logs of one workflow instance through the agent's [`LogShipper`].
pub struct LogsPublisher {
    workflow_id: String,
    workflow_name: String,
    workflow_instance_id: String,
    shipper: LogShipper,
}

impl LogsPublisher {
    pub fn new(
        workflow_id: String,
        workflow_name: String,
        workflow_instance_id: String,
        shipper: LogShipper,
    ) -> Self {
        LogsPublisher {
            workflow_id,
            workflow_name,
            workflow_instance_id,
            shipper,
        }
    }

    pub fn get_task_logger<'a, 'b>(
        &'b self,
        task_name: &'a str,
        task_instance_id: &'a str,
    ) -> TaskLogger<'a, 'b> {
        TaskLogger {
            publisher: self,
            task_name,
            task_instance_id,
        }
    }

    /// Queue a log message for the principal
    pub async fn pub_msg(&self, level: &str, task_name: &str, task_instance_id: &str, msg: &str) {
        let timestamp_ms = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .expect("Failed to get system time")
            .as_millis() as u64;
        self.shipper
            .push(LogMessage::new(
                self.workflow_id.clone(),
                self.workflow_name.clone(),
                self.workflow_instance_id.clone(),
                task_name.to_string(),
                task_instance_id.to_string(),
                timestamp_ms,
                level.to_string(),
                msg.to_string(),
            ))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cdktr_core::zmq_helpers::get_zmq_pull;
    use zeromq::{PullSocket, SocketRecv};

    fn free_uri() -> String {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        format!("tcp://127.0.0.1:{port}")
    }

    fn msg(payload: usize) -> LogMessage {
        let s = "x".to_string();
        LogMessage::new(
            s.clone(),
            s.clone(),
            s.clone(),
            s.clone(),
            s.clone(),
            0,
            s,
            payload.to_string(),
        )
    }

    async fn recv(pull: &mut PullSocket) -> usize {
        let m = timeout(Duration::from_secs(10), pull.recv())
            .await
            .expect("no log received")
            .unwrap();
        LogMessage::try_from(m).unwrap().payload.parse().unwrap()
    }

    /// While connected nothing is lost, even when far more is pushed than fits.
    #[tokio::test]
    async fn test_connected_shipper_delivers_everything_in_order() {
        let uri = free_uri();
        let mut pull = get_zmq_pull(&uri).await.unwrap();
        let shipper = LogShipper::connect_to(uri, 4).await.unwrap();
        let pusher = shipper.clone();
        tokio::spawn(async move {
            for i in 0..500 {
                pusher.push(msg(i)).await;
            }
        });
        for i in 0..500 {
            assert_eq!(recv(&mut pull).await, i);
        }
        assert!(shipper.flush(Duration::from_secs(1)).await);
    }

    /// During an outage pushes return at once and the buffer stays bounded,
    /// keeping the newest messages; they are sent once the principal is back.
    #[tokio::test]
    async fn test_outage_is_bounded_and_recovers() {
        let uri = free_uri();
        let mut pull = get_zmq_pull(&uri).await.unwrap();
        let shipper = LogShipper::connect_to(uri.clone(), 10).await.unwrap();
        shipper.push(msg(0)).await;
        assert_eq!(recv(&mut pull).await, 0);

        drop(pull);
        // writes to a closed peer may appear to succeed at first
        timeout(Duration::from_secs(10), async {
            while shipper.shared.connected.load(Ordering::SeqCst) {
                shipper.push(msg(1)).await;
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("disconnect was not noticed");

        timeout(Duration::from_secs(1), async {
            for i in 1000..1100 {
                shipper.push(msg(i)).await;
            }
        })
        .await
        .expect("push blocked during an outage");
        assert_eq!(shipper.shared.buffer().len(), 10);
        assert!(!shipper.flush(Duration::from_millis(50)).await);

        let mut pull = get_zmq_pull(&uri).await.unwrap();
        for i in 1090..1100 {
            assert_eq!(recv(&mut pull).await, i);
        }
    }
}
