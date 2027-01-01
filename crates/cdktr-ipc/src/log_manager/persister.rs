use std::time::Duration;

use crate::log_manager::model::LogMessage;
use cdktr_db::DBClient;
use log::{info, warn};
use tokio::sync::mpsc;
use tokio::time::{MissedTickBehavior, interval};

// write logs to the database every 30 seconds
static CACHE_PERSISTENCE_INTERVAL_MS: u64 = 30_000;

/// Capacity of the channel from the log manager to the persister. When full,
/// the log manager waits rather than dropping log lines.
pub const PERSIST_CHANNEL_CAPACITY: usize = 10_000;

/// Buffer log messages received from the log manager and write them to the
/// database every `CACHE_PERSISTENCE_INTERVAL_MS`. A batch that fails to write
/// is kept, in order, ahead of newer messages for the next attempt. Flushes
/// what it has when the channel closes.
pub async fn start_persistence_loop(db_client: DBClient, mut logs_rx: mpsc::Receiver<LogMessage>) {
    persistence_loop(
        db_client,
        &mut logs_rx,
        Duration::from_millis(CACHE_PERSISTENCE_INTERVAL_MS),
    )
    .await
}

async fn persistence_loop(
    db_client: DBClient,
    logs_rx: &mut mpsc::Receiver<LogMessage>,
    flush_every: Duration,
) {
    let mut buffer: Vec<LogMessage> = Vec::new();
    let mut ticker = interval(flush_every);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    ticker.tick().await; // first tick is immediate
    loop {
        tokio::select! {
            msg = logs_rx.recv() => match msg {
                Some(msg) => buffer.push(msg),
                None => {
                    flush(&db_client, &mut buffer).await;
                    break;
                }
            },
            _ = ticker.tick() => flush(&db_client, &mut buffer).await,
        }
    }
}

async fn flush(db_client: &DBClient, buffer: &mut Vec<LogMessage>) {
    if buffer.is_empty() {
        return;
    }
    let batch = std::mem::take(buffer);
    if let Err(failed_batch) = persist_cache(db_client, batch).await {
        warn!("Failed to persist logs to db - will retry on next interval");
        // keep the failed batch first so ordering is preserved
        *buffer = failed_batch;
    }
}

pub async fn persist_cache(
    db_client: &DBClient,
    logs_to_persist: Vec<LogMessage>,
) -> Result<(), Vec<LogMessage>> {
    info!("Saving {} logs to db", logs_to_persist.len());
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
        persistence_loop(db_client.clone(), &mut rx, Duration::from_secs(3600)).await;
        let n: i64 = db_client
            .lock_inner_client()
            .await
            .query_row("SELECT count(*) FROM logstore", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 5);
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
