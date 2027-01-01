//! The connection to the panel. The agent dials out, so the host needs no open port.

use futures_util::{SinkExt, StreamExt};
use rand::Rng;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use thorn_idc_protocol::{
    AgentMessage, ErrorCode, Hello, Inventory, JobError, JobState, PROTOCOL_VERSION, PanelMessage,
    Report, WS_PATH,
};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, interval, sleep, timeout};
use tokio_tungstenite::tungstenite::Message;

use crate::check::firewall_problems;
use crate::config::Config;
use crate::pve::Pve;
use crate::questions;
use crate::socket::{self, Failure, Refused};
use crate::upgrade;
use crate::worker::Worker;

const SEND_LIMIT: Duration = Duration::from_secs(20);
const PING_EVERY: Duration = Duration::from_secs(20);
/// Without a sign of life for this long, the connection is dead.
const SILENCE_LIMIT: Duration = Duration::from_secs(65);
const LONGEST_WAIT: Duration = Duration::from_secs(60);
/// The panel has to hear from us soon, also if a node takes its time to say how it is.
const FIREWALL_LIMIT: Duration = Duration::from_secs(10);

pub type Usage = Option<(Inventory, Report)>;

/// Keeps a connection to the panel, for ever.
pub async fn stay_connected(
    config: &Arc<Config>,
    worker: &Arc<Worker>,
    usage: watch::Receiver<Usage>,
    firewall: watch::Receiver<Option<bool>>,
) {
    let mut wait = Duration::from_secs(1);
    loop {
        let started = Instant::now();
        let end = match connect_and_serve(config, worker, usage.clone(), firewall.clone()).await {
            Ok(()) => "the panel closed the connection".to_string(),
            Err(err) => err.to_string(),
        };
        if started.elapsed() > LONGEST_WAIT {
            wait = Duration::from_secs(1);
        }
        // A little chance keeps many agents from coming back all at once.
        let pause = wait.mul_f64(rand::rng().random_range(0.5..1.0));
        tracing::warn!(
            reason = end,
            retry_secs = pause.as_secs(),
            "not connected to the panel"
        );
        sleep(pause).await;
        wait = (wait * 2).min(LONGEST_WAIT);
    }
}

async fn connect_and_serve(
    config: &Arc<Config>,
    worker: &Arc<Worker>,
    mut usage: watch::Receiver<Usage>,
    mut firewall: watch::Receiver<Option<bool>>,
) -> Result<(), Failure> {
    let socket = match socket::open(socket::to_panel(config, WS_PATH)?, None).await {
        Err(err) if err.downcast_ref::<Refused>().is_some_and(|r| r.0 == 401) => {
            return Err("the panel does not accept ORRIS_AGENT_ID and ORRIS_AGENT_TOKEN".into());
        }
        other => other?,
    };
    tracing::info!("connected to the panel");
    let (mut tx, mut rx) = socket.split();
    let mut send = async |frame: Message| -> Result<(), Failure> {
        Ok(timeout(SEND_LIMIT, tx.send(frame)).await??)
    };

    let mut about_us = hello(config, worker).await;
    send(text(&AgentMessage::Hello(about_us.clone()))).await?;
    // What was seen before is older than what we just said, unless we could not tell.
    if about_us.firewall_enabled.is_none() {
        firewall.mark_changed();
    } else {
        firewall.mark_unchanged();
    }
    usage.mark_changed();
    let mut sent_inventory = None;
    let mut news = worker.journal.watch();
    news.mark_changed();
    let mut seen = 0;
    let mut ping = interval(PING_EVERY);
    let mut last_heard = Instant::now();
    let (answer, mut answers) = mpsc::unbounded_channel();

    loop {
        tokio::select! {
            frame = rx.next() => {
                let Some(frame) = frame else { return Ok(()) };
                last_heard = Instant::now();
                match frame? {
                    Message::Text(message) => {
                        if let Ok(PanelMessage::Ask(ask)) = serde_json::from_str(&message) {
                            questions::take(ask, config, worker, &answer);
                        } else if let Some(refusal) = receive(config, worker, &message) {
                            send(text(&refusal)).await?;
                        }
                    }
                    Message::Close(_) => return Ok(()),
                    _ => {}
                }
            }
            Some(message) = answers.recv() => send(text(&message)).await?,
            _ = news.changed() => {
                let (updates, version) = worker.journal.since(seen);
                for (id, state) in updates {
                    send(text(&AgentMessage::JobUpdate { id, state })).await?;
                }
                seen = version;
            }
            _ = usage.changed() => {
                let Some((inventory, report)) = usage.borrow_and_update().clone() else {
                    continue;
                };
                if sent_inventory.as_ref() != Some(&inventory) {
                    send(text(&AgentMessage::Inventory(inventory.clone()))).await?;
                    sent_inventory = Some(inventory);
                }
                send(text(&AgentMessage::Report(report))).await?;
            }
            _ = firewall.changed() => {
                let now = *firewall.borrow_and_update();
                if now.is_some() && now != about_us.firewall_enabled {
                    about_us.firewall_enabled = now;
                    let unfinished = worker.journal.unfinished();
                    about_us.unfinished_jobs = unfinished.into_iter().map(|j| j.id).collect();
                    send(text(&AgentMessage::Hello(about_us.clone()))).await?;
                }
            }
            _ = ping.tick() => {
                if last_heard.elapsed() > SILENCE_LIMIT {
                    return Err("the panel went silent".into());
                }
                send(Message::Ping(Vec::new().into())).await?;
            }
        }
    }
}

