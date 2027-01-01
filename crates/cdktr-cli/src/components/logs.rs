use cdktr_api::{LogQuery, query_logs_paged};
use cdktr_core::{utils::get_principal_uri, zmq_helpers::PrincipalConnection};
use cdktr_ipc::log_manager::{client::LogsClient, model::LogMessage};
use log::error;
use log::info;
use std::time::SystemTime;

/// Log management CLI
/// This allows you to tail logs from the principal log manager
/// and filter them by workflow ID
#[derive(clap::Args)]
#[command(version, about, long_about = None)]
pub struct LogArgs {
    /// The log level to set for the application
    #[arg(long, short, default_value = "info")]
    pub log_level: String,

    /// Tail the log stream instead of reading
    /// stored logs
    #[arg(long, short)]
    pub tail: bool,

    /// Verbose workflow and task instance ids
    #[arg(long, short)]
    pub verbose: bool,

    /// The workflow ID to filter logs by
    /// if not provided, all logs will be shown
    /// that are received by the principal log manager
    #[arg(long, short('w'))]
    pub workflow_id: Option<String>,

    /// Filter logs by a specific workflow instance
    /// id
    #[arg(long, short('i'))]
    pub workflow_instance_id: Option<String>,

    /// The number of log lines to return, starting from the
    /// oldest in the time range. Returns all if not provided
    #[arg(long, short)]
    pub number: Option<usize>,

    /// Lower bound tiemstamp for which logs should be read. Inclusive.
    #[arg(long, short, value_parser = humantime::parse_rfc3339_weak)]
    pub start_datetime_utc: Option<SystemTime>,

    /// Upper bound timestamp for which logs
    /// should be retrieved. Non-inclusive.
    #[arg(long, short, value_parser = humantime::parse_rfc3339_weak)]
    pub end_datetime_utc: Option<SystemTime>,
}

pub async fn handle_logs(args: LogArgs) {
    let print_func = if args.verbose {
        |msg: LogMessage| println!("{}", msg.format_full())
    } else {
        |msg: LogMessage| println!("{}", msg.format())
    };

    if args.tail {
        tail_logs(args, print_func).await
    } else {
        info!("Querying logs from db");
        query_logs(args).await
    }
}

async fn tail_logs(args: LogArgs, print_func: impl Fn(LogMessage)) {
    let mut logs_client = match LogsClient::new(
        "cdktr-cli".to_string(),
        &args.workflow_id.unwrap_or("".to_string()),
    )
    .await
    {
        Ok(client) => client,
        Err(e) => {
            println!("{}", e.to_string());
            return;
        }
    };
    let (tx, mut rx) = tokio::sync::mpsc::channel::<LogMessage>(100);
    tokio::spawn(async move { logs_client.listen(tx, None).await });
    while let Some(msg) = rx.recv().await {
        print_func(msg);
    }
}

async fn query_logs(args: LogArgs) {
    let to_millis = |dt: SystemTime| {
        dt.duration_since(SystemTime::UNIX_EPOCH)
            .expect("Timestamps must not be before 1970")
            .as_millis() as u64
    };
    let query = LogQuery {
        start_timestamp_ms: args.start_datetime_utc.map(to_millis),
        end_timestamp_ms: args.end_datetime_utc.map(to_millis),
        workflow_id: args.workflow_id,
        workflow_instance_id: args.workflow_instance_id,
        verbose: args.verbose,
        limit: args.number,
    };
    let connection = PrincipalConnection::shared(get_principal_uri());
    let result = query_logs_paged(&connection, query, |logs| {
        for log_msg in logs {
            println!("{}", log_msg)
        }
    })
    .await;
    if let Err(e) = result {
        error!("{}", e.to_string())
    }
}
