//! What the cluster offers and how much of it is in use.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use thorn_idc_protocol::{
    Bridge, File, Filesystem, InstanceUsage, Inventory, NodeUsage, Report, Storage, StorageUsage,
    Template,
};

use futures_util::{StreamExt, stream};

use crate::guest::{self, Mark};
use crate::jobs::{items, takes_backups};
use crate::journal::{now, set_aside, write_file};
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
    /// When the machine itself was last asked, which is ahead of the list.
    #[serde(default)]
    looked: u64,
    /// When it was last known to be off.
    #[serde(default)]
    ended: u64,
    /// It has, or had in this run, a private card, which the list counts as well.
    #[serde(default)]
    split: bool,
}

impl Traffic {
    /// Counts what the list of machines says, unless it is older than what is known. It may
    /// be `behind` by so many seconds.
    fn count_listed(&mut self, now: u64, behind: u64, uptime: u64, rx: u64, tx: u64) {
        let older = uptime <= self.uptime && rx <= self.last_rx && tx <= self.last_tx;
        // Either way round: a clock that was set back must not stop the count.
        let recent = |at: u64| now.abs_diff(at) < behind;
        if recent(self.ended) || (recent(self.looked) && older) {
            return;
        }
        self.count(uptime, rx, tx);
    }

    /// The same for an entry of the list, or for what was asked about it.
    fn count_running(&mut self, behind: u64, listed: &Value, asked: Option<&Asked>) {
        let get = |key: &str| number(&listed[key]).unwrap_or(0.0) as u64;
        let (uptime, rx, tx) = match asked {
            None => (get("uptime"), get("netin"), get("netout")),
            // It does not say, and what the list says is too much.
            Some(None) => return,
            Some(Some(counters)) => *counters,
        };
        self.count_listed(now(), behind, uptime, rx, tx);
        if asked.is_some() {
            self.looked = now();
        }
    }

    /// The next run counts from zero.
    fn end(&mut self, now: u64) {
        (self.uptime, self.last_rx, self.last_tx) = (0, 0, 0);
        self.ended = now;
    }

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
    /// What the systems say about their disks, by machine.
    filesystems: HashMap<u32, Vec<Filesystem>>,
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
    /// Held while the file is written, so that two do not write at once.
    saving: Mutex<()>,
    /// By how many seconds the list of machines may be late.
    behind: u64,
}

