use std::{env::home_dir, time::Duration};

use crate::{
    log_manager::{
        manager::LogManager,
        persister::{PERSIST_CHANNEL_CAPACITY, start_persistence_loop},
    },
    server::{
        principal::{PrincipalServer, monitor},
        traits::Server,
    },
    taskmanager,
};
use cdktr_core::{exceptions::GenericError, get_cdktr_setting, zmq_helpers::PrincipalConnection};
use cdktr_db::DBClient;
use cdktr_events::start_scheduler;
use cdktr_workflow::WorkflowStore;
use log::{info, warn};
use tokio::{sync::mpsc, task::JoinSet, time::sleep};

/// Runs the main agent loop. Returns the error that stopped it; callers decide
/// whether that should end the process.
pub async fn start_agent(
    instance_id: String,
    max_concurrent_workflows: usize,
) -> Result<(), GenericError> {
    let mut tm = taskmanager::TaskManager::new(instance_id, max_concurrent_workflows).await?;
    tm.start().await
}

/// Starts the main principal loop
pub async fn start_principal(
    instance_host: String,
    instance_port: usize,
    instance_id: String,
    no_scheduler: bool,
) -> Result<(), GenericError> {
    let pid = std::process::id().to_string();
    info!("Starting principal instance with PID {}", pid);
    let db_path = get_cdktr_setting!(CDKTR_DB_PATH);
    let db_path_str = if db_path.contains("$HOME") {
        db_path.replace(
            "$HOME",
            home_dir()
                .expect("Unable to determine user home directory")
                .to_str()
                .expect("Unable to determine user home directory"),
        )
    } else {
        db_path
    };
    let db_client =
        DBClient::new(Some(&db_path_str)).expect("Failed to create DB client on start up");
    let workflows = WorkflowStore::from_dir(get_cdktr_setting!(CDKTR_WORKFLOW_DIR).as_str())
        .await
        .expect("Failed to load workflow store on load");
    info!("Loaded {} workflows into store", workflows.count().await);
    let mut principal_server =
        PrincipalServer::new(instance_id.clone(), workflows.clone(), db_client.clone())?;

    // shared state for the background monitors, taken before the server is moved
    let state = principal_server.state();

    // in-process connection for components running inside the principal
    // (the scheduler), so they don't loop back through TCP
    let (local_connection, local_requests) = PrincipalConnection::in_process(256);

    let mut m_joined: JoinSet<Result<(), GenericError>> = JoinSet::new();

    // start workflow refresh loop
    m_joined.spawn(async move {
        admin_refresh_loop(workflows).await;
        Ok::<(), GenericError>(())
    });

    // log manager feeds the persister directly through a bounded channel;
    // PUB/SUB is only used for live tailing, where dropping is acceptable
    let (persist_tx, persist_rx) = mpsc::channel(PERSIST_CHANNEL_CAPACITY);
    m_joined.spawn(async move {
        LogManager::new(Some(persist_tx)).await?.start().await;
        Ok::<(), GenericError>(())
    });

    // logs persistence to db
    let db_clone = db_client.clone();
    m_joined.spawn(async move {
        start_persistence_loop(db_clone, persist_rx).await;
        Ok::<(), GenericError>(())
    });

    // start ROUTER server loop for principal
    m_joined.spawn(async move {
        principal_server
            .start_with_local(&instance_host, instance_port, Some(local_requests))
            .await
            .expect("CDKTR: Unable to start client server");
        Ok::<(), GenericError>(())
    });

    // start scheduler
    if no_scheduler {
        warn!("Scheduler is disabled for this principal instance");
    } else {
        info!("Scheduler is enabled for this principal instance");
        m_joined.spawn(async move {
            // give the rest of the app 2 seconds to start up before activating schedules
            sleep(Duration::from_millis(2_000)).await;
            let res = start_scheduler(local_connection).await;
            if let Err(e) = &res {
                warn!("Scheduler is not running: {e}");
            }
            res
        });
    }

    // start agent heartbeat monitor
    let hb_state = state.clone();
    m_joined.spawn(async move {
        monitor::agent_heartbeat_monitor(hb_state).await;
        Ok::<(), GenericError>(())
    });

    // re-queue workflows whose fetch was never confirmed
    m_joined.spawn(async move {
        monitor::lease_monitor(state).await;
        Ok::<(), GenericError>(())
    });

    let _ = m_joined.join_all().await;
    std::process::exit(1); // loop has broken
}

/// Runs regular refresh tasks within the principal like persisting the task queue
/// and refreshing workflows from the main directory.
async fn admin_refresh_loop(mut workflows: WorkflowStore) {
    let interval = Duration::from_secs(get_cdktr_setting!(
        CDKTR_WORKFLOW_DIR_REFRESH_FREQUENCY_S,
        usize
    ) as u64);
    loop {
        sleep(interval).await;
        workflows.refresh_workflows().await
    }
}
