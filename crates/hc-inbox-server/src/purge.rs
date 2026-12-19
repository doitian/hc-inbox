//! Removes done messages once they are older than the retention period, on a schedule kept in the database so a
//! server that restarts often still purges.

use std::sync::Arc;
use std::time::Duration;

use jiff::SignedDuration;
use tokio::sync::watch;

use crate::store::Store;

/// How often the schedule is checked. The clock is read afresh each time, so a laptop that slept past a purge's time
/// purges within this of waking.
const CHECK_EVERY: Duration = Duration::from_secs(60 * 60);

/// `purge_after` and `purge_interval`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retention {
    /// How long a done message is kept after its last update.
    pub after: SignedDuration,
    /// The least time between two purges.
    pub interval: SignedDuration,
}

impl Default for Retention {
    fn default() -> Self {
        Self {
            after: SignedDuration::from_hours(30 * 24),
            interval: SignedDuration::from_hours(7 * 24),
        }
    }
}

/// Purges when one is due, at start and then every [`CHECK_EVERY`], until `stopped` turns true.
pub(crate) async fn run(
    store: Arc<Store>,
    retention: Retention,
    mut stopped: watch::Receiver<bool>,
) {
    loop {
        let store = store.clone();
        match tokio::task::spawn_blocking(move || store.purge_if_due(retention)).await {
            Ok(Ok(Some(count))) => tracing::info!(count, "purged done messages"),
            Ok(Ok(None)) => {}
            Ok(Err(err)) => tracing::warn!("purge failed: {err}"),
            Err(err) => tracing::error!("purge task failed: {err}"),
        }
        tokio::select! {
            _ = tokio::time::sleep(CHECK_EVERY) => {}
            _ = stopped.wait_for(|stop| *stop) => return,
        }
    }
}
