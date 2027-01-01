use cdktr_core::{exceptions::GenericError, zmq_helpers::PrincipalConnection};
use log::info;

use crate::traits::EventListener;

mod scheduler;
mod traits;

/// Runs the Scheduler, talking to the principal through `connection`
pub async fn start_scheduler(connection: PrincipalConnection) -> Result<(), GenericError> {
    let mut scheduler = scheduler::Scheduler::new(connection).await?;
    info!("Starting scheduler");
    scheduler.spawn_refresh_loop().await;
    scheduler.start_listening().await?;
    Ok(())
}
