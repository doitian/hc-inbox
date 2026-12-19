//! Removes done messages once they are older than the retention period, on a schedule kept in the database so a
//! server that restarts often still purges.

use std::sync::Arc;
use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use tokio::sync::watch;

use crate::store::Store;

/// The longest the task sleeps before reading the clock again, so a machine that slept past a purge's time purges
/// within this of waking.
const CHECK_EVERY: Duration = Duration::from_secs(60 * 60);
/// The shortest it sleeps, so a `purge_interval` of zero purges once a minute rather than without pause.
const CHECK_AT_MOST: Duration = Duration::from_secs(60);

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

/// Purges when one is due, at start and then when the next is due, reading the clock again at least every
/// [`CHECK_EVERY`], until `stopped` turns true.
pub(crate) async fn run(
    store: Arc<Store>,
    retention: Retention,
    mut stopped: watch::Receiver<bool>,
) {
    loop {
        let store = store.clone();
        let next = match tokio::task::spawn_blocking(move || store.purge_if_due(retention)).await {
            Ok(Ok((purged, next))) => {
                if let Some(count) = purged {
                    tracing::info!(count, "purged done messages");
                }
                Some(next)
            }
            Ok(Err(err)) => {
                tracing::warn!("purge failed: {err}");
                None
            }
            Err(err) => {
                tracing::error!("purge task failed: {err}");
                None
            }
        };
        tokio::select! {
            _ = tokio::time::sleep(sleep_until(next, Timestamp::now())) => {}
            _ = stopped.wait_for(|stop| *stop) => return,
        }
    }
}

/// How long to sleep before checking again for a purge due at `next`; `None` retries after [`CHECK_EVERY`].
fn sleep_until(next: Option<Timestamp>, now: Timestamp) -> Duration {
    let Some(next) = next else {
        return CHECK_EVERY;
    };
    Duration::try_from(now.duration_until(next))
        .unwrap_or(Duration::ZERO)
        .clamp(CHECK_AT_MOST, CHECK_EVERY)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_sleeps_until_the_next_purge_but_rechecks_within_the_hour() {
        let now = Timestamp::from_second(1_800_000_000).unwrap();
        let at = |secs: i64| Some(now.checked_add(SignedDuration::from_secs(secs)).unwrap());
        assert_eq!(sleep_until(at(15 * 60), now), Duration::from_secs(15 * 60));
        assert_eq!(sleep_until(at(7 * 24 * 3600), now), CHECK_EVERY);
        assert_eq!(sleep_until(at(0), now), CHECK_AT_MOST);
        assert_eq!(sleep_until(at(-60), now), CHECK_AT_MOST);
        assert_eq!(sleep_until(Some(Timestamp::MAX), now), CHECK_EVERY);
        assert_eq!(sleep_until(None, now), CHECK_EVERY);
    }
}
