//! Settings, all from environment variables.

use std::path::PathBuf;
use std::time::Duration;

#[derive(Clone)]
pub struct Config {
    /// Address of the panel, such as `https://panel.example.com`.
    pub panel_url: String,
    pub agent_id: String,
    pub agent_token: String,
    pub pve_url: String,
    /// `user@realm!name=secret`.
    pub pve_token: String,
    /// Certificate authority of the Proxmox VE API; public ones are trusted if absent.
    pub pve_ca: Option<PathBuf>,
    pub state_dir: PathBuf,
    pub report_every: Duration,
    /// How many jobs run at once, each on another machine.
    pub parallel_jobs: usize,
    /// How often to look whether a task of Proxmox VE is done.
    pub poll_every: Duration,
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let config = Self {
            panel_url: without_slash(required("ORRIS_PANEL_URL")?),
            agent_id: required("ORRIS_AGENT_ID")?,
            agent_token: required("ORRIS_AGENT_TOKEN")?,
            pve_url: without_slash(
                optional("PVE_URL").unwrap_or_else(|| "https://127.0.0.1:8006".into()),
            ),
            pve_token: required("PVE_TOKEN")?,
            pve_ca: optional("PVE_CA_FILE").map(PathBuf::from),
            state_dir: optional("STATE_DIRECTORY")
                .unwrap_or_else(|| "/var/lib/orris".into())
                .into(),
            report_every: Duration::from_secs(number("ORRIS_REPORT_SECS", 30)?.max(5)),
            parallel_jobs: number("ORRIS_PARALLEL_JOBS", 4)?.clamp(1, 64) as usize,
            poll_every: Duration::from_secs(1),
        };
        // Passwords of customers travel over both connections.
        for (name, url) in [
            ("ORRIS_PANEL_URL", &config.panel_url),
            ("PVE_URL", &config.pve_url),
        ] {
            let local = ["http://127.0.0.1", "http://localhost", "http://[::1]"]
                .iter()
                .any(|p| {
                    url.strip_prefix(p)
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with([':', '/']))
                });
            if !url.starts_with("https://") && !local {
                return Err(format!("{name} must start with https://"));
            }
        }
        Ok(config)
    }
}

fn optional(name: &str) -> Option<String> {
    let value = std::env::var(name).ok()?;
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

fn without_slash(url: String) -> String {
    url.trim_end_matches('/').to_string()
}

fn required(name: &str) -> Result<String, String> {
    optional(name).ok_or_else(|| format!("{name} is not set"))
}

fn number(name: &str, default: u64) -> Result<u64, String> {
    match optional(name) {
        Some(v) => v.parse().map_err(|_| format!("{name} is not a number")),
        None => Ok(default),
    }
}
