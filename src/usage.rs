//! What the cluster offers and how much of it is in use.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use thorn_idc_protocol::{
    Bridge, File, InstanceUsage, Inventory, NodeUsage, Report, Storage, StorageUsage, Template,
};

use crate::guest::{self, Mark};
use crate::jobs::{items, takes_backups};
use crate::journal::write_file;
use crate::pve::{Pve, Result, number, segment, truthy};

/// Files on storages change rarely, and listing them takes a while.
const FILES_FRESH: Duration = Duration::from_secs(300);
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
    files: Option<(Instant, Files)>,
}

/// What only a closer look tells.
#[derive(Clone, Default)]
struct Files {
    isos: Vec<File>,
    container_templates: Vec<File>,
    /// Where the disks of the templates are, by machine.
    template_storages: HashMap<u32, String>,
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
        Ok(Self {
            file,
            books: Mutex::new(Books {
                traffic,
                ..Books::default()
            }),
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
        if r["type"] == "storage" && takes_backups(r) {
            inventory.backup_storages.push(Storage {
                name: name("storage"),
                node: name("node"),
                kind: name("plugintype"),
                shared: truthy(&r["shared"]),
            });
        }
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
            "storage"
                if name("content")
                    .split(',')
                    .any(|c| c == "images" || c == "rootdir") =>
            {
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
            "storage" => {}
            "qemu" if truthy(&r["template"]) => inventory.templates.push(Template {
                name: name("name"),
                node: name("node"),
                vmid: count("vmid") as u32,
                disk_gb: (count("maxdisk") / GIB).ceil() as u32,
                storage: None,
            }),
            "qemu" | "lxc" if guest::tags(r).iter().any(|t| t == guest::TAG) => {
                let vmid = count("vmid") as u32;
                let Some(instance) = owner(pve, ledger, vmid, r).await else {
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
                    rescue: guest::in_rescue(r),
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
    let files = files(pve, ledger, &all, &inventory.templates).await;
    for template in &mut inventory.templates {
        template.storage = files.template_storages.get(&template.vmid).cloned();
        template.storage = template.storage.take().filter(|s| !s.is_empty());
    }
    inventory.isos = files.isos;
    inventory.container_templates = files.container_templates;
    // Proxmox VE lists things in no particular order; only real changes should count.
    let by = |a: &str, b: &str| (a.to_string(), b.to_string());
    inventory.templates.sort_by_key(|t| by(&t.node, &t.name));
    inventory.storages.sort_by_key(|s| by(&s.node, &s.name));
    inventory.bridges.sort_by_key(|b| by(&b.node, &b.name));
    let backups = &mut inventory.backup_storages;
    backups.sort_by_key(|s| by(&s.node, &s.name));
    Ok((inventory, report))
}

async fn files(pve: &Pve, ledger: &Ledger, all: &[&Value], templates: &[Template]) -> Files {
    if let Some((at, files)) = &ledger.lock().files {
        let known = |t: &Template| files.template_storages.contains_key(&t.vmid);
        if at.elapsed() < FILES_FRESH && templates.iter().all(known) {
            return files.clone();
        }
    }
    let mut files = Files::default();
    let mut seen = Vec::new();
    for r in all.iter().filter(|r| r["type"] == "storage") {
        let (Some(storage), Some(node)) = (r["storage"].as_str(), r["node"].as_str()) else {
            continue;
        };
        let shared = truthy(&r["shared"]);
        if r["status"] == "unknown" || (shared && seen.contains(&storage)) {
            continue;
        }
        let holds = |kind: &str| {
            let kinds = r["content"].as_str().unwrap_or_default();
            kinds.split(',').any(|c| c == kind)
        };
        for (kind, into) in [
            ("iso", &mut files.isos),
            ("vztmpl", &mut files.container_templates),
        ] {
            if !holds(kind) {
                continue;
            }
            seen.push(storage);
            let path = format!(
                "/nodes/{}/storage/{}/content?content={kind}",
                segment(node),
                segment(storage)
            );
            match pve.get(&path).await {
                Ok(list) => into.extend(items(&list).filter_map(|f| {
                    Some(File {
                        id: f["volid"].as_str()?.to_string(),
                        node: node.to_string(),
                        shared,
                    })
                })),
                Err(err) => tracing::warn!(storage, node, %err, "cannot list the files"),
            }
        }
    }
    files
        .isos
        .sort_by(|a, b| (&a.id, &a.node).cmp(&(&b.id, &b.node)));
    let templates_by_id = &mut files.container_templates;
    templates_by_id.sort_by(|a, b| (&a.id, &a.node).cmp(&(&b.id, &b.node)));
    for t in templates {
        let path = format!("/nodes/{}/qemu/{}/config", segment(&t.node), t.vmid);
        let storage = pve.get(&path).await.ok().and_then(|config| {
            let (disk, _) = guest::main_disk(&config)?;
            Some(config[&disk].as_str()?.split_once(':')?.0.to_string())
        });
        files
            .template_storages
            .insert(t.vmid, storage.unwrap_or_default());
    }
    ledger.lock().files = Some((Instant::now(), files.clone()));
    files
}

async fn owner(pve: &Pve, ledger: &Ledger, vmid: u32, listed: &Value) -> Option<String> {
    if let Some(known) = ledger.lock().owners.get(&vmid) {
        return Some(known.clone());
    }
    let node = listed["node"].as_str().unwrap_or_default();
    let kind = listed["type"].as_str().unwrap_or("qemu");
    let path = format!("/nodes/{}/{kind}/{vmid}/config", segment(node));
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
