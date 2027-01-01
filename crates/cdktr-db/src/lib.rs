use cdktr_core::exceptions::GenericError;
use duckdb::{Connection, Params, arrow};
use log::warn;
use std::sync::Arc;
use tokio::sync::{Mutex, MutexGuard};

mod ddl;

pub trait DBRecordBatch<T> {
    fn from_record_batch(batch: arrow::array::RecordBatch) -> Result<Vec<T>, GenericError>;
    fn to_record_batch(&self) -> Result<arrow::array::RecordBatch, GenericError>;
}

/// Proc macro to conveniently provide the implementation for converting
/// a given struct to a record batch for easy loading into the database
#[macro_export]
macro_rules! impl_dbrecordbatch {
    (
        $struct:ident, $vec:ty, {
            $($field:ident => $arrow_ty:ident),* $(,)?
        }
    ) => {
        macro_rules! builder_path {
            (UInt64) => { ::duckdb::arrow::array::UInt64Builder };
            (Utf8) => { ::duckdb::arrow::array::StringBuilder };
            // add more types
        }

        macro_rules! array_builder {
            (UInt64) => { ::duckdb::arrow::array::UInt64Array };
            (Utf8) => { ::duckdb::arrow::array::StringArray };
            // add more types
        }
        impl ::cdktr_db::DBRecordBatch<$struct> for $vec {
            fn from_record_batch(batch: ::duckdb::arrow::array::RecordBatch) -> Result<$vec, ::cdktr_core::exceptions::GenericError> {
                $(
                    let $field = batch
                        .column(batch.schema().index_of(stringify!($field)).unwrap())
                        .as_any()
                        .downcast_ref::<array_builder!($arrow_ty)>()
                        .unwrap();
                )*

                Ok((0..batch.num_rows())
                    .map(|i| $struct {
                        $(
                            $field: $field.value(i).into(),
                        )*
                    })
                    .collect())
            }

            fn to_record_batch(&self) -> Result<::duckdb::arrow::array::RecordBatch, ::cdktr_core::exceptions::GenericError> {
                let schema = ::std::sync::Arc::new(::duckdb::arrow::datatypes::Schema::new(vec![
                    $(::duckdb::arrow::datatypes::Field::new(stringify!($field), ::duckdb::arrow::datatypes::DataType::$arrow_ty, false)),*
                ]));

                $(
                    let mut $field = <builder_path!($arrow_ty)>::new();
                )*

                for item in self {
                    $(
                        $field.append_value(item.$field.clone());
                    )*
                }

                let arrays = vec![
                    $(::std::sync::Arc::new($field.finish()) as _),*
                ];

                Ok(::duckdb::arrow::array::RecordBatch::try_new(schema, arrays).map_err(|e| {
                    ::cdktr_core::exceptions::GenericError::DBError(format!(
                        "Failed to create arrow record batch for db insertion. Orig error: {}",
                        e
                    ))
                })?)
            }
        }
    };
}

/// Append a batch of records to `table_name` on the given connection.
/// Returns the input batch as the Err variant so the caller can retry it.
pub fn append_batch<T, V: DBRecordBatch<T>>(
    cnxn: &Connection,
    table_name: &str,
    batch: V,
) -> Result<(), V> {
    let mut app = match cnxn.appender(table_name) {
        Ok(app) => app,
        Err(e) => {
            warn!("Unable to create appender for table {table_name}: {e}");
            return Err(batch);
        }
    };
    let rb = match batch.to_record_batch() {
        Ok(bt) => bt,
        Err(e) => {
            warn!(
                "Could not create record batch from records - aborting insert. Orig error: {}",
                e.to_string()
            );
            return Err(batch);
        }
    };
    if let Err(e) = app.append_record_batch(rb).and_then(|_| app.flush()) {
        warn!(
            "Failed to insert record batch into database. Orig error: {}",
            e.to_string()
        );
        return Err(batch);
    }
    Ok(())
}

