use std::time::{Duration, SystemTime};

use cdktr_core::exceptions::GenericError;
use cdktr_db::DBClient;
use duckdb::{Connection, ToSql, params_from_iter};
use log::{debug, warn};

use crate::log_manager::model::LogMessage;

/// Read logs in `[start, end)`, optionally filtered by workflow / instance.
/// Runs on the blocking pool with its own DB connection.
pub async fn read_logs(
    db_client: DBClient,
    start_timestamp_ms: Option<u64>,
    end_timestamp_ms: Option<u64>,
    workflow_id: Option<String>,
    workflow_instance_id: Option<String>,
) -> Result<Vec<LogMessage>, GenericError> {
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
    db_client
        .query_blocking(move |cnxn| {
            read_logs_on(
                cnxn,
                start_timestamp_ms,
                end_timestamp_ms,
                workflow_id,
                workflow_instance_id,
            )
        })
        .await
}

fn read_logs_on(
    cnxn: &Connection,
    start_timestamp_ms: u64,
    end_timestamp_ms: u64,
    workflow_id: Option<String>,
    workflow_instance_id: Option<String>,
) -> Result<Vec<LogMessage>, GenericError> {
    let mut stmt_str =
        "SELECT * FROM logstore WHERE timestamp_ms >= ? AND timestamp_ms < ? ".to_string();
    let mut params: Vec<Box<dyn ToSql>> =
        vec![Box::new(start_timestamp_ms), Box::new(end_timestamp_ms)];
    if let Some(wf_id) = workflow_id {
        stmt_str.push_str("AND workflow_id = ? ");
        params.push(Box::new(wf_id));
    };
    if let Some(wf_ins_id) = workflow_instance_id {
        stmt_str.push_str("AND workflow_instance_id = ? ");
        params.push(Box::new(wf_ins_id));
    };
    debug!("stmt_str: {}", &stmt_str);
    let mut stmt = cnxn
        .prepare(&stmt_str)
        .map_err(|e| GenericError::DBError(e.to_string()))?;
    let rows = stmt
        .query_map(params_from_iter(params.iter()), |row| {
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
        })
        .map_err(|e| GenericError::DBError(e.to_string()))?;
    let mut msgs = Vec::new();
    for res in rows {
        match res {
            Ok(msg) => msgs.push(msg),
            Err(e) => {
                warn!("Failed to read msg {:?}", e)
            }
        }
    }
    Ok(msgs)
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
        let messages = read_logs(
            db_client,
            Some(0),
            Some(3000000000),
            Some("test_workflow_id".to_string()),
            Some("test_workflow_instance_id".to_string()),
        )
        .await
        .expect("Failed to read logs");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0], msg1);
        assert_eq!(messages[1], msg2);
    }
}
