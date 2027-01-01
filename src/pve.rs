//! The part of the Proxmox VE API the agent uses.

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::Method;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use serde_json::Value;
use std::time::{Duration, Instant};
use thorn_idc_protocol::{ErrorCode, JobError};

use crate::config::Config;

pub type Result<T> = std::result::Result<T, JobError>;
pub type Params<'a> = Vec<(&'a str, String)>;

/// Copying a large template takes a while.
const TASK_LIMIT: Duration = Duration::from_secs(2 * 3600);
/// Whoever gives up on a restore leaves the machine with the settings of the backup, and on a
/// move with a card that is not fit for the bridge of the new node.
const RESTORE_LIMIT: Duration = Duration::from_secs(24 * 3600);
/// The API restarts during updates of Proxmox VE; its tasks go on.
const OUTAGE_LIMIT: Duration = Duration::from_secs(300);

/// How often to read what a task writes, compared with looking whether it is done.
const LOG_EVERY: u32 = 3;
/// Those that say how far they are.
const TELL: [&str; 8] = [
    "vzdump",
    "qmclone",
    "qmrestore",
    "vzrestore",
    "vzcreate",
    "qmigrate",
    "vzmigrate",
    "qmmove",
];
/// Those that clean up after themselves if they are stopped.
const STOPPABLE: [&str; 3] = ["vzdump", "qmigrate", "vzmigrate"];

/// Whoever waits for a task of Proxmox VE.
pub trait Waiting: Sync {
    fn started(&self, _task: &str) {}
    fn percent(&self, _percent: u8) {}
    /// Whether the outcome is of no interest any more.
    fn gave_up(&self) -> bool {
        false
    }
}

/// Only wants it done.
pub struct Patient;

impl Waiting for Patient {}

pub fn fail<T>(code: ErrorCode, message: impl Into<String>) -> Result<T> {
    Err(JobError {
        code,
        message: message.into(),
    })
}

/// Percent-encodes one part of a path.
pub fn segment(s: &str) -> String {
    const KEEP: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.');
    utf8_percent_encode(s, KEEP).to_string()
}

pub struct Pve {
    http: reqwest::Client,
    api: String,
    auth: HeaderValue,
    poll_every: Duration,
    /// Where new machines go. The account sees none outside of it.
    pub pool: Option<String>,
    /// Whether the account may have machines started on other nodes.
    pub ha: bool,
}

