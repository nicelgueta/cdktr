use std::time::{Duration, SystemTime};

use cdktr_core::exceptions::GenericError;
use cdktr_db::DBClient;
use duckdb::{Connection, ToSql, params_from_iter};
use log::{debug, warn};

use crate::log_manager::model::LogMessage;

/// Position in a paged log query. Rows are read in insertion order, so the
/// rowid of the last row read is enough to resume. The time range is carried
/// along so that defaults derived from "now" don't shift between pages.
/// Clients treat the string form as opaque.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LogCursor {
    after_rowid: i64,
    start_ms: u64,
    end_ms: u64,
}
impl std::fmt::Display for LogCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}:{}", self.after_rowid, self.start_ms, self.end_ms)
    }
}
impl std::str::FromStr for LogCursor {
    type Err = GenericError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let invalid = || GenericError::ParseError("Invalid log query cursor".to_string());
        let parts: Vec<&str> = s.split(':').collect();
        let [rowid, start, end] = parts[..] else {
            return Err(invalid());
        };
        Ok(Self {
            after_rowid: rowid.parse().map_err(|_| invalid())?,
            start_ms: start.parse().map_err(|_| invalid())?,
            end_ms: end.parse().map_err(|_| invalid())?,
        })
    }
}

/// Read logs in `[start, end)`, optionally filtered by workflow / instance.
/// Runs on the blocking pool with its own DB connection.
///
/// Returns at most `limit` rows, plus a cursor for the next page if there may
/// be more. When resuming from a cursor its time range replaces start and end.
pub async fn read_logs(
    db_client: DBClient,
    start_timestamp_ms: Option<u64>,
    end_timestamp_ms: Option<u64>,
    workflow_id: Option<String>,
    workflow_instance_id: Option<String>,
    limit: usize,
    cursor: Option<LogCursor>,
) -> Result<(Vec<LogMessage>, Option<LogCursor>), GenericError> {
    let end_timestamp_ms = if let Some(ts) = end_timestamp_ms {
        ts
    } else {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    };
    let start_timestamp_ms = if let Some(ts) = start_timestamp_ms {
        ts
    } else {
        // default to previous 24 hours of end time
        end_timestamp_ms.saturating_sub(Duration::from_secs(86400).as_millis() as u64)
    };
    let from = cursor.unwrap_or(LogCursor {
        after_rowid: -1, // rowids start at 0
        start_ms: start_timestamp_ms,
        end_ms: end_timestamp_ms,
    });
    db_client
        .query_blocking(move |cnxn| {
            read_logs_on(cnxn, from, workflow_id, workflow_instance_id, limit)
        })
        .await
}

