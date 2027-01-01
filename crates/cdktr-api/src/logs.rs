use cdktr_core::{exceptions::GenericError, zmq_helpers::PrincipalConnection};

use crate::{
    PrincipalAPI,
    models::{ClientResponseMessage, LogPage, LogPageRequest},
};

/// Rows requested per page
const PAGE_SIZE: usize = 5_000;

/// What to read with [`query_logs_paged`]
#[derive(Debug, Clone, Default)]
pub struct LogQuery {
    pub start_timestamp_ms: Option<u64>,
    pub end_timestamp_ms: Option<u64>,
    pub workflow_id: Option<String>,
    pub workflow_instance_id: Option<String>,
    pub verbose: bool,
    /// Stop after this many rows, counted from the start of the range
    pub limit: Option<usize>,
}

/// Read stored logs page by page, passing each page to `on_page` as it arrives.
/// Returns true if it stopped at `query.limit` and there may be more rows.
pub async fn query_logs_paged(
    connection: &PrincipalConnection,
    query: LogQuery,
    mut on_page: impl FnMut(Vec<String>),
) -> Result<bool, GenericError> {
    let mut remaining = query.limit.unwrap_or(usize::MAX);
    let mut cursor = None;
    while remaining > 0 {
        let limit = remaining.min(PAGE_SIZE);
        let msg = PrincipalAPI::QueryLogs(
            query.end_timestamp_ms,
            query.start_timestamp_ms,
            query.workflow_id.clone(),
            query.workflow_instance_id.clone(),
            query.verbose,
            Some(LogPageRequest { limit, cursor }),
        )
        .into();
        let payload = match ClientResponseMessage::from(connection.request(msg).await?) {
            ClientResponseMessage::SuccessWithPayload(payload) => payload,
            other => return Err(GenericError::RuntimeError(other.to_string())),
        };
        let page: LogPage = serde_json::from_str(&payload)
            .map_err(|e| GenericError::ParseError(format!("Failed to parse log data: {e}")))?;
        remaining = remaining.saturating_sub(page.logs.len());
        cursor = page.next_cursor;
        on_page(page.logs);
        if cursor.is_none() {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake principal holding `total` rows that returns at most 3 per page.
    fn fake_principal(total: usize) -> PrincipalConnection {
        let (conn, mut rx) = PrincipalConnection::in_process(8);
        tokio::spawn(async move {
            while let Some((msg, reply)) = rx.recv().await {
                let Ok(PrincipalAPI::QueryLogs(_, _, _, _, _, Some(page))) =
                    PrincipalAPI::try_from(msg)
                else {
                    panic!("expected a paged log query")
                };
                let from: usize = page.cursor.map_or(0, |c| c.parse().unwrap());
                let to = (from + page.limit.min(3)).min(total);
                let resp = LogPage {
                    logs: (from..to).map(|i| i.to_string()).collect(),
                    next_cursor: (to < total).then(|| to.to_string()),
                };
                let payload = serde_json::to_string(&resp).unwrap();
                let _ = reply.send(Ok(ClientResponseMessage::SuccessWithPayload(payload).into()));
            }
        });
        conn
    }

    async fn read(total: usize, limit: Option<usize>) -> (Vec<String>, bool) {
        let mut rows = Vec::new();
        let query = LogQuery {
            limit,
            ..Default::default()
        };
        let more = query_logs_paged(&fake_principal(total), query, |p| rows.extend(p))
            .await
            .unwrap();
        (rows, more)
    }

    #[tokio::test]
    async fn test_reads_all_pages_or_up_to_the_limit() {
        let all: Vec<String> = (0..10).map(|i| i.to_string()).collect();
        assert_eq!(read(10, None).await, (all.clone(), false));
        assert_eq!(read(10, Some(4)).await, (all[..4].to_vec(), true));
        assert_eq!(read(10, Some(50)).await, (all, false));
        assert_eq!(read(0, None).await, (vec![], false));
    }
}