fn text(message: &AgentMessage) -> Message {
    Message::text(serde_json::to_string(message).expect("messages are plain data"))
}

/// Whether the firewall keeps machines to their addresses, for as long as the agent runs.
pub async fn watch_firewall(pve: &Pve, every: Duration, seen: watch::Sender<Option<bool>>) {
    let mut tick = interval(every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        match firewall_problems(pve).await {
            Ok(problems) => {
                let on = Some(problems.is_empty());
                // Also if nothing changed: a connection may have seen something else meanwhile.
                if seen.send_replace(on) != on && !problems.is_empty() {
                    tracing::warn!("{}", problems.join("; "));
                }
            }
            Err(err) => tracing::warn!(%err, "cannot see the firewall"),
        }
    }
}

async fn hello(config: &Config, worker: &Worker) -> Hello {
    let pve: &Pve = &worker.pve;
    let version = pve.get("/version").await.ok();
    let firewall = timeout(FIREWALL_LIMIT, firewall_problems(pve)).await;
    let unfinished = worker.journal.unfinished();
    Hello {
        protocol: PROTOCOL_VERSION,
        agent_version: crate::VERSION.into(),
        pve_version: version.and_then(|v| Some(v["version"].as_str()?.to_string())),
        firewall_enabled: firewall.ok().and_then(|f| Some(f.ok()?.is_empty())),
        unfinished_jobs: unfinished.into_iter().map(|j| j.id).collect(),
        features: upgrade::features(config),
    }
}

/// Handles a message. The answer is only for a job that was refused right away.
fn receive(config: &Config, worker: &Arc<Worker>, message: &str) -> Option<AgentMessage> {
    let value: Value = serde_json::from_str(message).unwrap_or_default();
    let id = value["id"].as_str().unwrap_or_default().to_string();
    let is_job = value["type"] == "job";
    let error = match serde_json::from_value(value) {
        Ok(PanelMessage::JobAck { id }) => {
            worker.journal.acknowledge(&id);
            return None;
        }
        Ok(PanelMessage::Job(job)) => worker.submit(*job).err()?,
        Ok(PanelMessage::CancelJob { id }) => {
            worker.cancel(&id);
            return None;
        }
        Ok(PanelMessage::Ask(_)) => return None,
        Ok(PanelMessage::Upgrade { version }) => {
            upgrade::request(config, &version);
            return None;
        }
        Err(err) if is_job => JobError {
            code: ErrorCode::Unsupported,
            message: format!("this agent does not understand the job: {err}"),
        },
        Err(_) => {
            // Not the text itself: it may hold a password.
            tracing::warn!("unknown message from the panel; the agent may need an update");
            return None;
        }
    };
    tracing::warn!(job = id, %error, "job refused");
    let state = JobState::Failed { error };
    Some(AgentMessage::JobUpdate { id, state })
}
