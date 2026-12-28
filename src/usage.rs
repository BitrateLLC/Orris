//! What the cluster offers and how much of it is in use.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use thorn_idc_protocol::{
    Bridge, InstanceUsage, Inventory, NodeUsage, Report, Storage, StorageUsage, Template,
};

use crate::guest::{self, Mark};
use crate::journal::write_file;
use crate::pve::{Pve, Result, number, segment, truthy};

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

/// Traffic of one instance. Proxmox VE counts from zero whenever a machine starts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
struct Traffic {
    uptime: u64,
    last_rx: u64,
    last_tx: u64,
    rx: u64,
    tx: u64,
}

impl Traffic {
    fn count(&mut self, uptime: u64, rx: u64, tx: u64) {
        let restarted = uptime < self.uptime || rx < self.last_rx || tx < self.last_tx;
        let (from_rx, from_tx) = if restarted {
            (0, 0)
        } else {
            (self.last_rx, self.last_tx)
        };
        self.rx += rx - from_rx;
        self.tx += tx - from_tx;
        (self.uptime, self.last_rx, self.last_tx) = (uptime, rx, tx);
    }
}

#[derive(Default)]
struct Books {
    traffic: HashMap<String, Traffic>,
    /// Instances by machine, to spare reading the settings of each machine every time.
    owners: HashMap<u32, String>,
}

/// Counts traffic over restarts of machines and of the agent.
pub struct Ledger {
    file: PathBuf,
    books: Mutex<Books>,
}

impl Ledger {
    pub fn open(state_dir: &Path) -> std::io::Result<Self> {
        let file = state_dir.join("traffic.json");
        let traffic = match std::fs::read(&file) {
            Ok(text) => serde_json::from_slice(&text)?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(err) => return Err(err),
        };
        let owners = HashMap::new();
        Ok(Self {
            file,
            books: Mutex::new(Books { traffic, owners }),
        })
    }

    pub fn learn(&self, instance: &str, vmid: u32) {
        self.lock().owners.insert(vmid, instance.to_string());
    }

    pub fn forget(&self, instance: &str, vmid: u32) {
        let mut books = self.lock();
        books.owners.remove(&vmid);
        books.traffic.remove(instance);
    }

    fn lock(&self) -> MutexGuard<'_, Books> {
        self.books.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn save(&self) {
        let text = serde_json::to_vec(&self.lock().traffic).expect("plain numbers");
        if let Err(err) = write_file(&self.file, &text) {
            tracing::error!(%err, "cannot write down the traffic");
        }
    }
}

pub async fn collect(pve: &Pve, ledger: &Ledger) -> Result<(Inventory, Report)> {
    let list = pve.get("/cluster/resources").await?;
    let all: Vec<&Value> = list.as_array().into_iter().flatten().collect();
    let mut inventory = Inventory::default();
    let mut report = Report::default();

    for r in &all {
        let name = |key: &str| r[key].as_str().unwrap_or_default().to_string();
        let count = |key: &str| number(&r[key]).unwrap_or(0.0);
        match r["type"].as_str().unwrap_or_default() {
            "node" => report.nodes.push(NodeUsage {
                name: name("node"),
                online: r["status"] == "online",
                uptime_secs: count("uptime") as u64,
                cpu: count("cpu"),
                cpus: count("maxcpu") as u32,
                memory_used: count("mem") as u64,
                memory_total: count("maxmem") as u64,
            }),
            "storage" if name("content").split(',').any(|c| c == "images") => {
                inventory.storages.push(Storage {
                    name: name("storage"),
                    node: name("node"),
                    kind: name("plugintype"),
                    shared: truthy(&r["shared"]),
                });
                report.storages.push(StorageUsage {
                    name: name("storage"),
                    node: name("node"),
                    used: count("disk") as u64,
                    total: count("maxdisk") as u64,
                });
            }
            "qemu" if truthy(&r["template"]) => inventory.templates.push(Template {
                name: name("name"),
                node: name("node"),
                vmid: count("vmid") as u32,
                disk_gb: (count("maxdisk") / GIB).ceil() as u32,
            }),
            "qemu" if guest::tags(r).iter().any(|t| t == guest::TAG) => {
                let vmid = count("vmid") as u32;
                let Some(instance) = owner(pve, ledger, vmid, &name("node")).await else {
                    continue;
                };
                let running = r["status"] == "running";
                let mut books = ledger.lock();
                let traffic = books.traffic.entry(instance.clone()).or_default();
                if running {
                    traffic.count(
                        count("uptime") as u64,
                        count("netin") as u64,
                        count("netout") as u64,
                    );
                }
                report.instances.push(InstanceUsage {
                    instance,
                    vmid,
                    node: name("node"),
                    running,
                    suspended: guest::is_suspended(r),
                    uptime_secs: count("uptime") as u64,
                    cpu: count("cpu"),
                    memory_used: count("mem") as u64,
                    rx_bytes: traffic.rx,
                    tx_bytes: traffic.tx,
                });
            }
            _ => {}
        }
    }
    ledger.save();

    for node in report.nodes.iter().filter(|n| n.online) {
        let path = format!("/nodes/{}/network?type=any_bridge", segment(&node.name));
        match pve.get(&path).await {
            Ok(list) => inventory.bridges.extend(
                list.as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|b| b["iface"].as_str())
                    .map(|name| Bridge {
                        name: name.to_string(),
                        node: node.name.clone(),
                    }),
            ),
            Err(err) => tracing::warn!(node = node.name, %err, "cannot list the bridges"),
        }
    }
    // Proxmox VE lists things in no particular order; only real changes should count.
    let by = |a: &str, b: &str| (a.to_string(), b.to_string());
    inventory.templates.sort_by_key(|t| by(&t.node, &t.name));
    inventory.storages.sort_by_key(|s| by(&s.node, &s.name));
    inventory.bridges.sort_by_key(|b| by(&b.node, &b.name));
    Ok((inventory, report))
}

async fn owner(pve: &Pve, ledger: &Ledger, vmid: u32, node: &str) -> Option<String> {
    if let Some(known) = ledger.lock().owners.get(&vmid) {
        return Some(known.clone());
    }
    let path = format!("/nodes/{}/qemu/{vmid}/config", segment(node));
    let mark = Mark::of(&pve.get(&path).await.ok()?);
    // An unfinished one gets its owner when its job is done.
    let instance = mark.instance.filter(|_| mark.build.is_none())?;
    ledger.learn(&instance, vmid);
    Some(instance)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traffic_adds_up_over_restarts() {
        let mut t = Traffic::default();
        t.count(100, 1000, 10);
        t.count(130, 1500, 20);
        assert_eq!((t.rx, t.tx), (1500, 20));
        t.count(5, 200, 1); // restarted
        t.count(35, 2000, 5);
        assert_eq!((t.rx, t.tx), (3500, 25));
        t.count(700, 100, 9); // restarted long ago, and noticed by the count
        assert_eq!((t.rx, t.tx), (3600, 34));
    }
}