impl Pve {
    pub fn new(config: &Config) -> std::result::Result<Self, String> {
        let mut auth = HeaderValue::from_str(&format!("PVEAPIToken={}", config.pve_token))
            .map_err(|_| "PVE_TOKEN has characters that cannot be in it".to_string())?;
        auth.set_sensitive(true);
        let http = reqwest::Client::builder()
            .tls_backend_preconfigured(crate::tls::client(config.pve_ca.as_deref())?)
            .no_proxy()
            // It never sends one, and a password must not follow it elsewhere.
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            http,
            api: format!("{}/api2/json", config.pve_url),
            auth,
            poll_every: config.poll_every,
            pool: config.pve_pool.clone(),
            ha: config.pve_ha,
        })
    }

    /// Whether there is a machine with this id, also one we have no right to see.
    pub async fn is_taken(&self, vmid: u32) -> Result<bool> {
        match self.get(&format!("/cluster/nextid?vmid={vmid}")).await {
            Ok(_) => Ok(false),
            // The words of version 9 and of version 8.
            Err(err)
                if ["already in use", "already exists"]
                    .iter()
                    .any(|w| err.message.contains(w)) =>
            {
                Ok(true)
            }
            // Free, but not an id Proxmox VE would propose.
            Err(err) if err.message.contains("(vmid: ") => Ok(false),
            Err(err) => Err(err),
        }
    }

    pub async fn get(&self, path: &str) -> Result<Value> {
        self.call(Method::GET, path, Vec::new()).await
    }

    /// Changes something and waits until Proxmox VE is done with it.
    pub async fn change(
        &self,
        method: Method,
        path: &str,
        params: Params<'_>,
        waiting: &dyn Waiting,
    ) -> Result<()> {
        // Most changes run as a task and return its id; some old versions do them at once.
        if let Some(task) = self.call(method, path, params).await?.as_str()
            && task.starts_with("UPID:")
        {
            waiting.started(task);
            self.finish(task, waiting).await?;
        }
        Ok(())
    }

    /// Waits for a task and returns its error if it failed.
    pub async fn finish(&self, task: &str, waiting: &dyn Waiting) -> Result<()> {
        let node = task.split(':').nth(1).unwrap_or_default();
        let task_path = format!("/nodes/{}/tasks/{}", segment(node), segment(task));
        let path = format!("{task_path}/status");
        let (mut stopped, mut looks, mut lines) = (false, 0, 0);
        let started = Instant::now();
        let mut last_answer = Instant::now();
        while started.elapsed() < limit(task) {
            match self.get(&path).await {
                Ok(status) => {
                    last_answer = Instant::now();
                    if status["status"] == "stopped" {
                        let exit = status["exitstatus"].as_str().unwrap_or("unknown result");
                        return if exit == "OK" || exit.starts_with("WARNINGS") {
                            Ok(())
                        } else if stopped {
                            fail(ErrorCode::Cancelled, "cancelled")
                        } else {
                            fail(ErrorCode::Pve, exit)
                        };
                    }
                }
                Err(err) if last_answer.elapsed() > OUTAGE_LIMIT => return Err(err),
                Err(err) => tracing::warn!(%err, task, "cannot see how the task is doing"),
            }
            if !stopped && is_one_of(task, &STOPPABLE) && waiting.gave_up() {
                match self.call(Method::DELETE, &task_path, Vec::new()).await {
                    Ok(_) => stopped = true,
                    Err(err) => tracing::warn!(%err, task, "cannot stop the task"),
                }
            }
            looks += 1;
            if looks % LOG_EVERY == 0 && is_one_of(task, &TELL) {
                let (read, percent) = self.progress(&task_path, lines).await;
                lines = read;
                if let Some(percent) = percent {
                    waiting.percent(percent);
                }
            }
            tokio::time::sleep(self.poll_every).await;
        }
        fail(ErrorCode::Timeout, format!("task {task} does not finish"))
    }

    /// What a task wrote after the first `seen` lines: how many there are now, and how far it
    /// says it is.
    async fn progress(&self, task_path: &str, seen: u64) -> (u64, Option<u8>) {
        let path = format!("{task_path}/log?start={seen}&limit=500");
        let log = self.get(&path).await.unwrap_or_default();
        let (mut last, mut percent) = (seen, None);
        for line in log.as_array().into_iter().flatten() {
            let n = number(&line["n"]).unwrap_or(0.0) as u64;
            // Without a new line Proxmox VE says so in one.
            if n > seen {
                last = last.max(n);
                percent = percent_in(line["t"].as_str().unwrap_or_default()).or(percent);
            }
        }
        (last, percent)
    }

    pub async fn call(&self, method: Method, path: &str, params: Params<'_>) -> Result<Value> {
        let query = form_urlencoded::Serializer::new(String::new())
            .extend_pairs(&params)
            .finish();
        let in_body = method == Method::POST || method == Method::PUT;
        let mut url = format!("{}{path}", self.api);
        if !in_body && !query.is_empty() {
            url = format!("{url}?{query}");
        }
        let mut request = self
            .http
            .request(method.clone(), url)
            .header(AUTHORIZATION, self.auth.clone());
        if in_body {
            request = request
                .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(query);
        }
        let offline = |e: reqwest::Error| JobError {
            code: ErrorCode::Pve,
            message: format!("no answer from Proxmox VE: {}", causes(&e.without_url())),
        };
        let response = request.send().await.map_err(offline)?;
        let status = response.status();
        // Proxmox VE explains errors in the status line, and invalid values in the body.
        let reason = response
            .extensions()
            .get::<hyper::ext::ReasonPhrase>()
            .map(|r| String::from_utf8_lossy(r.as_bytes()).trim().to_string());
        let body = response.bytes().await.map_err(offline)?;
        let mut reply: Value = serde_json::from_slice(&body).unwrap_or_default();
        if status.is_success() {
            return Ok(reply["data"].take());
        }
        let mut message = reason
            .or_else(|| Some(reply["message"].as_str()?.trim().to_string()))
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| status.to_string());
        for (field, error) in reply["errors"].as_object().into_iter().flatten() {
            let error = error.as_str().unwrap_or_default().trim();
            message.push_str(&format!(" ({field}: {error})"));
        }
        tracing::debug!(%method, path, %status, message, "Proxmox VE refused");
        fail(ErrorCode::Pve, message)
    }
}

