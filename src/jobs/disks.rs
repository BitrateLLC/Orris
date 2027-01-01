//! Data disks: further disks a customer pays for. They outlive the system: a reinstall changes
//! the main disk around them, and neither a backup nor its restore touches them.

use reqwest::Method;
use serde_json::{Value, json};
use thorn_idc_protocol::{CreateSpec, DataDisk, ErrorCode, Step};

use super::{Guest, Run, Template, invalid, items, machine_path};
use crate::guest::{self, Mark};
use crate::pve::{Params, Result, fail, number, truthy};

/// Set for each machine by what the panel says, or by Proxmox VE itself.
const NOT_OF_THE_TEMPLATE: [&str; 21] = [
    "name",
    "description",
    "tags",
    "cores",
    "sockets",
    "memory",
    "balloon",
    "agent",
    "onboot",
    "ipconfig0",
    // That of the private network, or one somebody added by hand.
    "net1",
    "ipconfig1",
    "nameserver",
    "cpulimit",
    "digest",
    "vmgenid",
    "smbios1",
    "meta",
    "template",
    "lock",
    "parent",
];

impl Run<'_> {
    pub(super) async fn create_disk(&self, guest: &Guest, disk: &DataDisk) -> Result<()> {
        check_disk(disk)?;
        if guest.container {
            return fail(ErrorCode::Unsupported, "containers have no data disks");
        }
        if guest::data_disk(&guest.config, &disk.id).is_some() {
            return Ok(());
        }
        let Some((_, main, _)) = guest.disk() else {
            return invalid("the machine has no disk to take after");
        };
        // One that waits to be deleted at the next start still has its place.
        let list = self.pve.get(&format!("{}/pending", guest.path)).await?;
        let taken: Vec<&str> = items(&list).filter_map(|i| i["key"].as_str()).collect();
        let Some(slot) = guest::free_slot(&guest.config, &taken) else {
            return invalid("the machine has no place for another disk");
        };
        let Some(drive) = guest::new_data_drive(main, disk) else {
            return invalid("the disk of the machine is on no storage");
        };
        self.configure(guest, vec![(&slot, drive)]).await
    }

    pub(super) async fn grow_data_disk(&self, guest: &Guest, disk: &DataDisk) -> Result<()> {
        check_disk(disk)?;
        let Some(now) = guest::data_disk(&guest.config, &disk.id) else {
            return fail(ErrorCode::NotFound, "this data disk does not exist");
        };
        if now.gb > disk.gb {
            return invalid(&format!(
                "the disk has {} GB and cannot shrink to {} GB",
                now.gb, disk.gb
            ));
        }
        if now.gb == disk.gb {
            return Ok(());
        }
        self.resize_drive(guest, now.key, disk.gb).await
    }

    pub(super) async fn delete_disk(&self, guest: &Guest, id: &str) -> Result<()> {
        let Some(disk) = guest::data_disk(&guest.config, id) else {
            return Ok(());
        };
        // Proxmox VE would take it from the machine and then keep it.
        if !self.snapshots(guest).await?.is_empty() {
            return invalid("a snapshot may hold this disk; delete the snapshots first");
        }
        let params = vec![("delete", disk.key), ("force", "1".into())];
        self.configure(guest, params).await
    }

    /// Hangs in again what a rollback or a restore left out, at the size it had.
    pub(super) async fn bring_back_disks(&self, guest: &Guest, before: &Value) -> Result<()> {
        for disk in guest::data_disks(before) {
            let now = guest::data_disk(&guest.config, &disk.id);
            if now.is_some_and(|now| now.gb < disk.gb) {
                self.resize_drive(guest, disk.key, disk.gb).await?;
            }
        }
        Ok(())
    }

    // ---- Reinstalling around them ----

    /// The machine of this instance, if it has data disks that a new system must not cost.
    /// One that is complete only gets a new system if that is asked for.
    pub(super) async fn with_data(&self, replace: bool) -> Result<Option<Guest>> {
        let guest = match self.find().await {
            // Whoever builds it says what is wrong with that.
            Err(err) if err.code == ErrorCode::NotManaged => None,
            found => found?,
        };
        Ok(guest.filter(|guest| {
            let mark = Mark::of(&guest.config);
            mark.instance.as_deref() == Some(&self.job.instance)
                && (replace || mark.build.is_some())
                && !guest::data_disks(&guest.config).is_empty()
        }))
    }

    /// Gives the machine a new system from the template. That is made as a machine of its own
    /// first, and takes the place of the old one once it is complete; the data disks stay where
    /// they are all the time. Starting over from anywhere in it does no harm.
    pub(super) async fn renew(
        &self,
        guest: &Guest,
        spec: &CreateSpec,
        memo: Option<Value>,
    ) -> Result<()> {
        self.wait_unlocked(guest).await?;
        let Some(guest) = self.with_data(true).await? else {
            return fail(ErrorCode::NotFound, "the machine changed meanwhile");
        };
        if guest::is_suspended(&guest.config) && Mark::of(&guest.config).build.is_none() {
            return super::suspended();
        }
        if guest::wants_ha(&guest.config) {
            self.leave_ha(&guest).await?;
        }
        // It cannot go anywhere else without its data.
        let spec = &CreateSpec {
            node: guest.node.clone(),
            ..spec.clone()
        };
        let Template::Machine { node, vmid } = self.template(spec).await? else {
            return invalid("a machine with data disks cannot become a container");
        };
        let path = format!("{}/config", machine_path(&node, vmid, false));
        check_template(&self.pve.get(&path).await?, &guest.config)?;

        self.clear_spare().await?;
        self.step(Step::Cloning);
        let mut tries = 3;
        let id = loop {
            let id = self.pve.get("/cluster/nextid").await?;
            let Some(id) = number(&id).map(|n| n as u32) else {
                return invalid("Proxmox VE has no id for the new system");
            };
            let made = self.clone_template(&node, vmid, spec, id, self.spare_name());
            match made.await {
                Ok(()) => break id,
                // Another machine was faster.
                Err(err) if tries > 1 && err.message.contains("already exists") => tries -= 1,
                Err(err) => return Err(err),
            }
        };
        let spare = machine_path(&guest.node, id, false);
        let model = self.pve.get(&format!("{spare}/config")).await?;
        if guest::main_disk(&model).is_none() {
            return fail(ErrorCode::Pve, "the new system has no disk");
        }

        self.step(Step::Configuring);
        // Written down before anything else: what is unused by the end is of no use, unless it
        // was unused before or has data on it.
        let keep = match memo {
            Some(keep) => keep,
            None => {
                let unused = guest::unused(&guest.config).map(|(_, drive)| volume(drive).into());
                let data = guest::data_disks(&guest.config).into_iter();
                let data = data.map(|d| volume(&d.drive).into());
                let keep = Value::Array(unused.chain(data).collect());
                self.journal.set_memo(&self.job.id, keep.clone());
                keep
            }
        };
        self.stop(&guest).await?;
        // From here on it is not whole until this job, or another one, is through.
        let text = json!({ "description": guest::without_rescue(&guest.config) });
        let text = guest::describe(&text, &self.job.instance, Some(&self.job.id));
        self.configure(&guest, vec![("description", text)]).await?;
        for snapshot in self.snapshots(&guest).await? {
            let name = crate::pve::segment(&snapshot.name);
            let path = format!("{}/snapshot/{name}", guest.path);
            self.change(Method::DELETE, &path, vec![]).await?;
        }

        let mut moved = Vec::new();
        for (key, drive) in guest::system_drives(&model) {
            let now = self.config(&guest).await?;
            let Some(slot) = (0..256)
                .map(|n| format!("unused{n}"))
                .find(|slot| now[slot].is_null())
            else {
                return invalid("the machine has too many unused disks");
            };
            let params = vec![
                ("disk", key.clone()),
                ("target-vmid", self.job.vmid.to_string()),
                ("target-disk", slot.clone()),
            ];
            self.change(Method::POST, &format!("{spare}/move_disk"), params)
                .await?;
            let now = self.config(&guest).await?;
            let Some(taken) = now[&slot].as_str() else {
                return fail(ErrorCode::Pve, "the new system did not arrive");
            };
            let options = drive.split_once(',').map_or("", |(_, options)| options);
            let drive = format!("{},{options}", volume(taken));
            moved.push((key, drive.trim_end_matches(',').to_string()));
        }

        let now = self.config(&guest).await?;
        let (set, gone) = changes(&now, &model, &moved);
        // By itself: there can only be one drive for cloud-init at a time.
        if !gone.is_empty() {
            self.configure(&guest, vec![("delete", gone.join(","))])
                .await?;
        }
        let mut params: Params<'_> = set.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
        params.push(("tags", guest::tag_rescue(&now, false)));
        self.configure(&guest, params).await?;

        // What was replaced is still there as unused.
        let now = self.config(&guest).await?;
        let useless: Vec<String> = guest::unused(&now)
            .filter(|(_, drive)| !items(&keep).any(|k| k == volume(drive)))
            .map(|(key, _)| key)
            .collect();
        if !useless.is_empty() {
            self.configure(&guest, vec![("delete", useless.join(","))])
                .await?;
        }
        // The old machine may have had some where the new one has none.
        self.set_limits(&spec.limits).await
    }

    /// Of the machine a new system is made as.
    fn spare_name(&self) -> String {
        format!("thorn-new-{}", self.job.vmid)
    }

    /// Deletes what is left of such a machine. Nobody ever used it.
    pub(super) async fn clear_spare(&self) -> Result<()> {
        let list = self.pve.get("/cluster/resources?type=vm").await?;
        for entry in items(&list) {
            let (Some(vmid), Some(node)) = (number(&entry["vmid"]), entry["node"].as_str()) else {
                continue;
            };
            let vmid = vmid as u32;
            if entry["name"] != *self.spare_name()
                || truthy(&entry["template"])
                || vmid == self.job.vmid
            {
                continue;
            }
            let path = machine_path(node, vmid, false);
            let config = self.pve.get(&format!("{path}/config")).await?;
            let mark = Mark::of(&config);
            let spare = Guest {
                node: node.to_string(),
                path,
                container: false,
                config,
            };
            if mark.instance.as_deref() == Some(&self.job.instance)
                && mark.build.is_some()
                && guest::data_disks(&spare.config).is_empty()
            {
                self.wait_unlocked(&spare).await?;
                self.delete(&spare).await?;
            }
        }
        Ok(())
    }

    async fn config(&self, guest: &Guest) -> Result<Value> {
        self.pve.get(&format!("{}/config", guest.path)).await
    }
}

