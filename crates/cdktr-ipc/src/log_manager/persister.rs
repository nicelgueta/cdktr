use std::time::Duration;

use crate::log_manager::model::LogMessage;
use cdktr_db::DBClient;
use log::{debug, warn};
use tokio::sync::mpsc;
use tokio::time::{MissedTickBehavior, interval};

// how long a log message waits at most before being written to the database
static CACHE_PERSISTENCE_INTERVAL_MS: u64 = 1_000;

/// Limits on the persister's in-memory buffer
struct BufferLimits {
    /// write as soon as this many messages are waiting
    flush_at: usize,
    /// when writes keep failing, drop the oldest messages beyond this many
    max: usize,
}
const BUFFER_LIMITS: BufferLimits = BufferLimits {
    flush_at: 1_000,
    max: 100_000,
};

/// Capacity of the channel from the log manager to the persister. When full,
/// the log manager waits rather than dropping log lines.
pub const PERSIST_CHANNEL_CAPACITY: usize = 10_000;

/// Buffer log messages received from the log manager and write them to the
/// database every `CACHE_PERSISTENCE_INTERVAL_MS`, or sooner if many are waiting.
/// A batch that fails to write is kept, in order, ahead of newer messages for
/// the next attempt; if writes keep failing the oldest messages are eventually
/// dropped. Flushes what it has when the channel closes.
pub async fn start_persistence_loop(db_client: DBClient, mut logs_rx: mpsc::Receiver<LogMessage>) {
    persistence_loop(
        db_client,
        &mut logs_rx,
        Duration::from_millis(CACHE_PERSISTENCE_INTERVAL_MS),
        BUFFER_LIMITS,
    )
    .await
}

async fn persistence_loop(
    db_client: DBClient,
    logs_rx: &mut mpsc::Receiver<LogMessage>,
    flush_every: Duration,
    limits: BufferLimits,
) {
    let mut buffer: Vec<LogMessage> = Vec::new();
    let mut ticker = interval(flush_every);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    ticker.tick().await; // first tick is immediate
    // after a failed write, wait for the next tick instead of retrying on every message
    let mut last_write_ok = true;
    loop {
        tokio::select! {
            // take everything that is waiting, so that batches grow under load
            received = logs_rx.recv_many(&mut buffer, PERSIST_CHANNEL_CAPACITY) => match received {
                1.. => {
                    if last_write_ok && buffer.len() >= limits.flush_at {
                        last_write_ok = flush(&db_client, &mut buffer).await;
                    }
                    if buffer.len() > limits.max {
                        // drop some extra so this doesn't happen on every message
                        let n = buffer.len() - limits.max + limits.max / 10;
                        buffer.drain(..n);
                        warn!("Log database writes keep failing - dropped the {n} oldest log messages");
                    }
                }
                0 => {
                    flush(&db_client, &mut buffer).await;
                    break;
                }
            },
            _ = ticker.tick() => last_write_ok = flush(&db_client, &mut buffer).await,
        }
    }
}

/// Returns false if the write failed, in which case the messages stay in `buffer`.
async fn flush(db_client: &DBClient, buffer: &mut Vec<LogMessage>) -> bool {
    if buffer.is_empty() {
        return true;
    }
    let batch = std::mem::take(buffer);
    if let Err(failed_batch) = persist_cache(db_client, batch).await {
        warn!("Failed to persist logs to db - will retry on next interval");
        // keep the failed batch first so ordering is preserved
        *buffer = failed_batch;
        return false;
    }
    true
}

pub async fn persist_cache(
    db_client: &DBClient,
    logs_to_persist: Vec<LogMessage>,
) -> Result<(), Vec<LogMessage>> {
    debug!("Saving {} logs to db", logs_to_persist.len());
    db_client.batch_load("logstore", logs_to_persist).await
}

#[cfg(test)]
mod tests {

    use super::*;
    use cdktr_db::DBClient;

    fn msg(payload: &str, ts: u64) -> LogMessage {
        LogMessage::new(
            "wf".to_string(),
            "wf_name".to_string(),
            "wf_ins".to_string(),
            "task".to_string(),
            "task_ins".to_string(),
            ts,
            "INFO".to_string(),
            payload.to_string(),
        )
    }

