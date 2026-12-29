//! Settings, all from one JSON file; the installer keeps it next to the program.

use serde::Deserialize;
use std::path::{Path, PathBuf};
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
    /// Whether the installer left somebody who can replace the agent.
    pub can_upgrade: bool,
}

/// The file as it is written.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    panel_url: String,
    agent_id: String,
    token: String,
    pve_token: String,
    #[serde(default = "local_pve")]
    pve_url: String,
    /// Relative ones start at the file, not at wherever the agent was started.
    pve_ca_file: Option<PathBuf>,
    #[serde(default = "thirty")]
    report_interval_secs: u64,
    #[serde(default = "four")]
    parallel_jobs: usize,
}

fn local_pve() -> String {
    "https://127.0.0.1:8006".into()
}

fn thirty() -> u64 {
    30
}

fn four() -> usize {
    4
}

impl Config {
    /// `config.json` next to the program, wherever a link to it may be.
    pub fn default_path() -> Result<PathBuf, String> {
        let program = std::env::current_exe().and_then(|p| p.canonicalize());
        let program = program.map_err(|e| format!("cannot tell where this program is: {e}"))?;
        Ok(program.with_file_name("config.json"))
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path);
        let text = text.map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let dir = path.parent().unwrap_or(Path::new("."));
        Self::parse(&text, dir).map_err(|e| format!("{}: {e}", path.display()))
    }

    fn parse(text: &str, dir: &Path) -> Result<Self, String> {
        let file: File = serde_json::from_str(text).map_err(|e| e.to_string())?;
        for (name, value) in [
            ("panel_url", &file.panel_url),
            ("agent_id", &file.agent_id),
            ("token", &file.token),
            ("pve_url", &file.pve_url),
            ("pve_token", &file.pve_token),
        ] {
            if value.trim().is_empty() {
                return Err(format!("{name} is empty"));
            }
        }
        // Passwords of customers travel over both connections.
        for (name, url) in [("panel_url", &file.panel_url), ("pve_url", &file.pve_url)] {
            let local = ["http://127.0.0.1", "http://localhost", "http://[::1]"]
                .iter()
                .any(|p| {
                    url.trim()
                        .strip_prefix(p)
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with([':', '/']))
                });
            if !url.trim().starts_with("https://") && !local {
                return Err(format!("{name} must start with https://"));
            }
        }
        Ok(Self {
            panel_url: without_slash(&file.panel_url),
            agent_id: file.agent_id.trim().into(),
            agent_token: file.token.trim().into(),
            pve_url: without_slash(&file.pve_url),
            pve_token: file.pve_token.trim().into(),
            pve_ca: file.pve_ca_file.map(|p| dir.join(p)),
            state_dir: dir.join("state"),
            report_every: Duration::from_secs(file.report_interval_secs.max(5)),
            parallel_jobs: file.parallel_jobs.clamp(1, 64),
            poll_every: Duration::from_secs(1),
            can_upgrade: crate::upgrade::is_set_up(),
        })
    }
}

fn without_slash(url: &str) -> String {
    url.trim().trim_end_matches('/').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn parse(change: impl FnOnce(&mut Value)) -> Result<Config, String> {
        let mut file = json!({
            "panel_url": "https://panel.example.com/",
            "agent_id": "a1",
            "token": "secret",
            "pve_token": "orris@pve!agent=x",
        });
        change(&mut file);
        Config::parse(&file.to_string(), Path::new("/opt/Orris"))
    }

    #[test]
    fn what_is_left_out_has_a_default() {
        let config = parse(|_| ()).unwrap();
        assert_eq!(config.panel_url, "https://panel.example.com");
        assert_eq!(config.pve_url, "https://127.0.0.1:8006");
        assert_eq!(config.pve_ca, None);
        assert_eq!(config.state_dir, Path::new("/opt/Orris/state"));
        assert_eq!(config.report_every, Duration::from_secs(30));
        assert_eq!(config.parallel_jobs, 4);
    }

    #[test]
    fn the_certificate_is_looked_for_next_to_the_file() {
        let ca = |file: &str| parse(|f| f["pve_ca_file"] = json!(file)).unwrap().pve_ca;
        assert_eq!(
            ca("pve-ca.pem").unwrap(),
            Path::new("/opt/Orris/pve-ca.pem")
        );
        assert_eq!(ca("/etc/ssl/my.pem").unwrap(), Path::new("/etc/ssl/my.pem"));
        assert_eq!(
            parse(|f| f["pve_ca_file"] = Value::Null).unwrap().pve_ca,
            None
        );
    }

    #[test]
    fn mistakes_are_named() {
        let error = |name: &str, value: Value| parse(|f| f[name] = value).err().unwrap();
        assert!(error("panel_url", json!("http://panel.example.com")).contains("panel_url"));
        assert!(error("panel_url", json!("http://localhost.example.com")).contains("https"));
        assert!(error("token", json!(" ")).contains("token is empty"));
        assert!(error("paralel_jobs", json!(2)).contains("paralel_jobs"));
        assert!(parse(|f| f["pve_url"] = json!("http://localhost:8006")).is_ok());
    }
}
