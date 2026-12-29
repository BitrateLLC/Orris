//! `orris check`: whether the agent can do its work with these settings.

use serde_json::Value;

use crate::config::Config;
use crate::pve::{Pve, truthy};

/// Permissions by the path they are needed on. Alternatives are for different versions.
const NEEDED: [(&str, &[&str]); 4] = [
    (
        "/vms",
        &[
            "VM.Allocate",
            "VM.Audit",
            "VM.Backup",
            "VM.Clone",
            "VM.Console",
            "VM.Config.CDROM",
            "VM.Config.CPU",
            "VM.Config.Cloudinit",
            "VM.Config.Disk",
            "VM.Config.Memory",
            "VM.Config.Network",
            "VM.Config.Options",
            "VM.Migrate",
            "VM.PowerMgmt",
            "VM.Snapshot",
            "VM.GuestAgent.Unrestricted|VM.Monitor",
        ],
    ),
    ("/storage", &["Datastore.AllocateSpace", "Datastore.Audit"]),
    ("/", &["Sys.Audit"]),
    ("/sdn", &["SDN.Use"]),
];

/// What works, and what is wrong.
pub async fn check(config: &Config) -> Result<Vec<String>, Vec<String>> {
    let one = |e: String| vec![e];
    let pve = Pve::new(config).map_err(one)?;
    let version = pve.get("/version").await.map_err(|e| one(e.to_string()))?;
    let version = version["version"].as_str().unwrap_or("?");
    let mut good = vec![format!("Proxmox VE {version} at {}", config.pve_url)];
    let mut bad = Vec::new();

    let granted = pve.get("/access/permissions").await;
    let granted = granted.map_err(|e| one(e.to_string()))?;
    for (path, names) in NEEDED {
        for name in names {
            let has = |n: &str| {
                let on = |p: &str| granted.get(p).and_then(|g| g.get(n)).is_some_and(allowed);
                on(path) || on("/")
            };
            if !name.split('|').any(has) {
                bad.push(format!(
                    "no permission {} on {path}",
                    name.replace('|', " or ")
                ));
            }
        }
    }
    if bad.is_empty() {
        good.push("all permissions are there".into());
    }

    match pve.get("/cluster/firewall/options").await {
        Ok(f) if truthy(&f["enable"]) => good.push("the firewall is on".into()),
        Ok(_) => bad.push(
            "the firewall of the data center is off: machines can use addresses of others".into(),
        ),
        Err(err) => bad.push(format!("cannot see the firewall: {err}")),
    }
    if bad.is_empty() { Ok(good) } else { Err(bad) }
}

/// The value only says whether it also counts for everything below.
fn allowed(grant: &Value) -> bool {
    !grant.is_null()
}
