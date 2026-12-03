use crate::collector::LogCollector;
use crate::config::Config;
use anyhow::Result;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::{self, MissedTickBehavior};
use tracing::{error, info, warn};

pub struct Scheduler {
    collector: LogCollector,
    poll_interval: Duration,
    config_rx: Option<watch::Receiver<Arc<Config>>>,
    shutdown_rx: Option<watch::Receiver<bool>>,
}

impl Scheduler {
    pub fn new(collector: LogCollector, poll_interval: Duration) -> Self {
        Self {
            collector,
            poll_interval,
            config_rx: None,
            shutdown_rx: None,
        }
    }

    /// Create a scheduler with hot reload support
    pub fn with_hot_reload(
        collector: LogCollector,
        poll_interval: Duration,
        config_rx: watch::Receiver<Arc<Config>>,
    ) -> Self {
        Self {
            collector,
            poll_interval,
            config_rx: Some(config_rx),
            shutdown_rx: None,
        }
    }

    /// Attach a shutdown channel; when the value becomes `true` (or the sender
    /// is dropped), the scheduler stops cleanly after any in-flight cycle.
    pub fn with_shutdown(mut self, shutdown_rx: watch::Receiver<bool>) -> Self {
        self.shutdown_rx = Some(shutdown_rx);
        self
    }

    pub async fn start(&mut self) -> Result<()> {
        info!(
            "Starting log collection scheduler with interval: {:?}",
            self.poll_interval
        );

        let mut interval = time::interval(self.poll_interval);
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

        // Do initial collection
        if let Err(e) = self.collector.collect_metrics().await {
            error!("Initial metrics collection failed: {}", e);
        }

        // Periodic retention cleanup (metrics.retain_days): far less frequent
        // than collection, so it gets its own coarse timer.
        let mut cleanup_interval = time::interval(Duration::from_secs(60 * 60));
        cleanup_interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
        cleanup_interval.tick().await; // consume the immediate first tick

        loop {
            if self.shutdown_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
                info!("Scheduler received shutdown signal");
                return Ok(());
            }

            tokio::select! {
                _ = async {
                    if let Some(ref mut rx) = self.shutdown_rx {
                        while !*rx.borrow() {
                            if rx.changed().await.is_err() {
                                break;
                            }
                        }
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    info!("Scheduler stopping cleanly");
                    return Ok(());
                }

                // Check for config updates
                changed = async {
                    if let Some(ref mut rx) = self.config_rx {
                        rx.changed().await
                    } else {
                        std::future::pending().await
                    }
                } => {
                    if changed.is_err() {
                        // Sender dropped (reloader task died): selecting on a
                        // closed channel completes instantly every iteration,
                        // which busy-loops. Disable hot reload instead.
                        warn!("Config reload channel closed; disabling hot reload");
                        self.config_rx = None;
                        continue;
                    }
                    if let Some(ref rx) = self.config_rx {
                        let new_config = rx.borrow().clone();
                        info!("Configuration updated, applying changes...");

                        // Update collector config
                        if let Err(e) = self.collector.update_config((*new_config).clone()) {
                            error!("Failed to update collector config: {}", e);
                        } else {
                            // Update poll interval
                            if let Ok(new_interval) = new_config.poll_interval_duration()
                                && new_interval != self.poll_interval {
                                    info!("Poll interval changed from {:?} to {:?}", self.poll_interval, new_interval);
                                    self.poll_interval = new_interval;
                                    interval = time::interval(self.poll_interval);
                                    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
                                    let staleness = (new_interval.as_secs().saturating_mul(3)).max(60);
                                    self.collector.update_health_staleness(staleness);
                                }
                        }
                    }
                }

                // Scheduled collection
                _ = interval.tick() => {
                    if let Err(e) = self.collector.collect_metrics().await {
                        error!("Scheduled metrics collection failed: {}", e);
                    }
                }

                // Retention cleanup (metrics.retain_days)
                _ = cleanup_interval.tick() => {
                    match self.collector.cleanup_old_state().await {
                        Ok(0) => {}
                        Ok(removed) => info!("Retention cleanup removed {} stale state entries", removed),
                        Err(e) => error!("Retention cleanup failed: {}", e),
                    }
                }
            }
        }
    }
}
