//! Backups on a storage of their own, and moving to another node.

use reqwest::Method;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::time::Duration;
use thorn_idc_protocol::{Backup, ErrorCode, FoundBackup, Step};

use super::{Guest, Run, invalid, items, settings_kept, suspended};
use crate::guest;
use crate::pve::{Params, Patient, Pve, Result, fail, number, segment, truthy};

/// A backup, and the node to ask for it.
pub(super) struct Found {
    node: String,
    shared: bool,
    instance: String,
    vmid: u32,
    /// Where the data disks in it hang, and their ids.
    data: Vec<(String, String)>,
    backup: Backup,
}

impl Found {
    pub(super) fn noted(self) -> FoundBackup {
        FoundBackup {
            instance: self.instance,
            vmid: self.vmid,
            backup: self.backup,
        }
    }
}

struct Backups {
    found: Vec<Found>,
    /// Storage and node of those that did not answer.
    unseen: Vec<(String, String)>,
}

fn plain(found: Vec<Found>) -> Vec<Backup> {
    found.into_iter().map(|f| f.backup).collect()
}

/// In the notes of a backup; those without it are somebody else's.
const NOTE: &str = "thorn-instance: ";
/// The data disks a backup holds, such as `scsi10=a1b2,scsi11=c3d4`.
const DATA_NOTE: &str = "thorn-data: ";

/// All backups with our note, or those of one machine; oldest first. And the storages with
/// their nodes that did not answer.
pub(super) async fn list(
    pve: &Pve,
    vmid: Option<u32>,
) -> Result<(Vec<Found>, Vec<(String, String)>)> {
    let list = pve.get("/cluster/resources?type=storage").await?;
    let mut found = Vec::new();
    let mut unseen = Vec::new();
    let mut seen = HashSet::new();
    for s in items(&list) {
        let kinds = s["content"].as_str().unwrap_or_default();
        let (Some(storage), Some(node)) = (s["storage"].as_str(), s["node"].as_str()) else {
            continue;
        };
        let shared = truthy(&s["shared"]);
        if !kinds.split(',').any(|c| c == "backup") || (shared && seen.contains(storage)) {
            continue;
        }
        let mut path = format!(
            "/nodes/{}/storage/{}/content?content=backup",
            segment(node),
            segment(storage)
        );
        if let Some(vmid) = vmid {
            path.push_str(&format!("&vmid={vmid}"));
        }
        let content = match pve.get(&path).await {
            Ok(content) => content,
            // One storage that is down does not hide what is on the others.
            Err(err) => {
                tracing::warn!(storage, node, %err, "cannot list the backups");
                unseen.push((storage.to_string(), node.to_string()));
                continue;
            }
        };
        if shared {
            seen.insert(storage);
        }
        found.extend(items(&content).filter_map(|f| read(f, node, shared, vmid)));
    }
    // Another node could tell.
    unseen.retain(|(storage, _)| !seen.contains(storage.as_str()));
    let age = |f: &Found| (f.backup.created_at, f.backup.id.clone());
    found.sort_by_key(age);
    Ok((found, unseen))
}

fn read(listed: &Value, node: &str, shared: bool, vmid: Option<u32>) -> Option<Found> {
    let notes = listed["notes"].as_str()?;
    let line = |prefix: &str| {
        let mut lines = notes.lines();
        lines.find_map(|l| Some(l.trim().strip_prefix(prefix)?.to_string()))
    };
    let data: Vec<(String, String)> = line(DATA_NOTE)
        .unwrap_or_default()
        .split(',')
        .filter_map(|d| d.split_once('='))
        .map(|(key, id)| (key.to_string(), id.to_string()))
        .collect();
    Some(Found {
        node: node.to_string(),
        shared,
        instance: line(NOTE)?,
        vmid: number(&listed["vmid"]).map(|n| n as u32).or(vmid)?,
        backup: Backup {
            id: listed["volid"].as_str()?.to_string(),
            created_at: number(&listed["ctime"]).unwrap_or(0.0) as i64,
            bytes: number(&listed["size"]).unwrap_or(0.0) as u64,
            data: !data.is_empty(),
        },
        data,
    })
}

