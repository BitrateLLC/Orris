//! Machines that Proxmox VE starts on another node if their own one fails.
//!
//! For one in its care, Proxmox VE takes every command only as a wish and carries it out later.
//! So a machine is only in there while it runs and nobody works on it.

use reqwest::Method;
use serde_json::Value;
use thorn_idc_protocol::ErrorCode;

use super::{Guest, Run, invalid, items};
use crate::guest;
use crate::pve::{Patient, Result, fail, segment, truthy};

impl Run<'_> {
    pub(super) async fn set_ha(&self, guest: &Guest, on: bool) -> Result<()> {
        if !self.pve.ha {
            return fail(
                ErrorCode::Unsupported,
                "Orris has no right to do this; see 'orris upgrade --ha'",
            );
        }
        if on && let Some(storage) = self.own_storage(guest).await? {
            return invalid(&format!(
                "only {} can read the storage {storage}, so no other node could start the machine",
                guest.node
            ));
        }
        let tags = guest::tag_ha(&guest.config, on);
        self.configure(guest, vec![("tags", tags)]).await?;
        if !on {
            self.leave_ha(guest).await?;
        }
        Ok(())
    }

    /// A storage the machine needs that the other nodes do not have.
    async fn own_storage(&self, guest: &Guest) -> Result<Option<String>> {
        let settings = guest.config.as_object().into_iter().flatten();
        let used: Vec<&str> = settings
            .filter(|(key, value)| guest::is_volume(key, value.as_str().unwrap_or_default()))
            .filter_map(|(_, value)| Some(value.as_str()?.split_once(':')?.0))
            .collect();
        let list = self.pve.get("/cluster/resources?type=storage").await?;
        let shared =
            |name: &str| items(&list).any(|s| s["storage"] == *name && truthy(&s["shared"]));
        Ok(used.into_iter().find(|s| !shared(s)).map(str::to_string))
    }

    /// Before anything that stops, moves or replaces the machine.
    pub(super) async fn leave_ha(&self, guest: &Guest) -> Result<()> {
        if !self.pve.ha || !self.is_in_ha(guest).await? {
            return Ok(());
        }
        let path = format!(
            "/cluster/ha/resources/{}",
            segment(&sid(self.job.vmid, guest))
        );
        self.pve
            .change(Method::DELETE, &path, vec![], &Patient)
            .await
    }

    /// After any work: also one that failed may have left the machine running.
    pub(super) async fn settle_ha(&self) -> Result<()> {
        if !self.pve.ha {
            return Ok(());
        }
        let Ok(guest) = self.owned().await else {
            return Ok(()); // gone, or not finished
        };
        if !guest::wants_ha(&guest.config) {
            return Ok(());
        }
        if guest::is_suspended(&guest.config) || guest::in_rescue(&guest.config) {
            return self.leave_ha(&guest).await;
        }
        // One that is in there and off may be about to be started again.
        if !self.is_running(&guest).await? || self.is_in_ha(&guest).await? {
            return Ok(());
        }
        let params = vec![
            ("sid", sid(self.job.vmid, &guest)),
            ("state", "started".into()),
        ];
        self.pve
            .change(Method::POST, "/cluster/ha/resources", params, &Patient)
            .await
    }

    async fn is_in_ha(&self, guest: &Guest) -> Result<bool> {
        let list: Value = self.pve.get("/cluster/ha/resources").await?;
        let sid = sid(self.job.vmid, guest);
        Ok(items(&list).any(|r| r["sid"] == *sid))
    }
}

fn sid(vmid: u32, guest: &Guest) -> String {
    let kind = if guest.container { "ct" } else { "vm" };
    format!("{kind}:{vmid}")
}