    /// Everything received is written, at the latest when the channel closes.
    #[tokio::test]
    async fn test_persistence_loop_flushes() {
        let db_client = DBClient::new(None).unwrap();
        let (tx, mut rx) = mpsc::channel(16);
        for i in 0..5 {
            tx.send(msg(&format!("m{i}"), i)).await.unwrap();
        }
        drop(tx);
        persistence_loop(
            db_client.clone(),
            &mut rx,
            Duration::from_secs(3600),
            BUFFER_LIMITS,
        )
        .await;
        let n: i64 = db_client
            .lock_inner_client()
            .await
            .query_row("SELECT count(*) FROM logstore", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 5);
    }

    async fn stored(db_client: &DBClient) -> Vec<String> {
        let cnxn = db_client.lock_inner_client().await;
        let mut stmt = cnxn
            .prepare("SELECT payload FROM logstore ORDER BY rowid")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    /// A large burst is written without waiting for the interval.
    #[tokio::test]
    async fn test_persistence_loop_flushes_by_size() {
        let db_client = DBClient::new(None).unwrap();
        let (tx, mut rx) = mpsc::channel(16);
        let db = db_client.clone();
        tokio::spawn(async move {
            let limits = BufferLimits {
                flush_at: 3,
                max: 100,
            };
            persistence_loop(db, &mut rx, Duration::from_secs(3600), limits).await
        });
        for i in 0..3 {
            tx.send(msg(&format!("m{i}"), i)).await.unwrap();
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            while stored(&db_client).await.len() < 3 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("burst was not flushed");
    }

    /// While writes fail the buffer is capped, and the newest messages are
    /// written in order once the database recovers.
    #[tokio::test]
    async fn test_persistence_loop_is_bounded_while_writes_fail() {
        let db_client = DBClient::new(None).unwrap();
        let rename = async |from: &str, to: &str| {
            db_client
                .lock_inner_client()
                .await
                .execute_batch(&format!("ALTER TABLE {from} RENAME TO {to}"))
                .unwrap()
        };
        rename("logstore", "gone").await;
        let (tx, mut rx) = mpsc::channel(1);
        let db = db_client.clone();
        let handle = tokio::spawn(async move {
            let limits = BufferLimits {
                flush_at: 5,
                max: 20,
            };
            persistence_loop(db, &mut rx, Duration::from_secs(3600), limits).await
        });
        for i in 0..50 {
            tx.send(msg(&format!("m{i}"), i)).await.unwrap();
        }
        rename("gone", "logstore").await;
        drop(tx);
        handle.await.unwrap();
        let rows = stored(&db_client).await;
        assert!(rows.len() <= 20, "kept {} messages", rows.len());
        let expected: Vec<String> = (50 - rows.len()..50).map(|i| format!("m{i}")).collect();
        assert_eq!(rows, expected);
    }

    #[tokio::test]
    async fn test_persist_cache() {
        let db_client = DBClient::new(None).unwrap();
        let mut q = cdktr_core::utils::data_structures::AsyncQueue::new();

        let msg1 = LogMessage::new(
            "test_workflow_id".to_string(),
            "test_workflow_name".to_string(),
            "test_workflow_instance_id".to_string(),
            "test_task_name".to_string(),
            "test_task_instance_id".to_string(),
            1234567890 as u64,
            "INFO".to_string(),
            "a log message!".to_string(),
        );
        let msg2 = LogMessage::new(
            "test_workflow_id".to_string(),
            "test_workflow_name".to_string(),
            "test_workflow_instance_id".to_string(),
            "test_task_name".to_string(),
            "test_task_instance_id".to_string(),
            234567890 as u64,
            "INFO".to_string(),
            "a second log message!".to_string(),
        );
        q.put(msg1).await;
        q.put(msg2).await;

        persist_cache(&db_client, q.dump().await)
            .await
            .expect("Failed to persist the cached log messages");
        let locked_client = (&db_client).lock_inner_client().await;
        let mut stmt = locked_client.prepare("SELECT * FROM logstore").unwrap();
        let message_iter = stmt
            .query_map([], |row| {
                Ok(LogMessage {
                    workflow_id: row.get(0).unwrap(),
                    workflow_name: row.get(1).unwrap(),
                    workflow_instance_id: row.get(2).unwrap(),
                    task_name: row.get(3).unwrap(),
                    task_instance_id: row.get(4).unwrap(),
                    timestamp_ms: row.get(5).unwrap(),
                    level: row.get(6).unwrap(),
                    payload: row.get(7).unwrap(),
                })
            })
            .unwrap();
        for (i, msg) in message_iter.enumerate() {
            assert!(msg.is_ok());
            assert!(i < 2)
        }
        drop(locked_client);
    }
}