fn volume(drive: &str) -> &str {
    drive.split(',').next().unwrap_or_default()
}

fn text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// What only root may set, so the machine cannot be given it.
fn only_for_root(key: &str, value: &Value) -> bool {
    ["args", "hookscript", "startup"].contains(&key)
        || ["hostpci", "usb", "parallel", "virtiofs"]
            .iter()
            .any(|p| key.starts_with(p))
        || (key.starts_with("serial") && value != "socket")
}

/// Before anything is changed.
fn check_template(template: &Value, now: &Value) -> Result<()> {
    for (key, value) in template.as_object().into_iter().flatten() {
        if only_for_root(key, value) && now[key] != *value {
            return invalid(&format!(
                "the template sets '{key}', which a machine with data disks cannot take over"
            ));
        }
    }
    Ok(())
}

/// What to set and what to delete so that a machine is like `model`, its data disks aside.
/// `moved` are the disks of the model as they are called now.
fn changes(
    now: &Value,
    model: &Value,
    moved: &[(String, String)],
) -> (Vec<(String, String)>, Vec<String>) {
    let own = |key: &str| NOT_OF_THE_TEMPLATE.contains(&key) || key.starts_with("unused");
    let data = guest::data_disks(now);
    let mut set: Vec<(String, String)> = moved.to_vec();
    for (key, value) in model.as_object().into_iter().flatten() {
        // A password is not shown, so it cannot be copied.
        if own(key) || key == "cipassword" || moved.iter().any(|(k, _)| k == key) {
            continue;
        }
        let value = text(value);
        if guest::is_cloud_init(key, &value) {
            let storage = value.split(':').next().unwrap_or_default();
            if !guest::is_cloud_init(key, &text(&now[key])) {
                set.push((key.clone(), format!("{storage}:cloudinit")));
            }
        } else if text(&now[key]) != value {
            set.push((key.clone(), value));
        }
    }
    let gone = now.as_object().into_iter().flatten();
    let gone = gone
        .filter(|(key, value)| {
            let hangs_on_it = *key == "scsihw" && data.iter().any(|d| d.key.starts_with("scsi"));
            let theirs = text(&model[key.as_str()]);
            let moves =
                guest::is_cloud_init(key, &text(value)) && !guest::is_cloud_init(key, &theirs);
            !own(key)
                && (model[key.as_str()].is_null() || *key == "cipassword" || moves)
                && !data.iter().any(|d| d.key == **key)
                && !hangs_on_it
                && !only_for_root(key, value)
        })
        .map(|(key, _)| key.clone())
        .collect();
    (set, gone)
}

