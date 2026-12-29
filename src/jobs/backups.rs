//! Backups on a storage of their own, and moving to another node.

use reqwest::Method;
use serde_json::{Value, json};
use std::time::Duration;
use thorn_idc_protocol::{Backup, ErrorCode, Step};

use super::{Guest, Run, items, suspended};
use crate::pve::{Params, Result, fail, number, segment, truthy};

/// In the notes of a backup; those without it are somebody else's.
const NOTE: &str = "thorn-instance: ";

impl Run<'_> {
    pub(super) async fn create_backup(
        &self,
        guest: &Guest,
        storage: &str,
        keep: Option<u32>,
        done_before: bool,
    ) -> Result<Vec<Backup>> {
        if !done_before {
            self.step(Step::BackingUp);
            let params = vec![
                ("vmid", self.job.vmid.to_string()),
                ("storage", storage.to_string()),
                ("mode", "snapshot".into()),
                ("compress", "zstd".into()),
                // How many to keep is for the panel to say, not for the storage.
                ("remove", "0".into()),
                ("notes-template", format!("{NOTE}{}", self.job.instance)),
            ];
            let path = format!("/nodes/{}/vzdump", segment(&guest.node));
            self.change(Method::POST, &path, params).await?;
        }
        let mut backups = self.backups(guest).await?;
        let most = keep.map_or(usize::MAX, |k| k.max(1) as usize);
        while backups.len() > most {
            self.drop_backup(guest, &backups.remove(0).id).await?;
        }
        Ok(backups)
    }

    pub(super) async fn delete_backup(&self, guest: &Guest, id: &str) -> Result<Vec<Backup>> {
        let mut backups = self.backups(guest).await?;
        if let Some(at) = backups.iter().position(|b| b.id == id) {
            self.drop_backup(guest, id).await?;
            backups.remove(at);
        }
        Ok(backups)
    }

    async fn drop_backup(&self, guest: &Guest, id: &str) -> Result<()> {
        let storage = id.split(':').next().unwrap_or_default();
        let path = format!(
            "/nodes/{}/storage/{}/content/{}",
            segment(&guest.node),
            segment(storage),
            segment(id)
        );
        self.change(Method::DELETE, &path, vec![]).await
    }

    /// Those of this instance, oldest first.
    pub(super) async fn backups(&self, guest: &Guest) -> Result<Vec<Backup>> {
        let list = self.pve.get("/cluster/resources?type=storage").await?;
        let storages = items(&list).filter(|s| {
            let kinds = s["content"].as_str().unwrap_or_default();
            s["node"] == *guest.node && kinds.split(',').any(|c| c == "backup")
        });
        let ours = format!("{NOTE}{}", self.job.instance);
        let mut backups = Vec::new();
        for storage in storages.filter_map(|s| s["storage"].as_str()) {
            let path = format!(
                "/nodes/{}/storage/{}/content?content=backup&vmid={}",
                segment(&guest.node),
                segment(storage),
                self.job.vmid
            );
            let content = match self.pve.get(&path).await {
                Ok(content) => content,
                // One storage that is down does not hide what is on the others.
                Err(err) => {
                    tracing::warn!(storage, %err, "cannot list the backups");
                    continue;
                }
            };
            let noted = |f: &&Value| {
                let notes = f["notes"].as_str().unwrap_or_default();
                notes.lines().any(|l| l.trim() == ours)
            };
            backups.extend(items(&content).filter(noted).filter_map(|f| {
                Some(Backup {
                    id: f["volid"].as_str()?.to_string(),
                    created_at: number(&f["ctime"]).unwrap_or(0.0) as i64,
                    bytes: number(&f["size"]).unwrap_or(0.0) as u64,
                })
            }));
        }
        backups.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
        Ok(backups)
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
                if crate::guest::is_suspended(&guest.config) {
                    return suspended();
                }
                if !self.backups(guest).await?.iter().any(|b| b.id == id) {
                    return fail(ErrorCode::NotFound, "this backup does not exist any more");
                }
                let running = self.is_running(guest).await?;
                let before = json!({ "config": guest.config, "running": running });
                self.journal.set_memo(&self.job.id, before.clone());
                before
            }
        };
        if !done_before {
            self.step(Step::Restoring);
            if self.is_running(guest).await? {
                // Not written down: only a restore that is through counts as done.
                let path = format!("{}/status/stop", guest.path);
                self.pve.change(Method::POST, &path, vec![], |_| {}).await?;
            }
            let mut params: Params<'_> =
                vec![("vmid", self.job.vmid.to_string()), ("force", "1".into())];
            let kind = if guest.container {
                params.push(("restore", "1".into()));
                params.push(("ostemplate", id.to_string()));
                if let Some((rootfs, _)) = guest.disk().and_then(|(_, d, _)| d.split_once(':')) {
                    params.push(("storage", rootfs.to_string()));
                }
                "lxc"
            } else {
                params.push(("archive", id.to_string()));
                "qemu"
            };
            let path = format!("/nodes/{}/{kind}", segment(&guest.node));
            let restored = self.change(Method::POST, &path, params.clone()).await;
            // Newer versions take a machine that was reinstalled since for another one. Older
            // ones do not know the option.
            match restored {
                Err(err) if ["identity", "uid"].iter().any(|w| err.message.contains(w)) => {
                    params.push(("allow-identity-mismatch", "1".into()));
                    self.change(Method::POST, &path, params).await?;
                }
                other => other?,
            }
        }
        self.bring_back(&before).await
    }

    pub(super) async fn migrate(&self, guest: &Guest, node: &str) -> Result<()> {
        if guest.node == node {
            return Ok(());
        }
        self.step(Step::Migrating);
        let mut params = vec![("target", node.to_string())];
        if self.is_running(guest).await? {
            if guest.container {
                params.push(("restart", "1".into()));
            } else {
                params.push(("online", "1".into()));
                params.push(("with-local-disks", "1".into()));
            }
        }
        self.change(Method::POST, &format!("{}/migrate", guest.path), params)
            .await?;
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
