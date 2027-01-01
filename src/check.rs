//! `orris check`: whether the agent can do its work with these settings.

use serde_json::Value;

use crate::config::Config;
use crate::jobs::items;
use crate::pve::{Pve, Result as Answer, segment, truthy};

/// Where machines are, unless there is a pool for them.
const MACHINES: &str = "/vms";

/// Permissions by the path they are needed on. Alternatives are for different versions.
const NEEDED: [(&str, &[&str]); 4] = [
    (
        MACHINES,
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
            "VM.Config.HWType",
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
    let mut needed: Vec<(String, &[&str])> =
        NEEDED.map(|(path, names)| (path.into(), names)).into();
    if let Some(pool) = &config.pve_pool {
        needed[0].0 = format!("/pool/{pool}");
        needed.push((format!("/pool/{pool}-templates"), &["VM.Audit", "VM.Clone"]));
    }
    if config.pve_ha {
        needed.push(("/".into(), &["Sys.Console"]));
    }
    for (path, names) in &needed {
        for name in *names {
            let has = |n: &str| {
                let on = |p: &str| granted.get(p).and_then(|g| g.get(n)).is_some_and(allowed);
                on(path) || (on("/") && !path.starts_with("/pool/"))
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

    if let Some(pool) = &config.pve_pool {
        let everywhere = |name: &&&str| {
            let on = |p: &str| granted.get(p).and_then(|g| g.get(**name));
            [MACHINES, "/"].iter().any(|p| on(p).is_some_and(allowed))
        };
        let single: Vec<&str> = NEEDED[0].1.iter().flat_map(|n| n.split('|')).collect();
        if let Some(name) = single.iter().find(|n| everywhere(n)) {
            bad.push(format!(
                "{name} is granted for all machines, not only for those in the pool '{pool}'"
            ));
        }
        match pve.get("/cluster/resources?type=vm").await {
            Ok(list) => {
                let templates = items(&list).filter(|r| truthy(&r["template"])).count();
                let machines = items(&list).count() - templates;
                good.push(format!(
                    "in the pool '{pool}' it sees {machines} machines and {templates} templates"
                ));
            }
            Err(err) => bad.push(format!("cannot list the machines: {err}")),
        }
    }
    match firewall_problems(&pve).await {
        Ok(problems) if problems.is_empty() => good.push("the firewall is on".into()),
        Ok(problems) => bad.extend(problems),
        Err(err) => bad.push(format!("cannot see the firewall: {err}")),
    }
    let rights = granted.get("/").and_then(Value::as_object);
    let too_much = |r: &&&str| rights.is_some_and(|g| g.contains_key(**r));
    if let Some(right) = ["Permissions.Modify", "Sys.Modify"].iter().find(too_much) {
        good.push(format!(
            "note: the token of Proxmox VE has {right}, which Orris does not need"
        ));
    }
    if bad.is_empty() { Ok(good) } else { Err(bad) }
}

/// Why machines can use addresses of others, if they can.
pub async fn firewall_problems(pve: &Pve) -> Answer<Vec<String>> {
    let options = pve.get("/cluster/firewall/options").await?;
    if !truthy(&options["enable"]) {
        return Ok(vec![
            "the firewall of the data center is off: machines can use addresses of others".into(),
        ]);
    }
    let mut problems = Vec::new();
    if !options["ebtables"].is_null() && !truthy(&options["ebtables"]) {
        problems.push(
            "ebtables is off in the firewall of the data center: machines can claim addresses \
             of others by ARP"
                .into(),
        );
    }
    let nodes = pve.get("/nodes").await?;
    for node in items(&nodes).filter(|n| n["status"] == "online") {
        let name = node["node"].as_str().unwrap_or_default();
        let path = format!("/nodes/{}/services/pve-firewall/state", segment(name));
        match pve.get(&path).await {
            Ok(s)
                if ["inactive", "failed"]
                    .iter()
                    .any(|b| s["active-state"] == **b) =>
            {
                problems.push(format!(
                    "the service pve-firewall does not run on {name}: machines there can use \
                     addresses of others"
                ));
            }
            Ok(_) => {}
            Err(err) => tracing::debug!(node = name, %err, "cannot see the firewall of a node"),
        }
    }
    Ok(problems)
}

/// The value only says whether it also counts for everything below.
fn allowed(grant: &Value) -> bool {
    !grant.is_null()
}
