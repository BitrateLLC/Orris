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

/// Proxmox VE calls a node by its host name.
fn home_node() -> Option<String> {
    let name = std::fs::read_to_string("/proc/sys/kernel/hostname").ok()?;
    let name = name.trim().split('.').next()?.to_string();
    (!name.is_empty()).then_some(name)
}

/// Runs the agent; only returns if it cannot start.
pub async fn run(config: Config) -> Result<(), String> {
    let state = |e: std::io::Error| format!("{}: {e}", config.state_dir.display());
    let pve = Arc::new(pve::Pve::new(&config)?);
    let journal = Arc::new(journal::Journal::open(&config.state_dir).map_err(state)?);
    let ledger =
        Arc::new(usage::Ledger::open(&config.state_dir, config.list_behind).map_err(state)?);
    let config = Arc::new(config);
    let worker = worker::Worker::new(pve.clone(), journal, ledger.clone(), config.clone());
    worker.resume();

    // Goes on without the panel, so that no traffic is missed.
    let (usage_tx, usage_rx) = watch::channel(None);
    let every = config.report_every;
    let (firewall_tx, firewall_rx) = watch::channel(None);
    let api = pve.clone();
    let firewall = panel::watch_firewall(&api, every * 10, firewall_tx);
    let books = ledger.clone();
    let fullness = usage::watch_filesystems(&api, &books, every * 10);
    let can_build = config.can_build;
    let measure = async move {
        // Proxmox VE itself measures every ten seconds.
        let per_report = every.as_secs().div_ceil(10).max(1) as u32;
        let mut turn = 0;
        let mut tick = tokio::time::interval(every / per_report);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            turn = (turn + 1) % per_report;
            // The first time and then once per interval.
            if turn != 1 % per_report {
                if let Err(err) = usage::count(&pve, &ledger).await {
                    tracing::warn!(%err, "cannot count the traffic");
                }
                continue;
            }
            match usage::collect(&pve, &ledger).await {
                Ok((mut inventory, report)) => {
                    if can_build {
                        inventory.systems = jobs::SYSTEMS.map(str::to_string).into();
                        inventory.home = home_node();
                    }
                    usage_tx.send_replace(Some((inventory, report)));
                }
                Err(err) => tracing::warn!(%err, "cannot see what is in use"),
            }
        }
    };
    let connection = panel::stay_connected(&config, &worker, usage_rx, firewall_rx);
    tokio::join!(measure, firewall, connection, fullness);
    Ok(())
}