/// How long a task may take; its kind is a part of its id.
fn limit(task: &str) -> Duration {
    let long = ["qmrestore", "vzrestore", "qmigrate", "vzmigrate"];
    if is_one_of(task, &long) {
        RESTORE_LIMIT
    } else {
        TASK_LIMIT
    }
}

/// The kind of a task is a part of its id.
fn is_one_of(task: &str, kinds: &[&str]) -> bool {
    task.split(':').nth(5).is_some_and(|k| kinds.contains(&k))
}

/// The last share in a line such as `transferred 1.6 GiB of 32.0 GiB (5.00%)`.
fn percent_in(line: &str) -> Option<u8> {
    let (before, _) = line.rsplit_once('%')?;
    let before = before.trim_end();
    let digits = before.rfind(|c: char| !c.is_ascii_digit() && c != '.');
    let share: f64 = before[digits.map_or(0, |at| at + 1)..].parse().ok()?;
    (0.0..=100.0).contains(&share).then_some(share as u8)
}

fn causes(err: &dyn std::error::Error) -> String {
    let mut text = err.to_string();
    let mut next = err.source();
    while let Some(cause) = next {
        text.push_str(&format!(": {cause}"));
        next = cause.source();
    }
    text
}

/// Proxmox VE writes numbers and booleans as either numbers or strings.
pub fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        _ => None,
    }
}

pub fn truthy(value: &Value) -> bool {
    number(value).is_some_and(|n| n != 0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_restore_or_a_move_may_take_longer() {
        let of = |kind: &str| {
            limit(&format!(
                "UPID:pve1:0001A2B3:0000A1B2:6A3F0000:{kind}:1001:orris@pve!agent:"
            ))
        };
        assert_eq!(of("qmrestore"), RESTORE_LIMIT);
        assert_eq!(of("vzrestore"), RESTORE_LIMIT);
        assert_eq!(of("qmigrate"), RESTORE_LIMIT);
        assert_eq!(of("vzdump"), TASK_LIMIT);
    }

    #[test]
    fn finds_out_how_far_a_task_is() {
        for (line, percent) in [
            (
                "INFO:  12% (3.9 GiB of 32.0 GiB) in 6s, read: 666 MiB/s",
                Some(12),
            ),
            ("transferred 1.6 GiB of 32.0 GiB (5.00%)", Some(5)),
            (
                "progress 99% (read 34017902592 bytes, duration 92 sec)",
                Some(99),
            ),
            ("drive-scsi0: bytes progression: 12.32 %", Some(12)),
            (
                "drive-scsi0: transferred 3.3 GiB of 32.0 GiB (10.21%) in 10s",
                Some(10),
            ),
            ("INFO: starting new backup job: vzdump 1001", None),
            ("rate=300%", None),
            ("100%ä", Some(100)),
            ("%", None),
        ] {
            assert_eq!(percent_in(line), percent, "{line}");
        }
    }
}