fn read_logs_on(
    cnxn: &Connection,
    from: LogCursor,
    workflow_id: Option<String>,
    workflow_instance_id: Option<String>,
    limit: usize,
) -> Result<(Vec<LogMessage>, Option<LogCursor>), GenericError> {
    let mut stmt_str =
        "SELECT *, rowid FROM logstore WHERE rowid > ? AND timestamp_ms >= ? AND timestamp_ms < ? "
            .to_string();
    let mut params: Vec<Box<dyn ToSql>> = vec![
        Box::new(from.after_rowid),
        Box::new(from.start_ms),
        Box::new(from.end_ms),
    ];
    if let Some(wf_id) = workflow_id {
        stmt_str.push_str("AND workflow_id = ? ");
        params.push(Box::new(wf_id));
    };
    if let Some(wf_ins_id) = workflow_instance_id {
        stmt_str.push_str("AND workflow_instance_id = ? ");
        params.push(Box::new(wf_ins_id));
    };
    stmt_str.push_str(&format!("ORDER BY rowid LIMIT {limit}"));
    debug!("stmt_str: {}", &stmt_str);
    let mut stmt = cnxn
        .prepare(&stmt_str)
        .map_err(|e| GenericError::DBError(e.to_string()))?;
    let rows = stmt
        .query_map(params_from_iter(params.iter()), |row| {
            let msg = || -> duckdb::Result<LogMessage> {
                Ok(LogMessage {
                    workflow_id: row.get(0)?,
                    workflow_name: row.get(1)?,
                    workflow_instance_id: row.get(2)?,
                    task_name: row.get(3)?,
                    task_instance_id: row.get(4)?,
                    timestamp_ms: row.get(5)?,
                    level: row.get(6)?,
                    payload: row.get(7)?,
                })
            };
            Ok((row.get::<_, i64>(8)?, msg()))
        })
        .map_err(|e| GenericError::DBError(e.to_string()))?;
    let mut msgs = Vec::new();
    let mut rows_read = 0;
    let mut last_rowid = from.after_rowid;
    for res in rows {
        let (rowid, msg) = res.map_err(|e| GenericError::DBError(e.to_string()))?;
        rows_read += 1;
        last_rowid = rowid;
        match msg {
            Ok(msg) => msgs.push(msg),
            Err(e) => {
                warn!("Failed to read msg {:?}", e)
            }
        }
    }
    // a full page may have more after it
    let next = (rows_read == limit).then_some(LogCursor {
        after_rowid: last_rowid,
        ..from
    });
    Ok((msgs, next))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_read_logs() {
        let db_client = DBClient::new(None).unwrap();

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
        {
            let locked_client = db_client.lock_inner_client().await;
            locked_client
                .execute(
                    "INSERT INTO logstore (workflow_id, workflow_name, workflow_instance_id, task_name, task_instance_id, timestamp_ms, level, payload) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    [
                        &msg1.workflow_id,
                        &msg1.workflow_name,
                        &msg1.workflow_instance_id,
                        &msg1.task_name,
                        &msg1.task_instance_id,
                        &msg1.timestamp_ms.to_string(),
                        &msg1.level,
                        &msg1.payload,
                    ],
                )
                .unwrap();
            locked_client
                .execute(
                    "INSERT INTO logstore (workflow_id, workflow_name, workflow_instance_id, task_name, task_instance_id, timestamp_ms, level, payload) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    [
                        &msg2.workflow_id,
                        &msg2.workflow_name,
                        &msg2.workflow_instance_id,
                        &msg2.task_name,
                        &msg2.task_instance_id,
                        &msg2.timestamp_ms.to_string(),
                        &msg2.level,
                        &msg2.payload,
                    ],
                )
                .unwrap();
        }
        let (messages, next) = read_logs(
            db_client,
            Some(0),
            Some(3000000000),
            Some("test_workflow_id".to_string()),
            Some("test_workflow_instance_id".to_string()),
            10,
            None,
        )
        .await
        .expect("Failed to read logs");
        assert!(next.is_none());
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0], msg1);
        assert_eq!(messages[1], msg2);
    }

    /// Paging visits every row once, in order, even when timestamps are equal,
    /// and keeps the first page's time range.
    #[tokio::test]
    async fn test_paging_covers_every_row_once() {
        let db_client = DBClient::new(None).unwrap();
        let rows: Vec<LogMessage> = (0..25)
            .map(|i| {
                let s = || "x".to_string();
                LogMessage::new(s(), s(), s(), s(), s(), 100, s(), i.to_string())
            })
            .collect();
        db_client.batch_load("logstore", rows).await.unwrap();

        let mut seen = Vec::new();
        let mut cursor: Option<LogCursor> = None;
        let mut pages = 0;
        loop {
            // only the first request carries the range
            let (start, end) = match cursor {
                None => (Some(0), Some(1000)),
                Some(_) => (None, None),
            };
            let (msgs, next) = read_logs(db_client.clone(), start, end, None, None, 10, cursor)
                .await
                .unwrap();
            assert!(msgs.len() <= 10);
            seen.extend(msgs.into_iter().map(|m| m.payload.parse::<i32>().unwrap()));
            pages += 1;
            match next {
                // the cursor survives being sent to the client and back
                Some(c) => cursor = Some(c.to_string().parse().unwrap()),
                None => break,
            }
        }
        assert_eq!(seen, (0..25).collect::<Vec<_>>());
        assert_eq!(pages, 3);
        assert!("nonsense".parse::<LogCursor>().is_err());
    }
}