impl Ledger {
    pub fn open(state_dir: &Path, behind: Duration) -> std::io::Result<Self> {
        let file = state_dir.join("traffic.json");
        let traffic = match std::fs::read(&file) {
            Ok(text) => match serde_json::from_slice(&text) {
                Ok(traffic) => traffic,
                Err(err) => {
                    set_aside(&file, &err)?;
                    HashMap::new()
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(err) => return Err(err),
        };
        Ok(Self {
            file,
            saving: Mutex::default(),
            behind: behind.as_secs(),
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

    /// Counts an instance from here on, and not what its machine sent before.
    pub fn begin(&self, instance: &str, uptime: u64, rx: u64, tx: u64) {
        let traffic = Traffic {
            uptime,
            last_rx: rx,
            last_tx: tx,
            looked: now(),
            ..Traffic::default()
        };
        self.lock().traffic.insert(instance.to_string(), traffic);
        self.save();
    }

    /// What a running machine itself says it has sent and received.
    pub fn look(&self, instance: &str, uptime: u64, rx: u64, tx: u64) {
        let mut books = self.lock();
        let traffic = books.traffic.entry(instance.to_string()).or_default();
        traffic.count(uptime, rx, tx);
        traffic.looked = now();
    }

    /// Whether the list counts more of this machine than it should.
    pub fn is_split(&self, vmid: u32) -> bool {
        let books = self.lock();
        let traffic = books.owners.get(&vmid).and_then(|i| books.traffic.get(i));
        traffic.is_some_and(|t| t.split)
    }

    fn set_split(&self, vmid: u32, split: bool) {
        let mut books = self.lock();
        if let Some(instance) = books.owners.get(&vmid).cloned() {
            books.traffic.entry(instance).or_default().split = split;
        }
    }

    /// The machine is off; whatever counts next is another run.
    pub fn end(&self, instance: &str) {
        let mut books = self.lock();
        let traffic = books.traffic.entry(instance.to_string()).or_default();
        traffic.end(now());
        drop(books);
        self.save();
    }

    fn lock(&self) -> MutexGuard<'_, Books> {
        self.books.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn save(&self) {
        let _alone = self.saving.lock().unwrap_or_else(PoisonError::into_inner);
        let text = serde_json::to_vec(&self.lock().traffic).expect("plain numbers");
        if let Err(err) = write_file(&self.file, &text) {
            tracing::error!(%err, "cannot write down the traffic");
        }
    }
}

/// Uptime, received and sent, if the machine told.
type Asked = Option<(u64, u64, u64)>;

/// What a machine received and sent, by what `/status/current` says: without its private card
/// if it is `split`.
pub fn traffic(status: &Value, vmid: u32, split: bool) -> Option<(u64, u64)> {
    let card = &status["nics"][format!("tap{vmid}i1")];
    let count = |key: &str| {
        let all = number(&status[key])? as u64;
        let private = number(&card[key]).filter(|_| split).unwrap_or(0.0) as u64;
        Some(all.saturating_sub(private))
    };
    Some((count("netin")?, count("netout")?))
}

/// The list of machines adds up all cards. Those with a private one are asked themselves.
async fn ask_private(pve: &Pve, ledger: &Ledger, list: &Value) -> HashMap<u32, Asked> {
    let mut split = Vec::new();
    for r in items(list).filter(|r| r["type"] == "qemu" && is_ours(r)) {
        let (Some(vmid), Some(node)) = (number(&r["vmid"]), r["node"].as_str()) else {
            continue;
        };
        let (vmid, private) = (vmid as u32, guest::is_private(r));
        if r["status"] == "running" && (private || ledger.is_split(vmid)) {
            let path = format!("/nodes/{}/qemu/{vmid}/status/current", segment(node));
            split.push((vmid, private, path));
        }
    }
    let ask = async |(vmid, private, path): (u32, bool, String)| {
        let status = pve.get(&path).await.unwrap_or_default();
        let uptime = number(&status["uptime"]).filter(|_| status["status"] == "running");
        let counters = traffic(&status, vmid, true).zip(uptime);
        if counters.is_some() {
            let there = !status["nics"][format!("tap{vmid}i1")].is_null();
            ledger.set_split(vmid, private || there);
        }
        let counters = counters.map(|((rx, tx), uptime)| (uptime as u64, rx, tx));
        (vmid, counters)
    };
    stream::iter(split)
        .map(ask)
        .buffer_unordered(8)
        .collect()
        .await
}

/// Only counts the traffic. What a machine sent since the last time is lost when it switches
/// itself off.
pub async fn count(pve: &Pve, ledger: &Ledger) -> Result<()> {
    let list = pve.get("/cluster/resources?type=vm").await?;
    let asked = ask_private(pve, ledger, &list).await;
    for r in items(&list).filter(|r| is_ours(r) && r["status"] == "running") {
        let vmid = number(&r["vmid"]).unwrap_or(0.0) as u32;
        if let Some(instance) = owner(pve, ledger, vmid, r).await {
            let mut books = ledger.lock();
            let traffic = books.traffic.entry(instance).or_default();
            traffic.count_running(ledger.behind, r, asked.get(&vmid));
        }
    }
    Ok(())
}

fn is_ours(listed: &Value) -> bool {
    !truthy(&listed["template"]) && guest::tags(listed).iter().any(|t| t == guest::TAG)
}

/// Asks the systems how full their disks are, for as long as the agent runs.
pub async fn watch_filesystems(pve: &Pve, ledger: &Ledger, every: Duration) {
    let mut tick = tokio::time::interval(every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let list = match pve.get("/cluster/resources?type=vm").await {
            Ok(list) => list,
            Err(err) => {
                tracing::debug!(%err, "cannot see which machines run");
                continue;
            }
        };
        let running = items(&list).filter(|r| {
            let unlocked = r["lock"].as_str().unwrap_or_default().is_empty();
            is_ours(r) && r["type"] == "qemu" && r["status"] == "running" && unlocked
        });
        let running: Vec<(u32, String)> = running
            .filter_map(|r| {
                let vmid = number(&r["vmid"])? as u32;
                let node = segment(r["node"].as_str()?);
                Some((vmid, format!("/nodes/{node}/qemu/{vmid}/agent/get-fsinfo")))
            })
            .collect();
        // Few at a time: a system without the guest agent takes some seconds not to answer.
        let all = stream::iter(running)
            .map(async |(vmid, path)| Some((vmid, filesystems(&pve.get(&path).await.ok()?))))
            .buffer_unordered(4)
            .filter_map(async |said| said)
            .collect()
            .await;
        ledger.lock().filesystems = all;
    }
}

/// What a system said about its disks. Whoever runs it may have made that up, so it is kept
/// within bounds.
fn filesystems(said: &Value) -> Vec<Filesystem> {
    const MOST: usize = 16;
    const LONGEST: usize = 100;
    let mut seen = Vec::new();
    let mut all: Vec<Filesystem> = Vec::new();
    for f in items(&said["result"]) {
        let text = |key: &str| f[key].as_str().unwrap_or_default();
        let (mount, kind) = (text("mountpoint"), text("type").to_ascii_lowercase());
        let size = |key: &str| number(&f[key]).filter(|n| *n >= 0.0);
        let (Some(used), Some(total)) = (size("used-bytes"), size("total-bytes")) else {
            continue;
        };
        let odd = [
            "squashfs", "iso9660", "udf", "cdfs", "tmpfs", "overlay", "vfat",
        ];
        // What is there more than once counts once.
        let device = text("name").to_string();
        if odd.contains(&kind.as_str())
            || total <= 0.0
            || mount.is_empty()
            || mount.chars().count() > LONGEST
            || mount.contains(char::is_control)
            || mount.starts_with("/boot")
            || (!device.is_empty() && seen.contains(&device))
        {
            continue;
        }
        seen.push(device);
        all.push(Filesystem {
            mount: mount.to_string(),
            used: used.min(total) as u64,
            total: total as u64,
        });
    }
    all.sort_by(|a, b| a.mount.cmp(&b.mount));
    all.truncate(MOST);
    all
}

pub async fn collect(pve: &Pve, ledger: &Ledger) -> Result<(Inventory, Report)> {
    let list = pve.get("/cluster/resources").await?;
    let asked = ask_private(pve, ledger, &list).await;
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
                ours: guest::is_our_template(r),
            }),
            "qemu" | "lxc" if is_ours(r) => {
                let vmid = count("vmid") as u32;
                let Some(instance) = owner(pve, ledger, vmid, r).await else {
                    continue;
                };
                let running = r["status"] == "running";
                let mut books = ledger.lock();
                let traffic = books.traffic.entry(instance.clone()).or_default();
                if running {
                    traffic.count_running(ledger.behind, r, asked.get(&vmid));
                }
                // One that runs all the same has to be stopped again. The list may be behind,
                // and a backup starts a machine, too, though not its system.
                let up = running
                    && r["lock"].as_str().unwrap_or_default().is_empty()
                    && now().abs_diff(traffic.ended) >= ledger.behind;
                let (rx_bytes, tx_bytes) = (traffic.rx, traffic.tx);
                let filesystems = if r["type"] == "lxc" {
                    // The node itself can tell.
                    let root = Filesystem {
                        mount: "/".into(),
                        used: count("disk") as u64,
                        total: count("maxdisk") as u64,
                    };
                    (running && root.total > 0).then(|| vec![root])
                } else {
                    books.filesystems.get(&vmid).cloned()
                };
                report.instances.push(InstanceUsage {
                    instance,
                    vmid,
                    node: name("node"),
                    running,
                    suspended: guest::is_suspended(r) && !up,
                    uptime_secs: count("uptime") as u64,
                    cpu: count("cpu"),
                    memory_used: count("mem") as u64,
                    rx_bytes,
                    tx_bytes,
                    rescue: guest::in_rescue(r),
                    filesystems: filesystems.filter(|_| running),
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

    #[test]
    fn an_old_list_counts_nothing_twice() {
        let mut t = Traffic::default();
        t.count_listed(1000, 60, 100, 500, 50);
        // The machine is asked itself just before it stops.
        t.count(120, 900, 90);
        t.looked = 1020;
        t.count_listed(1021, 60, 115, 800, 80);
        assert_eq!((t.rx, t.tx), (900, 90));
        t.end(1022);
        t.count_listed(1025, 60, 118, 850, 85);
        assert_eq!((t.rx, t.tx), (900, 90));
        // The next run counts from its start, also if it is longer than the last.
        t.count_listed(1200, 60, 170, 2000, 100);
        assert_eq!((t.rx, t.tx), (2900, 190));
        // A stop that failed: it is still the same run.
        t.count(180, 2100, 110);
        t.looked = 1210;
        t.count_listed(1230, 60, 200, 2300, 120);
        assert_eq!((t.rx, t.tx), (3200, 210));
    }

    #[test]
    fn reads_the_books_of_older_versions() {
        let old = r#"{"uptime":1,"last_rx":2,"last_tx":3,"rx":4,"tx":5}"#;
        let traffic: Traffic = serde_json::from_str(old).unwrap();
        assert_eq!((traffic.rx, traffic.ended), (4, 0));
    }
}
