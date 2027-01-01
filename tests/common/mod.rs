//! A stand-in for Proxmox VE and one for the panel.

pub mod panel;
pub mod pve;

use orris::config::Config;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
use thorn_idc_protocol::*;

/// The agent in a runtime of its own, so that dropping it is like pulling the plug.
pub struct Agent(Option<tokio::runtime::Runtime>);

impl Agent {
    pub fn start(config: &Config) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let config = config.clone();
        runtime.spawn(async move { orris::run(config).await.unwrap() });
        Self(Some(runtime))
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        // Waits until nothing writes files any more; only allowed outside of async code.
        let runtime = self.0.take().unwrap();
        let stop = move || runtime.shutdown_timeout(Duration::from_secs(5));
        std::thread::spawn(stop).join().unwrap();
    }
}

/// Options in some order.
#[allow(dead_code)]
pub fn options(setting: &serde_json::Value) -> Vec<String> {
    let text = setting.as_str().unwrap();
    let mut options: Vec<String> = text.split(',').map(str::to_string).collect();
    options.sort();
    options
}

pub struct Setup {
    pub pve: pve::FakePve,
    pub panel: panel::FakePanel,
    pub config: Config,
}

impl Setup {
    pub async fn new() -> Self {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let n = COUNT.fetch_add(1, Ordering::Relaxed);
        let name = format!("orris-{}-{n}", std::process::id());
        let state_dir = std::env::temp_dir().join(name);
        let pve = pve::FakePve::start().await;
        let panel = panel::FakePanel::start().await;
        let config = Config {
            panel_url: panel.url.clone(),
            agent_id: "agent-1".into(),
            agent_token: "panel-token".into(),
            pve_url: pve.url.clone(),
            pve_token: pve::TOKEN.into(),
            pve_ca: None,
            pve_pool: None,
            pve_ha: false,
            template_results: state_dir.join("results"),
            can_build: false,
            state_dir,
            report_every: Duration::from_millis(100),
            parallel_jobs: 4,
            poll_every: Duration::from_millis(10),
            list_behind: Duration::ZERO,
            can_upgrade: true,
        };
        Self { pve, panel, config }
    }

    pub fn state_file(&self, name: &str) -> PathBuf {
        self.config.state_dir.join(name)
    }
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.config.state_dir);
    }
}

pub fn job(id: &str, vmid: u32, action: Action) -> Job {
    Job {
        id: id.into(),
        instance: format!("instance-{vmid}"),
        vmid,
        action,
    }
}

pub fn spec() -> CreateSpec {
    CreateSpec {
        node: "pve1".into(),
        template: "debian-12".into(),
        storage: Some("local-lvm".into()),
        name: "web.example.com".into(),
        cores: 2,
        memory_mb: 2048,
        disk_gb: 20,
        network: network("192.0.2.10/24"),
        login: Login {
            username: Some("root".into()),
            password: Some(Secret("s3cret & more".into())),
            ssh_keys: vec!["ssh-ed25519 AAAA+/= me@home".into()],
        },
        limits: Limits::default(),
        firewall: Firewall::default(),
        container: false,
    }
}

pub fn network(address: &str) -> Network {
    Network {
        bridge: "vmbr0".into(),
        vlan: None,
        rate_mbps: Some(100),
        ipv4: Some(Address {
            address: address.parse().unwrap(),
            gateway: Some("192.0.2.1".parse().unwrap()),
        }),
        ipv6: None,
        extra_ips: vec![],
        nameservers: vec!["192.0.2.53".parse().unwrap()],
        private: None,
    }
}

pub fn succeeded(state: JobState) -> JobResult {
    match state {
        JobState::Succeeded { result } => result,
        other => panic!("{other:?}"),
    }
}

pub fn failed(state: JobState) -> ErrorCode {
    match state {
        JobState::Failed { error } => error.code,
        other => panic!("{other:?}"),
    }
}