impl Run<'_> {
    pub(super) async fn create_backup(
        &self,
        guest: &Guest,
        storage: &str,
        keep: Option<u32>,
        with_data: bool,
        done_before: bool,
    ) -> Result<Vec<Backup>> {
        if !done_before {
            self.step(Step::BackingUp);
            let disks = guest::data_disks(&guest.config);
            self.set_held(guest, &disks, with_data).await?;
            let mut notes = format!("{NOTE}{}", self.job.instance);
            if with_data && !disks.is_empty() {
                let disks: Vec<String> = disks
                    .iter()
                    .map(|d| format!("{}={}", d.key, d.id))
                    .collect();
                // Proxmox VE makes a new line of this.
                notes.push_str(&format!("\\n{DATA_NOTE}{}", disks.join(",")));
            }
            let params = vec![
                ("vmid", self.job.vmid.to_string()),
                ("storage", storage.to_string()),
                ("mode", "snapshot".into()),
                ("compress", "zstd".into()),
                // How many to keep is for the panel to say, not for the storage.
                ("remove", "0".into()),
                ("notes-template", notes),
            ];
            let path = format!("/nodes/{}/vzdump", segment(&guest.node));
            self.change(Method::POST, &path, params).await?;
        }
        let mut backups = self.backups().await?.found;
        let most = keep.map_or(usize::MAX, |k| k.max(1) as usize);
        while backups.len() > most {
            self.drop_backup(&backups.remove(0)).await?;
        }
        Ok(plain(backups))
    }

    /// Has the next backup hold the data disks, or leave them out.
    async fn set_held(&self, guest: &Guest, disks: &[guest::DataDrive], held: bool) -> Result<()> {
        let changed = disks.iter().filter_map(|d| {
            let drive = guest::in_backups(&d.drive, held);
            let has = d.drive.split(',').any(|o| o == "backup=0");
            (has == held).then_some((d.key.as_str(), drive))
        });
        let params: Params<'_> = changed.collect();
        if params.is_empty() {
            return Ok(());
        }
        self.configure(guest, params).await
    }

    pub(super) async fn delete_backup(&self, id: &str) -> Result<Vec<Backup>> {
        let mut backups = self.backups().await?.found;
        if let Some(at) = backups.iter().position(|b| b.backup.id == id) {
            self.drop_backup(&backups[at]).await?;
            backups.remove(at);
        }
        Ok(plain(backups))
    }

    /// Says what may be left, if anything.
    pub(super) async fn delete_all_backups(&self) -> Result<Vec<String>> {
        let backups = self.backups().await?;
        let mut left = Vec::new();
        for found in &backups.found {
            if let Err(err) = self.drop_backup(found).await {
                left.push(format!("the backup {} is left: {err}", found.backup.id));
            }
        }
        left.extend(backups.unseen.iter().map(|(storage, node)| {
            format!("cannot see whether there are backups on {storage} of {node}")
        }));
        Ok(left)
    }

    pub(super) async fn may_see_backups(&self) -> Result<bool> {
        if self.pve.pool.is_none() {
            return Ok(true);
        }
        let path = format!("/vms/{}", self.job.vmid);
        let query = format!("/access/permissions?path={}", segment(&path));
        let granted = self.pve.get(&query).await?;
        Ok(!granted[path.as_str()]["VM.Backup"].is_null())
    }

    async fn drop_backup(&self, found: &Found) -> Result<()> {
        let id = &found.backup.id;
        let storage = id.split(':').next().unwrap_or_default();
        let path = format!(
            "/nodes/{}/storage/{}/content/{}",
            segment(&found.node),
            segment(storage),
            segment(id)
        );
        self.change(Method::DELETE, &path, vec![]).await
    }

    /// Those of this instance on all nodes, oldest first: a machine that moved leaves its
    /// backups behind.
    async fn backups(&self) -> Result<Backups> {
        let (mut found, unseen) = list(self.pve, Some(self.job.vmid)).await?;
        found.retain(|f| f.instance == self.job.instance);
        Ok(Backups { found, unseen })
    }

    pub(super) async fn restore_backup(
        &self,
        guest: &Guest,
        id: &str,
        memo: Option<Value>,
        done_before: bool,
    ) -> Result<()> {
        let before = match memo {
            Some(before) => before,
            None => {
                if guest::is_suspended(&guest.config) {
                    return suspended();
                }
                let backups = self.backups().await?.found;
                let Some(found) = backups.iter().find(|f| f.backup.id == id) else {
                    return fail(ErrorCode::NotFound, "this backup does not exist any more");
                };
                if !found.shared && found.node != guest.node {
                    return fail(
                        ErrorCode::Invalid,
                        format!(
                            "this backup is on the node {0}; it can be restored once the machine \
                             is moved to {0}",
                            found.node
                        ),
                    );
                }
                // Proxmox VE deletes whatever hangs where the backup has a disk.
                let replaced = guest::data_disks(&guest.config).into_iter().find(|d| {
                    let mut held = found.data.iter();
                    held.any(|(key, id)| *key == d.key && *id != d.id)
                });
                if let Some(disk) = replaced {
                    return invalid(&format!(
                        "the backup holds a data disk that was deleted since, where the disk of \
                         {} GB is now; that one would be lost",
                        disk.gb
                    ));
                }
                let running = self.is_running(guest).await?;
                let before = json!({
                    "config": guest::with_noted_disk(&guest.config),
                    "running": running,
                    "firewall": self.whole_firewall(guest).await?,
                });
                self.journal.set_memo(&self.job.id, before.clone());
                before
            }
        };
        if !done_before {
            self.step(Step::Restoring);
            if self.is_running(guest).await? {
                // Not written down: only a restore that is through counts as done.
                let path = format!("{}/status/stop", guest.path);
                let stop = self.pve.change(Method::POST, &path, vec![], &Patient);
                self.ending(guest, stop).await?;
            }
            let mut params: Params<'_> =
                vec![("vmid", self.job.vmid.to_string()), ("force", "1".into())];
            let kind = if guest.container {
                params.push(("restore", "1".into()));
                params.push(("ostemplate", id.to_string()));
                let rootfs = before["config"]["rootfs"].as_str();
                if let Some((storage, _)) = rootfs.and_then(|d| d.split_once(':')) {
                    params.push(("storage", storage.to_string()));
                }
                "lxc"
            } else {
                params.push(("archive", id.to_string()));
                "qemu"
            };
            let path = format!("/nodes/{}/{kind}", segment(&guest.node));
            let mut restored = self.change(Method::POST, &path, params.clone()).await;
            // Newer versions take a machine that was reinstalled since for another one. Older
            // ones do not know the option.
            if let Err(err) = &restored
                && ["identity", "uid"].iter().any(|w| err.message.contains(w))
            {
                params.push(("allow-identity-mismatch", "1".into()));
                restored = self.change(Method::POST, &path, params).await;
            }
            if let Err(mut err) = restored {
                if let Err(also) = self.save_what_is_left(&before).await {
                    let more = format!("; the machine needs a look in Proxmox VE: {also}");
                    err.message.push_str(&more);
                }
                return Err(err);
            }
        }
        self.firewall_as_before(guest, &before).await?;
        self.drop_deleted_disks(&before["config"]).await?;
        self.bring_back(&before).await
    }

    /// The backup may hold data disks that were deleted since.
    async fn drop_deleted_disks(&self, before: &Value) -> Result<()> {
        let Some(guest) = self.find().await? else {
            return fail(ErrorCode::NotFound, "this machine does not exist");
        };
        let known = guest::data_disks(before);
        let gone: Vec<String> = guest::data_disks(&guest.config)
            .into_iter()
            .filter(|d| !known.iter().any(|k| k.id == d.id))
            .map(|d| d.key)
            .collect();
        if gone.is_empty() {
            return Ok(());
        }
        let params = vec![("delete", gone.join(",")), ("force", "1".into())];
        self.configure(&guest, params).await
    }

    /// A restore that fails takes the disk, and the settings with our mark in them. Without
    /// that nobody could restore, reinstall or delete the machine again.
    async fn save_what_is_left(&self, before: &Value) -> Result<()> {
        // Of a container nothing is left; a new one can be made in its place.
        let Some(guest) = self.find().await? else {
            return Ok(());
        };
        let mut config = before["config"].clone();
        if guest.disk().is_none() {
            config["description"] = guest::note_disk(&config).into();
        }
        let params = settings_kept(&config, &guest.config);
        if !params.is_empty() {
            self.configure(&guest, params).await?;
        }
        // The firewall comes first out of a backup, so it may be there all the same.
        self.firewall_as_before(&guest, before).await?;
        // One by one: those the backup holds are gone as well.
        let mut lost = Vec::new();
        for (key, drive) in guest::data_disks_kept(&config, &guest.config) {
            if let Err(err) = self.configure(&guest, vec![(key.as_str(), drive)]).await {
                lost.push(format!("the data disk {key} is lost: {err}"));
            }
        }
        if lost.is_empty() {
            Ok(())
        } else {
            fail(ErrorCode::Pve, lost.join("; "))
        }
    }

    async fn firewall_as_before(&self, guest: &Guest, before: &Value) -> Result<()> {
        // A job begun by an older version did not write it down.
        match &before["firewall"] {
            Value::Null => Ok(()),
            firewall => self.put_back_firewall(guest, firewall).await,
        }
    }

    pub(super) async fn migrate(&self, guest: &Guest, node: &str) -> Result<()> {
        if guest.node != node {
            self.move_to(guest, node).await?;
        }
        self.fit_bridge(&self.owned().await?, node).await
    }

    async fn move_to(&self, guest: &Guest, node: &str) -> Result<()> {
        self.step(Step::Migrating);
        // It could not run there with trunks if the bridge there knows no VLANs.
        if let Some(bridge) = guest::bridge(&guest.config)
            && !self.vlan_aware(node, bridge).await?
        {
            self.fit_bridge(guest, node).await?;
        }
        let mut params = vec![("target", node.to_string())];
        if self.is_running(guest).await? {
            if guest.container {
                params.push(("restart", "1".into()));
            } else {
                params.push(("online", "1".into()));
                params.push(("with-local-disks", "1".into()));
            }
        }
        let path = format!("{}/migrate", guest.path);
        let work = self.change(Method::POST, &path, params);
        if let Err(err) = self.ending(guest, work).await {
            // It stays where it is, and there the trunks may be needed.
            if let Ok(stays) = self.owned().await
                && let Err(also) = self.fit_bridge(&stays, &stays.node).await
            {
                tracing::warn!(vmid = self.job.vmid, err = %also, "its card may reach other VLANs");
            }
            return Err(err);
        }
        // The list of machines is a little behind.
        for _ in 0..30 {
            let list = self.pve.get("/cluster/resources?type=vm").await?;
            let moved = items(&list).any(|r| {
                number(&r["vmid"]) == Some(f64::from(self.job.vmid)) && r["node"] == *node
            });
            if moved {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        fail(
            ErrorCode::Timeout,
            "the machine does not show up on the other node",
        )
    }
}

/// Whether a storage can take backups; for the list of what the cluster offers.
pub fn takes_backups(storage: &Value) -> bool {
    let kinds = storage["content"].as_str().unwrap_or_default();
    kinds.split(',').any(|c| c == "backup") && !truthy(&storage["disabled"])
}
