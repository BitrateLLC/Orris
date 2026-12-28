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
/// The API restarts during updates of Proxmox VE; its tasks go on.
const OUTAGE_LIMIT: Duration = Duration::from_secs(300);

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
}

impl Pve {
    pub fn new(config: &Config) -> std::result::Result<Self, String> {
        let mut auth = HeaderValue::from_str(&format!("PVEAPIToken={}", config.pve_token))
            .map_err(|_| "PVE_TOKEN has characters that cannot be in it".to_string())?;
        auth.set_sensitive(true);
        let http = reqwest::Client::builder()
            .tls_backend_preconfigured(crate::tls::client(config.pve_ca.as_deref())?)
            .no_proxy()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            http,
            api: format!("{}/api2/json", config.pve_url),
            auth,
            poll_every: config.poll_every,
        })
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
        note_task: impl FnOnce(&str),
    ) -> Result<()> {
        // Most changes run as a task and return its id; some old versions do them at once.
        if let Some(task) = self.call(method, path, params).await?.as_str()
            && task.starts_with("UPID:")
        {
            note_task(task);
            self.finish(task).await?;
        }
        Ok(())
    }

    /// Waits for a task and returns its error if it failed.
    pub async fn finish(&self, task: &str) -> Result<()> {
        let node = task.split(':').nth(1).unwrap_or_default();
        let path = format!("/nodes/{}/tasks/{}/status", segment(node), segment(task));
        let started = Instant::now();
        let mut last_answer = Instant::now();
        while started.elapsed() < TASK_LIMIT {
            match self.get(&path).await {
                Ok(status) => {
                    last_answer = Instant::now();
                    if status["status"] == "stopped" {
                        let exit = status["exitstatus"].as_str().unwrap_or("unknown result");
                        return if exit == "OK" || exit.starts_with("WARNINGS") {
                            Ok(())
                        } else {
                            fail(ErrorCode::Pve, exit)
                        };
                    }
                }
                Err(err) if last_answer.elapsed() > OUTAGE_LIMIT => return Err(err),
                Err(err) => tracing::warn!(%err, task, "cannot see how the task is doing"),
            }
            tokio::time::sleep(self.poll_every).await;
        }
        fail(ErrorCode::Timeout, format!("task {task} does not finish"))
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
