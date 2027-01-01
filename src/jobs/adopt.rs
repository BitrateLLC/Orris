//! Machines that were there before the panel, and what is left of those that are gone.

use futures_util::{StreamExt, stream};
use serde_json::Value;
use std::net::IpAddr;
use thorn_idc_protocol::{ErrorCode, FoundMachine, JobResult, Obstacle, Reply};

use super::{Run, backups, invalid, items, machine_path, not_managed};
use crate::guest::{self, Mark};
use crate::pve::{Params, Pve, Result, fail, number, truthy};
use crate::usage::traffic;

impl Run<'_> {
    /// Notes whose machine it is from now on. It goes on running as it is; what the panel wants
    /// to have otherwise comes with jobs of its own.
    pub(super) async fn adopt(&self, from: Option<&str>, username: Option<&str>) -> Result<()> {
        let Some(guest) = self.find().await? else {
            return fail(ErrorCode::NotFound, "this machine does not exist");
        };
        let mark = Mark::of(&guest.config);
        if mark.instance.as_deref() == Some(&self.job.instance) {
            return Ok(());
        }
        if mark.instance.as_deref() != from {
            return not_managed(self.job.vmid);
        }
        if mark.build.is_some() {
            return invalid("this machine was never finished");
        }
        if let Some(obstacle) = guest::obstacle(&guest.config, guest.container) {
            return invalid(&format!("the machine cannot be taken on: {obstacle:?}"));
        }
        // What it sent before is not for its new owner to pay.
        let path = format!("{}/status/current", guest.path);
        let status = self.pve.get(&path).await?;
        if let (Some(uptime), Some((rx, tx))) = (
            number(&status["uptime"]),
            traffic(&status, self.job.vmid, false),
        ) {
            self.ledger.begin(&self.job.instance, uptime as u64, rx, tx);
        }
        let disks = if guest.container {
            Vec::new()
        } else {
            guest::as_data_disks(&guest.config)
        };
        let description = guest::describe(&guest.config, &self.job.instance, None);
        let tags = serde_json::json!({ "tags": guest::retag(&guest.config, false) });
        let mut params: Params<'_> = vec![
            ("description", description),
            ("tags", guest::tag_ha(&tags, false)),
            ("onboot", "1".into()),
        ];
        params.extend(
            disks
                .iter()
                .map(|(key, drive)| (key.as_str(), drive.clone())),
        );
        let nobody = !guest.container && guest.config["ciuser"].is_null();
        params.extend(
            username
                .filter(|_| nobody)
                .map(|name| ("ciuser", name.to_string())),
        );
        self.configure(&guest, params).await
    }

    pub(super) async fn clear_backups(&self) -> Result<JobResult> {
        let there = match self.find().await {
            Ok(guest) => guest,
            // Somebody else has the id now.
            Err(err) if [ErrorCode::IdTaken, ErrorCode::NotManaged].contains(&err.code) => None,
            Err(err) => return Err(err),
        };
        if there
            .is_some_and(|g| Mark::of(&g.config).instance.as_deref() == Some(&self.job.instance))
        {
            return invalid("the machine these backups are of is still there");
        }
        let left = self.delete_all_backups().await?;
        Ok(JobResult {
            warning: (!left.is_empty()).then(|| left.join("; ")),
            ..JobResult::default()
        })
    }
}

/// All machines the agent can see.
pub async fn machines(pve: &Pve) -> Result<Reply> {
    let list = pve.get("/cluster/resources?type=vm").await?;
    let machines = items(&list).filter(|r| !truthy(&r["template"]));
    let mut machines: Vec<FoundMachine> = stream::iter(machines.cloned().collect::<Vec<_>>())
        .map(|listed| look(pve, listed))
        .buffer_unordered(8)
        .filter_map(async |found| found)
        .collect()
        .await;
    machines.sort_by_key(|m| m.vmid);
    Ok(Reply::Machines { machines })
}

async fn look(pve: &Pve, listed: Value) -> Option<FoundMachine> {
    let vmid = number(&listed["vmid"])? as u32;
    let node = listed["node"].as_str()?.to_string();
    let container = listed["type"] == "lxc";
    let running = listed["status"] == "running";
    let path = machine_path(&node, vmid, container);
    let seen = pve.get(&format!("{path}/config")).await.ok();
    let config = seen.clone().unwrap_or_default();
    let mark = Mark::of(&config);
    let mut addresses = guest::addresses(&config);
    if addresses.is_empty() && running && !container && !config["agent"].is_null() {
        addresses = asked_addresses(pve, &path).await;
    }
    let more = if container {
        Vec::new()
    } else {
        guest::further_drives(&config)
    };
    Some(FoundMachine {
        vmid,
        node,
        name: listed["name"].as_str().unwrap_or_default().to_string(),
        container,
        running,
        instance: mark.instance,
        unfinished: mark.build.is_some(),
        cores: guest::cores(&config),
        memory_mb: guest::memory_mb(&config),
        disk_gb: guest::main_disk(&config).map_or(0, |(_, gb)| gb),
        storage: guest::main_disk(&config)
            .and_then(|(key, _)| Some(config[&key].as_str()?.split_once(':')?.0.to_string())),
        more_disks_gb: more
            .iter()
            .map(|(_, drive)| guest::size_of(drive).unwrap_or(0))
            .collect(),
        bridge: guest::bridge(&config).map(str::to_string),
        vlan: guest::vlan(&config),
        addresses,
        obstacle: match seen {
            Some(config) => guest::obstacle(&config, container),
            None => Some(Obstacle::Unknown),
        },
    })
}

/// What the system itself says, if it has the guest agent.
async fn asked_addresses(pve: &Pve, path: &str) -> Vec<IpAddr> {
    let path = format!("{path}/agent/network-get-interfaces");
    let said = pve.get(&path).await.unwrap_or_default();
    let cards = items(&said["result"]).filter(|c| c["name"] != "lo");
    let addresses = cards.flat_map(|c| items(&c["ip-addresses"]));
    let parsed = addresses.filter_map(|a| a["ip-address"].as_str()?.parse().ok());
    let useful = |a: &IpAddr| match a {
        IpAddr::V4(a) => !a.is_loopback() && !a.is_link_local(),
        IpAddr::V6(a) => !a.is_loopback() && !a.is_unicast_link_local(),
    };
    // Whoever runs the system says this, so there may be any number of them.
    parsed.filter(useful).take(32).collect()
}

/// All backups that say whose they are.
pub async fn backups(pve: &Pve) -> Result<Reply> {
    let (found, unseen) = backups::list(pve, None).await?;
    let mut unseen: Vec<String> = unseen.into_iter().map(|(storage, _)| storage).collect();
    unseen.dedup();
    Ok(Reply::Backups {
        backups: found.into_iter().map(|f| f.noted()).collect(),
        unseen,
    })
}