/// Thread-safe db client shared across a cdktr principal application instance.
///
/// Holds one primary connection behind an async mutex, plus a template
/// connection used to open further connections to the same database (DuckDB
/// allows many connections within one process). Long-running reads should use
/// [`DBClient::query_blocking`], which runs on the blocking thread pool with its
/// own connection and so never holds up async tasks or other DB users.
#[derive(Clone)]
pub struct DBClient {
    cnxn: Arc<Mutex<Connection>>,
    template: Arc<std::sync::Mutex<Connection>>,
}

impl DBClient {
    pub fn new(app_db_path: Option<&str>) -> Result<Self, GenericError> {
        let inner_cnxn = if let Some(path) = app_db_path {
            Connection::open(path).expect(&format!(
                "No connectable database can be found at: {}",
                path
            ))
        } else {
            Connection::open_in_memory().expect("Failed to open in-memory duckdb connection")
        };
        // idempotently run any new ddl
        gen_ddl(&inner_cnxn)?;
        let template = inner_cnxn
            .try_clone()
            .map_err(|e| GenericError::DBError(e.to_string()))?;
        Ok(Self {
            cnxn: Arc::new(Mutex::new(inner_cnxn)),
            template: Arc::new(std::sync::Mutex::new(template)),
        })
    }

    /// Open a new connection to the same database.
    pub fn new_connection(&self) -> Result<Connection, GenericError> {
        self.template
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .try_clone()
            .map_err(|e| GenericError::DBError(e.to_string()))
    }

    /// Run `f` against a fresh connection on the blocking thread pool.
    pub async fn query_blocking<T, F>(&self, f: F) -> Result<T, GenericError>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T, GenericError> + Send + 'static,
    {
        let db = self.clone();
        tokio::task::spawn_blocking(move || {
            let cnxn = db.new_connection()?;
            f(&cnxn)
        })
        .await
        .map_err(|e| GenericError::RuntimeError(format!("DB query task failed: {e}")))?
    }

    pub async fn execute<P: Params>(&self, q: &str, params: P) -> Result<usize, GenericError> {
        let lock = self.cnxn.lock().await;
        lock.execute(q, params)
            .map_err(|e| GenericError::DBError(e.to_string()))
    }

    // Loads a batch of records into the database. Returns the input batch as the Err variant for additional
    // error processing outside of the function
    pub async fn batch_load<T, V: DBRecordBatch<T> + Clone>(
        &self,
        table_name: &str,
        batch: V,
    ) -> Result<(), V> {
        let lock = self.cnxn.lock().await;
        append_batch(&lock, table_name, batch)
    }

    pub async fn lock_inner_client(&self) -> MutexGuard<'_, Connection> {
        self.cnxn.lock().await
    }
}

fn gen_ddl<'a>(cnxn: &'a Connection) -> Result<(), GenericError> {
    for ddl_statement in ddl::DDL {
        cnxn.execute(ddl_statement, [])
            .map_err(|e| GenericError::DBQueryStatementError(e.to_string()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use duckdb::params;
    #[tokio::test]
    async fn test_get_db_client_in_memory() {
        let cli = DBClient::new(None).unwrap();
        assert!(cli.execute("select 1", params![]).await.is_ok());
    }

    /// Writes on the primary connection are visible to cloned connections.
    #[tokio::test]
    async fn test_query_blocking_sees_primary_writes() {
        let cli = DBClient::new(None).unwrap();
        cli.execute("CREATE TABLE t (x INTEGER)", params![])
            .await
            .unwrap();
        cli.execute("INSERT INTO t VALUES (1), (2)", params![])
            .await
            .unwrap();
        let n: i64 = cli
            .query_blocking(|c| {
                c.query_row("SELECT count(*) FROM t", [], |r| r.get(0))
                    .map_err(|e| GenericError::DBError(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(n, 2);
    }
}
