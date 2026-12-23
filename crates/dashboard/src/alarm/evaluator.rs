//! The background evaluation of the alarms.
//!
//! Implements `spec/15-dashboard.md` §5.9.
//!
//! The only thing that escalates. A page shows what the rules say and changes
//! nothing, so an alarm at 3am does not wait for somebody to open one.

use std::sync::Arc;
use std::time::Duration;

use ihb_runtime::shutdown::Watcher;

use crate::alarm::notify::Notifier;
use crate::alarm::store::AlarmStore;
use crate::observe::Observatory;
use crate::web::AppState;

/// Evaluate every alarm now, and again `interval` after each evaluation ends,
/// until told to stop (§5.9.2, §5.9.4).
pub async fn run<O, S, N>(
    state: Arc<AppState<O, S>>,
    notifier: N,
    interval: Duration,
    watcher: Watcher,
) where
    O: Observatory,
    S: AlarmStore,
    N: Notifier,
{
    loop {
        state
            .escalate_alarms(crate::web::now_utc(), &notifier, &watcher)
            .await;
        // Also false when the stop came during the evaluation.
        if !watcher.sleep(interval).await {
            return;
        }
    }
}