fn check_disk(disk: &DataDisk) -> Result<()> {
    // It becomes a part of the serial number, which has room for so many.
    let fine =
        (1..=14).contains(&disk.id.len()) && disk.id.bytes().all(|b| b.is_ascii_alphanumeric());
    if !fine {
        return invalid("the id of a data disk has 1 to 14 letters and digits");
    }
    if disk.gb == 0 {
        return invalid("the data disk is too small");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_machine_takes_after_the_new_template() {
        let now = json!({
            "name": "web", "boot": "order=scsi0", "ostype": "l26", "scsihw": "virtio-scsi-pci",
            "scsi0": "lvm:vm-1-disk-0,size=20G", "ide2": "lvm:vm-1-cloudinit,media=cdrom",
            "scsi10": "lvm:vm-1-disk-1,serial=thorn-a1,size=50G", "unused0": "lvm:vm-1-disk-9",
            "sshkeys": "old", "cipassword": "*****", "args": "-by-hand", "vga": "serial0",
        });
        let model = json!({
            "name": "thorn-new-1", "boot": "order=virtio0", "ostype": "win11", "bios": "ovmf",
            "virtio0": "lvm:vm-2-disk-0,size=30G", "efidisk0": "lvm:vm-2-disk-1,size=4M",
            "sata1": "lvm:vm-2-cloudinit,media=cdrom",
        });
        let moved = [
            (
                "virtio0".to_string(),
                "lvm:vm-1-disk-2,size=30G".to_string(),
            ),
            (
                "efidisk0".to_string(),
                "lvm:vm-1-disk-3,size=4M".to_string(),
            ),
        ];
        let (mut set, mut gone) = changes(&now, &model, &moved);
        set.sort();
        gone.sort();
        let set: Vec<(&str, &str)> = set.iter().map(|(k, v)| (&**k, &**v)).collect();
        assert_eq!(
            set,
            [
                ("bios", "ovmf"),
                ("boot", "order=virtio0"),
                ("efidisk0", "lvm:vm-1-disk-3,size=4M"),
                ("ostype", "win11"),
                ("sata1", "lvm:cloudinit"),
                ("virtio0", "lvm:vm-1-disk-2,size=30G"),
            ]
        );
        // Neither the data disk nor the controller it hangs on, nor what only root can undo.
        assert_eq!(gone, ["cipassword", "ide2", "scsi0", "sshkeys", "vga"]);
        assert!(check_template(&json!({ "hostpci0": "x" }), &now).is_err());
        assert!(check_template(&json!({ "args": "-by-hand", "serial0": "socket" }), &now).is_ok());
    }
}
