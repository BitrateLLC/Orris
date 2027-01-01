//! Answers someone who waits at a page of the panel: how busy a machine is, and its screen.

use futures_util::{SinkExt, StreamExt};
use reqwest::Method;
use reqwest::header::{AUTHORIZATION, SEC_WEBSOCKET_PROTOCOL};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;
use thorn_idc_protocol::{
    AgentMessage, Ask, CONSOLE_PATH, ErrorCode, JobError, Point, Question, Reply, Secret, Span,
};
use tokio::sync::{Semaphore, mpsc};
use tokio::time::{Instant, interval, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;

use crate::config::Config;
use crate::jobs::{all_backups, all_machines, compare, items, owned};
use crate::pve::{Pve, Result, fail, number, segment};
use crate::socket::{self, Failure, Socket};
use crate::worker::Worker;

const MOST_AT_ONCE: usize = 64;
/// More than fit side by side in a chart say nothing.
const MOST_POINTS: usize = 180;
const SEND_LIMIT: Duration = Duration::from_secs(20);
const PING_EVERY: Duration = Duration::from_secs(25);
/// The panel answers every ping; without a word for this long it is gone.
const SILENCE_LIMIT: Duration = Duration::from_secs(80);
/// Screens stay open for hours, so they have places of their own.
const MOST_CONSOLES: usize = 200;
/// Else a single customer could take all of them.
const MOST_OF_ONE_MACHINE: usize = 4;

static PERMITS: Semaphore = Semaphore::const_new(MOST_AT_ONCE);
static CONSOLES: LazyLock<Mutex<HashMap<u32, usize>>> = LazyLock::new(Mutex::default);

/// A place for one screen, free again once this is dropped.
struct Place(u32);

impl Place {
    fn take(vmid: u32) -> Option<Self> {
        let mut open = CONSOLES.lock().unwrap_or_else(PoisonError::into_inner);
        let all: usize = open.values().sum();
        let of_this = open.entry(vmid).or_default();
        if all >= MOST_CONSOLES || *of_this >= MOST_OF_ONE_MACHINE {
            return None;
        }
        *of_this += 1;
        Some(Self(vmid))
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut open = CONSOLES.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(n) = open.get_mut(&self.0) {
            *n -= 1;
        }
        open.retain(|_, n| *n > 0);
    }
}

/// Works on the answer aside, so that jobs and reports go on.
pub fn take(
    ask: Ask,
    config: &Arc<Config>,
    worker: &Arc<Worker>,
    answers: &mpsc::UnboundedSender<AgentMessage>,
) {
    let (config, worker, answers) = (config.clone(), worker.clone(), answers.clone());
    tokio::spawn(async move {
        let answer = |outcome| {
            let id = ask.id.clone();
            let _ = answers.send(AgentMessage::Answer { id, outcome });
        };
        let pve = &worker.pve;
        match ask.question {
            Question::Metrics { span } => {
                let Ok(_permit) = PERMITS.try_acquire() else {
                    return answer(fail(ErrorCode::Agent, "too many questions at once"));
                };
                answer(metrics(pve, &ask, span).await);
            }
            Question::Compare(ref wanted) => {
                let Ok(_permit) = PERMITS.try_acquire() else {
                    return answer(fail(ErrorCode::Agent, "too many questions at once"));
                };
                answer(compare(pve, &ask.instance, ask.vmid, wanted).await);
            }
            Question::Machines => answer(all_machines(pve).await),
            Question::Backups => answer(all_backups(pve).await),
            Question::Console => {
                let Some(_place) = Place::take(ask.vmid) else {
                    return answer(fail(ErrorCode::Agent, "too many screens are open"));
                };
                match console(&config, pve, &ask).await {
                    Ok((password, screen, panel)) => {
                        answer(Ok(Reply::Console { password }));
                        if let Err(err) = pass_on(screen, panel).await {
                            tracing::debug!(vmid = ask.vmid, %err, "a console ended");
                        }
                    }
                    Err(err) => {
                        tracing::warn!(vmid = ask.vmid, %err, "cannot open a console");
                        answer(Err(err));
                    }
                }
            }
        }
    });
}

async fn metrics(pve: &Pve, ask: &Ask, span: Span) -> Result<Reply> {
    let guest = owned(pve, &ask.instance, ask.vmid).await?;
    let span = match span {
        Span::Hour => "hour",
        Span::Day => "day",
        Span::Week => "week",
        Span::Month => "month",
    };
    let path = format!("{}/rrddata?timeframe={span}&cf=AVERAGE", guest.path);
    let list = pve.get(&path).await?;
    let points: Vec<Point> = items(&list).filter_map(point).collect();
    Ok(Reply::Metrics {
        points: thin_out(&points, MOST_POINTS),
    })
}

fn point(row: &Value) -> Option<Point> {
    let get = |key: &str| number(&row[key]).filter(|v| v.is_finite());
    Some(Point {
        at: get("time")? as i64,
        cpu: get("cpu"),
        memory_used: get("mem"),
        net_in: get("netin"),
        net_out: get("netout"),
        disk_read: get("diskread"),
        disk_write: get("diskwrite"),
    })
}

/// Joins neighbours to averages until at most `most` are left.
fn thin_out(points: &[Point], most: usize) -> Vec<Point> {
    let join = |group: &[Point]| {
        let mean = |get: fn(&Point) -> Option<f64>| {
            let known: Vec<f64> = group.iter().filter_map(get).collect();
            (!known.is_empty()).then(|| known.iter().sum::<f64>() / known.len() as f64)
        };
        Point {
            at: group[0].at,
            cpu: mean(|p| p.cpu),
            memory_used: mean(|p| p.memory_used),
            net_in: mean(|p| p.net_in),
            net_out: mean(|p| p.net_out),
            disk_read: mean(|p| p.disk_read),
            disk_write: mean(|p| p.disk_write),
        }
    };
    let size = points.len().div_ceil(most).max(1);
    points.chunks(size).map(join).collect()
}

/// Connects to the screen of a machine and to the panel; what the one says is for the other.
async fn console(config: &Config, pve: &Pve, ask: &Ask) -> Result<(Secret, Socket, Socket)> {
    let sane = ask.id.len() <= 128 && ask.id.bytes().all(|b| b.is_ascii_alphanumeric());
    if !sane {
        return fail(ErrorCode::Invalid, "bad id");
    }
    let guest = owned(pve, &ask.instance, ask.vmid).await?;
    let mut params = vec![("websocket", "1".into())];
    if !guest.container {
        // Else the ticket itself is the password, which is not for customers.
        params.push(("generate-password", "1".into()));
    }
    let path = format!("{}/vncproxy", guest.path);
    let proxy = pve.call(Method::POST, &path, params).await?;
    let text = |key: &str| proxy[key].as_str();
    let (Some(port), Some(ticket), Some(password)) = (
        number(&proxy["port"]),
        text("ticket"),
        // Containers know no other; VNC only looks at this much of it, and nobody can
        // do anything else with that.
        text("password").or_else(|| text("ticket")?.get(..8)),
    ) else {
        return fail(ErrorCode::Pve, "Proxmox VE did not say where the screen is");
    };
    // Proxmox VE waits a few seconds for this and then gives up.
    let screen = async {
        let path = format!(
            "/api2/json{}/vncwebsocket?port={port}&vncticket={}",
            guest.path,
            segment(ticket)
        );
        let mut request = socket::websocket_url(&config.pve_url, &path).into_client_request()?;
        let headers = request.headers_mut();
        let token = format!("PVEAPIToken={}", config.pve_token);
        headers.insert(AUTHORIZATION, socket::secret(&token)?);
        headers.insert(SEC_WEBSOCKET_PROTOCOL, HeaderValue::from_static("binary"));
        socket::open(request, config.pve_ca.as_deref()).await
    };
    let panel = async {
        let request = socket::to_panel(config, &format!("{CONSOLE_PATH}{}", ask.id))?;
        socket::open(request, None).await
    };
    let failed = |what: &str, err: Failure| JobError {
        code: ErrorCode::Agent,
        message: format!("cannot connect to {what}: {err}"),
    };
    let (screen, panel) = tokio::join!(screen, panel);
    Ok((
        Secret(password.to_string()),
        screen.map_err(|e| failed("the screen", e))?,
        panel.map_err(|e| failed("the panel", e))?,
    ))
}

/// Until one side leaves; then the other one goes as well.
async fn pass_on(screen: Socket, panel: Socket) -> std::result::Result<(), Failure> {
    let (mut to_screen, mut from_screen) = screen.split();
    let (mut to_panel, mut from_panel) = panel.split();
    let mut ping = interval(PING_EVERY);
    let mut last_heard = Instant::now();
    loop {
        tokio::select! {
            frame = from_screen.next() => match frame.transpose()? {
                Some(Message::Binary(data)) => {
                    timeout(SEND_LIMIT, to_panel.send(Message::Binary(data))).await??;
                }
                Some(Message::Close(_)) | None => break,
                Some(_) => {}
            },
            frame = from_panel.next() => {
                last_heard = Instant::now();
                match frame.transpose()? {
                    Some(Message::Binary(data)) => {
                        timeout(SEND_LIMIT, to_screen.send(Message::Binary(data))).await??;
                    }
                    Some(Message::Close(_)) | None => break,
                    Some(_) => {}
                }
            }
            _ = ping.tick() => {
                if last_heard.elapsed() > SILENCE_LIMIT {
                    break;
                }
                timeout(SEND_LIMIT, to_panel.send(Message::Ping(Vec::new().into()))).await??;
            }
        }
    }
    let _ = timeout(SEND_LIMIT, to_panel.close()).await;
    let _ = timeout(SEND_LIMIT, to_screen.close()).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_histories_become_averages() {
        let points: Vec<Point> = (0..5)
            .map(|n| Point {
                at: n,
                cpu: (n != 1).then_some(n as f64),
                ..Point::default()
            })
            .collect();
        assert_eq!(thin_out(&points, 5), points);
        let few = thin_out(&points, 3);
        let seen: Vec<_> = few.iter().map(|p| (p.at, p.cpu)).collect();
        assert_eq!(seen, [(0, Some(0.0)), (2, Some(2.5)), (4, Some(4.0))]);
        assert_eq!(few[0].memory_used, None);
        assert!(thin_out(&[], 3).is_empty());
    }
}
