//! Runs virtual machines on Proxmox VE for the Thorn panel.
//!
//! The panel decides what should happen and sends jobs; this agent carries them out through
//! the API of Proxmox VE and reports back what is in use. See `thorn_idc_protocol` for what
//! the two say to each other.

pub mod check;
pub mod config;
mod guest;
mod jobs;
mod journal;
mod panel;
pub mod pve;
mod questions;
mod socket;
mod tls;
pub mod upgrade;
mod usage;
mod worker;

use std::sync::Arc;
use tokio::sync::watch;

use config::Config;

/// The tag of the release without its `v`; the one in `Cargo.toml` if built by hand.
pub const VERSION: &str = match option_env!("ORRIS_BUILD_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

/// Runs the agent; only returns if it cannot start.
pub async fn run(config: Config) -> Result<(), String> {
    let state = |e: std::io::Error| format!("{}: {e}", config.state_dir.display());
    let pve = Arc::new(pve::Pve::new(&config)?);
    let journal = Arc::new(journal::Journal::open(&config.state_dir).map_err(state)?);
    let ledger = Arc::new(usage::Ledger::open(&config.state_dir).map_err(state)?);
    let worker = worker::Worker::new(pve.clone(), journal, ledger.clone(), config.parallel_jobs);
    worker.resume();

    // Goes on without the panel, so that no traffic is missed.
    let (usage_tx, usage_rx) = watch::channel(None);
    let every = config.report_every;
    let measure = async move {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            match usage::collect(&pve, &ledger).await {
                Ok(usage) => drop(usage_tx.send_replace(Some(usage))),
                Err(err) => tracing::warn!(%err, "cannot see what is in use"),
            }
        }
    };
    let config = Arc::new(config);
    tokio::join!(measure, panel::stay_connected(&config, &worker, usage_rx));
    Ok(())
}
