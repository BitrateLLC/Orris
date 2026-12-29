//! Starting a machine from a disc image when its own system does not come up.

use thorn_idc_protocol::ErrorCode;

use super::{Guest, Run, suspended};
use crate::guest::{self, Rescue};
use crate::pve::{Result, fail};

impl Run<'_> {
    pub(super) async fn start_rescue(&self, guest: &Guest, iso: &str) -> Result<()> {
        if guest.container {
            return fail(ErrorCode::Unsupported, "containers have no rescue system");
        }
        if guest::is_suspended(&guest.config) {
            return suspended();
        }
        let sane = |c: char| c.is_ascii_alphanumeric() || "-_.:/+".contains(c);
        if !iso.contains(":iso/") || iso.contains("..") || !iso.chars().all(sane) {
            return fail(ErrorCode::Invalid, "this is no disc image");
        }
        if Rescue::of(&guest.config).is_none() {
            let free = |slot: &&&str| guest.config[**slot].is_null();
            let slots = ["ide0", "ide1", "ide2", "ide3", "sata0", "sata1", "sata2"];
            let Some(slot) = slots.iter().find(free) else {
                return fail(ErrorCode::Invalid, "the machine has no free drive");
            };
            let boot = guest.config["boot"].as_str().unwrap_or_default();
            let rescue = Rescue {
                slot: slot.to_string(),
                boot: boot.to_string(),
            };
            let params = vec![
                (*slot, format!("{iso},media=cdrom")),
                ("boot", format!("order={slot}")),
                ("description", rescue.note(&guest.config)),
                ("tags", guest::tag_rescue(&guest.config, true)),
            ];
            self.configure(guest, params).await?;
        }
        self.restart_cold().await
    }

    pub(super) async fn end_rescue(&self, guest: &Guest) -> Result<()> {
        let Some(rescue) = Rescue::of(&guest.config) else {
            return Ok(());
        };
        let boot = match guest::main_disk(&guest.config) {
            Some((disk, _)) if rescue.boot.is_empty() => format!("order={disk}"),
            _ => rescue.boot,
        };
        // An empty value deletes the setting.
        let params = vec![
            (rescue.slot.as_str(), String::new()),
            ("boot", boot),
            ("description", guest::without_rescue(&guest.config)),
            ("tags", guest::tag_rescue(&guest.config, false)),
        ];
        self.configure(guest, params).await?;
        self.restart_cold().await
    }

    /// Other drives only take effect on a new start.
    async fn restart_cold(&self) -> Result<()> {
        let guest = self.owned().await?;
        self.stop(&guest).await?;
        if guest::is_suspended(&guest.config) {
            return Ok(());
        }
        self.start(&guest).await
    }
}
