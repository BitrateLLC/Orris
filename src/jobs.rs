//! Carries out jobs.
//!
//! A job may start over after the agent was interrupted anywhere in it, so every action
//! first looks at what is there and only does what is missing.

mod adopt;
mod backups;
mod compare;
mod disks;
mod firewall;
mod ha;
mod rescue;
mod templates;

pub use adopt::{backups as all_backups, machines as all_machines};
pub use backups::takes_backups;
pub use compare::compare;
pub use templates::SYSTEMS;

use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::Method;
use serde_json::{Value, json};
use std::cmp::Reverse;
use std::collections::HashSet;
use std::pin::pin;
use std::time::Duration;
use thorn_idc_protocol::{
    Action, Cidr, CreateSpec, DataDisk, ErrorCode, Job, JobError, JobResult, Limits, Machine,
    Network, PrivateCard, ResizeSpec, Secret, Snapshot, Step,
};

use crate::config::Config;
use crate::guest::{self, Mark};
use crate::journal::Journal;
use crate::pve::{Params, Pve, Result, Waiting, fail, number, segment, truthy};
use crate::usage::{Ledger, traffic};
use crate::worker::cancelled;

/// The list of addresses the firewall lets the first card send from.
const IP_FILTER: &str = "ipfilter-net0";
const PRIVATE_IP_FILTER: &str = "ipfilter-net1";
const SHUTDOWN_SECS: u32 = 60;
/// How often to ask a machine for its traffic while it is being stopped.
const LOOK_EVERY: Duration = Duration::from_secs(2);
/// Settings that a snapshot must not bring back: they belong to what the customer pays for.
const NOT_ROLLED_BACK: [&str; 15] = [
    "name",
    "hostname",
    "description",
    "tags",
    "onboot",
    "cores",
    "sockets",
    "memory",
    "swap",
    "balloon",
    "net0",
    "ipconfig0",
    "nameserver",
    "cpulimit",
    "agent",
];
/// The same for the private card, if it is one.
const PRIVATE_NOT_ROLLED_BACK: [&str; 2] = ["net1", "ipconfig1"];

/// One run of one job.
pub struct Run<'a> {
    pub config: &'a Config,
    pub pve: &'a Pve,
    pub journal: &'a Journal,
    pub ledger: &'a Ledger,
    pub job: &'a Job,
}

/// Where a machine is and what it is set to.
pub struct Guest {
    node: String,
    /// Path of the machine in the API.
    pub path: String,
    pub container: bool,
    config: Value,
}

impl Guest {
    /// The disk it starts from: its name, the setting, and its size in GiB.
    fn disk(&self) -> Option<(String, &str, u32)> {
        let (key, gb) = guest::main_disk(&self.config)?;
        let drive = self.config[&key].as_str()?;
        Some((key, drive, gb))
    }
}

/// What a new machine is made from.
enum Template {
    Machine { node: String, vmid: u32 },
    Container,
}

impl Waiting for Run<'_> {
    fn started(&self, task: &str) {
        self.journal.note_task(&self.job.id, task);
    }

    fn percent(&self, percent: u8) {
        self.journal.percent(&self.job.id, percent);
    }

    fn gave_up(&self) -> bool {
        self.journal.is_cancelled(&self.job.id)
    }
}

impl Run<'_> {
    pub async fn go(&self) -> Result<JobResult> {
        let mut outcome = self.work().await;
        if let Err(err) = self.settle_ha().await {
            tracing::warn!(vmid = self.job.vmid, %err, "the machine is not in the care of HA");
            if let Ok(result) = &mut outcome {
                let problem = format!("another node would not start this machine: {err}");
                let warning = result.warning.take();
                let all: Vec<String> = warning.into_iter().chain([problem]).collect();
                result.warning = Some(all.join("; "));
            }
        }
        outcome
    }

    async fn work(&self) -> Result<JobResult> {
        // An earlier run may have been cut off while Proxmox VE was working on something.
        let (task, memo) = self.journal.earlier(&self.job.id);
        if self.gave_up() && task.is_none() && memo.is_none() {
            return Err(cancelled());
        }
        let earlier = match &task {
            Some(task) => Some(self.pve.finish(task, self).await),
            None => None,
        };
        let done_before = matches!(earlier, Some(Ok(())));
        let broken = matches!(earlier, Some(Err(_)));
        self.step(Step::Working);

        match &self.job.action {
            Action::Create(spec) => return self.build(spec, false, memo, broken).await,
            Action::Reinstall(spec) => return self.build(spec, true, memo, broken).await,
            Action::Destroy => return self.destroy().await,
            Action::ClearBackups => return self.clear_backups().await,
            Action::BuildTemplate { system, storage } => {
                return self.build_template(system, storage).await;
            }
            Action::DeleteTemplate => return self.delete_template().await,
            Action::Adopt { from, username } => {
                self.adopt(from.as_deref(), username.as_deref()).await?;
                let guest = self.owned().await?;
                return Ok(JobResult {
                    machine: Some(self.machine(&guest).await?),
                    reboot_required: self.has_pending(&guest).await?,
                    snapshots: self.snapshots(&guest).await?,
                    ..JobResult::default()
                });
            }
            _ => {}
        }

        let guest = match (&self.job.action, &memo) {
            (Action::RestoreBackup { .. }, Some(_)) => self.half_restored().await?,
            _ => self.owned().await?,
        };
        let whole = matches!(
            self.job.action,
            Action::CreateSnapshot { .. }
                | Action::RollbackSnapshot { .. }
                | Action::CreateBackup { .. }
                | Action::RestoreBackup { .. }
                | Action::Migrate { .. }
        );
        if whole && guest::in_rescue(&guest.config) {
            return invalid("the machine runs its rescue system; end that first");
        }
        let stoppable = matches!(
            self.job.action,
            Action::CreateBackup { .. } | Action::Migrate { .. }
        );
        if stoppable && broken && self.gave_up() {
            // Where it stays, its card may have to be another one than where it was to go.
            self.fit_bridge(&guest, &guest.node).await?;
            return Err(cancelled());
        }
        // Off for whatever reason, Proxmox VE would start it in the middle of this.
        let hands_off = matches!(
            self.job.action,
            Action::Shutdown
                | Action::Stop
                | Action::Suspend
                | Action::StartRescue { .. }
                | Action::EndRescue
                | Action::RollbackSnapshot { .. }
                | Action::RestoreBackup { .. }
                | Action::Migrate { .. }
        );
        if hands_off && guest::wants_ha(&guest.config) {
            self.leave_ha(&guest).await?;
        }
        let mut result = JobResult::default();
        match &self.job.action {
            Action::Create(_)
            | Action::Reinstall(_)
            | Action::Destroy
            | Action::ClearBackups
            | Action::BuildTemplate { .. }
            | Action::DeleteTemplate
            | Action::Adopt { .. } => unreachable!(),
            Action::Start => self.start(&guest).await?,
            Action::Shutdown => self.shut_down(&guest).await?,
            Action::Stop => self.stop(&guest).await?,
            Action::Reboot | Action::Reset if done_before => {}
            Action::Reboot => self.restart(&guest, "reboot").await?,
            Action::Reset => self.restart(&guest, "reset").await?,
            Action::Suspend => {
                // Off first: the panel does not ask again for one that says it is suspended.
                if let Err(err) = self.shut_down(&guest).await {
                    tracing::warn!(vmid = self.job.vmid, %err, "does not shut down; cutting the power");
                    self.stop(&guest).await?;
                }
                self.ledger.end(&self.job.instance);
                self.set_suspended(&guest, true).await?;
            }
            Action::Unsuspend => {
                self.set_suspended(&guest, false).await?;
                self.start(&self.owned().await?).await?;
            }
            Action::Resize(spec) => self.resize(&guest, spec).await?,
            Action::SetNetwork(net) => {
                check_network(net)?;
                check_private(&guest, net)?;
                let vlan_aware = self.vlan_aware(&guest.node, &net.bridge).await?;
                let params = network_params(&guest, net, vlan_aware);
                // What a container needs for it takes effect at once, or shows as pending.
                let differs = !guest.container && guest::cloud_network_differs(&guest.config, net);
                result.reboot_required = differs && self.is_running(&guest).await?;
                // First allow the new addresses, then use them, then drop the old ones.
                self.allow_addresses(&guest, net, false).await?;
                self.configure(&guest, params).await?;
                self.allow_addresses(&guest, net, true).await?;
                self.set_private(net).await?;
            }
            Action::SetPassword { password } => {
                result.reboot_required = !self.set_password(&guest, password).await?;
            }
            Action::SetLimits(limits) => self.set_limits(limits).await?,
            Action::SetFirewall(firewall) => self.set_firewall(&guest, firewall).await?,
            Action::SetHa { on } => self.set_ha(&guest, *on).await?,
            Action::CreateBackup {
                storage,
                keep,
                data,
            } => {
                check_name("storage", storage)?;
                let backups = self.create_backup(&guest, storage, *keep, *data, done_before);
                result.backups = Some(backups.await?);
            }
            Action::RestoreBackup { id } => {
                self.restore_backup(&guest, id, memo, done_before).await?;
                result.snapshots = self.snapshots(&self.owned().await?).await?;
            }
            Action::DeleteBackup { id } => {
                result.backups = Some(self.delete_backup(id).await?);
            }
            Action::StartRescue { iso } => self.start_rescue(&guest, iso).await?,
            Action::EndRescue => self.end_rescue(&guest).await?,
            Action::CreateDisk(disk) => self.create_disk(&guest, disk).await?,
            Action::GrowDisk(disk) => self.grow_data_disk(&guest, disk).await?,
            Action::DeleteDisk { id } => self.delete_disk(&guest, id).await?,
            Action::Migrate { node } => {
                check_name("node", node)?;
                self.migrate(&guest, node).await?;
            }
            Action::ListSnapshots => result.snapshots = self.snapshots(&guest).await?,
            Action::CreateSnapshot { name, description } => {
                check_snapshot_name(name)?;
                let exists = self
                    .snapshots(&guest)
                    .await?
                    .iter()
                    .any(|s| s.name == *name);
                if exists && !done_before {
                    return fail(
                        ErrorCode::AlreadyExists,
                        format!("there already is a snapshot '{name}'"),
                    );
                }
                if !exists {
                    let mut params = vec![("snapname", name.clone())];
                    if !description.is_empty() {
                        params.push(("description", description.clone()));
                    }
                    self.change(Method::POST, &format!("{}/snapshot", guest.path), params)
                        .await?;
                }
                result.snapshots = self.snapshots(&guest).await?;
            }
            Action::RollbackSnapshot { name } => {
                self.roll_back(&guest, name, memo, done_before).await?;
            }
            Action::DeleteSnapshot { name } => {
                check_snapshot_name(name)?;
                if self
                    .snapshots(&guest)
                    .await?
                    .iter()
                    .any(|s| s.name == *name)
                {
                    let path = format!("{}/snapshot/{}", guest.path, segment(name));
                    self.change(Method::DELETE, &path, vec![]).await?;
                }
                result.snapshots = self.snapshots(&guest).await?;
            }
        }

        let guest = self.owned().await?;
        result.reboot_required |= self.has_pending(&guest).await?;
        result.machine = Some(self.machine(&guest).await?);
        Ok(result)
    }

    // ---- Create, reinstall, delete ----

    async fn build(
        &self,
        spec: &CreateSpec,
        replace: bool,
        memo: Option<Value>,
        broken: bool,
    ) -> Result<JobResult> {
        const BUILT: &str = "built";
        check_spec(spec)?;
        if memo.as_ref().is_none_or(|m| m != BUILT) {
            match self.with_data(replace).await? {
                Some(guest) => {
                    if let Err(err) = self.renew(&guest, spec, memo).await {
                        // It may take a lot of room. What stays is cleared the next time.
                        let _ = self.clear_spare().await;
                        return Err(err);
                    }
                }
                None => self.build_from_nothing(spec, replace, broken).await?,
            }
            self.step(Step::Configuring);
            self.set_up(spec).await?;
            self.journal.set_memo(&self.job.id, json!(BUILT));
        }
        let left = self.clear_spare().await.err();

        // From here on the machine is the customer's.
        let Some(guest) = self.find().await? else {
            return fail(ErrorCode::NotFound, "the new machine is gone");
        };
        if Mark::of(&guest.config).instance.as_deref() != Some(&self.job.instance) {
            return not_managed(self.job.vmid);
        }
        let description = guest::describe(&guest.config, &self.job.instance, None);
        self.configure(&guest, vec![("description", description)])
            .await?;
        self.step(Step::Starting);
        let started = self.start(&guest).await;
        let problems = [
            started
                .err()
                .map(|e| format!("created, but it does not start: {e}")),
            left.map(|e| format!("what the new system was made from is left: {e}")),
        ];
        let problems: Vec<String> = problems.into_iter().flatten().collect();
        Ok(JobResult {
            machine: Some(self.machine(&self.owned().await?).await?),
            warning: (!problems.is_empty()).then(|| problems.join("; ")),
            ..JobResult::default()
        })
    }

    async fn build_from_nothing(
        &self,
        spec: &CreateSpec,
        replace: bool,
        broken: bool,
    ) -> Result<()> {
        // Before anything is deleted: a missing template must not cost anyone their data.
        let template = self.template(spec).await?;
        let ready = match self.find().await {
            Ok(None) => false,
            Ok(Some(guest)) => self.make_room(&guest, replace, broken).await?,
            // For a new machine another id will do.
            Err(err) if err.code == ErrorCode::NotManaged && !replace => {
                return fail(ErrorCode::IdTaken, err.message);
            }
            Err(err) => return Err(err),
        };
        if ready {
            return Ok(());
        }
        self.step(Step::Cloning);
        match template {
            Template::Machine { node, vmid } => {
                let name = spec.name.clone();
                self.clone_template(&node, vmid, spec, self.job.vmid, name)
                    .await
            }
            Template::Container => self.create_container(spec).await,
        }
    }

    /// Clears the id for a new machine. True if this job already copied the template.
    async fn make_room(&self, guest: &Guest, replace: bool, broken: bool) -> Result<bool> {
        self.wait_unlocked(guest).await?;
        let config = self.pve.get(&format!("{}/config", guest.path)).await?;
        let mark = Mark::of(&config);
        if mark.instance.as_deref() != Some(&self.job.instance) {
            return fail(
                ErrorCode::IdTaken,
                format!("the id {} is taken by another machine", self.job.vmid),
            );
        }
        match mark.build {
            Some(build) if build == self.job.id && !broken => return Ok(true),
            // The rest of an attempt that failed; nobody ever used it.
            Some(_) => {}
            None if guest::is_suspended(&config) => return suspended(),
            None if replace => {}
            None => return fail(ErrorCode::AlreadyExists, "this instance already exists"),
        }
        self.delete(guest).await?;
        Ok(false)
    }

    async fn template(&self, spec: &CreateSpec) -> Result<Template> {
        if spec.container {
            return self.container_template(spec).await;
        }
        let list = self.pve.get("/cluster/resources?type=vm").await?;
        let mut found: Vec<(String, bool, u32)> = list
            .as_array()
            .into_iter()
            .flatten()
            .filter(|r| {
                truthy(&r["template"]) && r["type"] == "qemu" && r["name"] == *spec.template
            })
            .filter_map(|r| {
                let vmid = number(&r["vmid"])? as u32;
                Some((
                    r["node"].as_str()?.to_string(),
                    guest::is_our_template(r),
                    vmid,
                ))
            })
            .collect();
        // Whoever has one made wants it to be used, and of these the newest.
        found.sort_by_key(|(node, ours, vmid)| (*node != spec.node, !ours, Reverse(*vmid)));
        let Some((node, _, vmid)) = found.into_iter().next() else {
            return fail(
                ErrorCode::NotFound,
                format!("there is no template '{}'", spec.template),
            );
        };
        let path = machine_path(&node, vmid, false);
        let config = self.pve.get(&format!("{path}/config")).await?;
        if !guest::has_cloud_init(&config) {
            return fail(
                ErrorCode::Invalid,
                format!("the template '{}' has no cloud-init drive", spec.template),
            );
        }
        match guest::main_disk(&config) {
            Some((_, gb)) if gb <= spec.disk_gb => Ok(Template::Machine { node, vmid }),
            Some((_, gb)) => fail(
                ErrorCode::Invalid,
                format!("the template '{}' needs a disk of {gb} GB", spec.template),
            ),
            None => fail(
                ErrorCode::Invalid,
                format!("the template '{}' has no disk", spec.template),
            ),
        }
    }

    /// The archive must be there, on a storage this node can read.
    async fn container_template(&self, spec: &CreateSpec) -> Result<Template> {
        let storage = spec.template.split(':').next().unwrap_or_default();
        let path = format!(
            "/nodes/{}/storage/{}/content?content=vztmpl",
            segment(&spec.node),
            segment(storage)
        );
        let list = self.pve.get(&path).await?;
        if items(&list).any(|f| f["volid"] == *spec.template) {
            return Ok(Template::Container);
        }
        fail(
            ErrorCode::NotFound,
            format!("there is no template '{}' on {}", spec.template, spec.node),
        )
    }

    async fn create_container(&self, spec: &CreateSpec) -> Result<()> {
        let job = self.job;
        let storage = spec.storage.as_deref().unwrap_or_default();
        let vlan_aware = self.vlan_aware(&spec.node, &spec.network.bridge).await?;
        let nic = guest::container_nic(&Value::Null, &spec.network, vlan_aware);
        let mut params = vec![
            ("vmid", job.vmid.to_string()),
            ("ostemplate", spec.template.clone()),
            ("hostname", spec.name.clone()),
            ("cores", spec.cores.to_string()),
            ("memory", spec.memory_mb.to_string()),
            ("swap", "0".into()),
            ("rootfs", format!("{storage}:{}", spec.disk_gb)),
            ("net0", nic),
            // Customers are root in there, so that must not be root out here.
            ("unprivileged", "1".into()),
            ("features", "nesting=1".into()),
            ("onboot", "1".into()),
            ("tags", guest::retag(&Value::Null, false)),
            (
                "description",
                guest::describe(&Value::Null, &job.instance, Some(&job.id)),
            ),
        ];
        let servers = guest::cloud_network(&spec.network).swap_remove(1);
        params.extend((!servers.1.is_empty()).then_some(servers));
        if let Some(password) = &spec.login.password {
            params.push(("password", password.0.clone()));
        }
        if !spec.login.ssh_keys.is_empty() {
            params.push(("ssh-public-keys", spec.login.ssh_keys.join("\n")));
        }
        params.extend(self.pve.pool.clone().map(|pool| ("pool", pool)));
        let path = format!("/nodes/{}/lxc", segment(&spec.node));
        self.change(Method::POST, &path, params).await
    }

    /// Makes a machine `id` like the template `vmid` of this node, on the node of `spec`.
    async fn clone_template(
        &self,
        node: &str,
        vmid: u32,
        spec: &CreateSpec,
        id: u32,
        name: String,
    ) -> Result<()> {
        let job = self.job;
        let mut params = vec![
            ("newid", id.to_string()),
            ("name", name),
            ("full", "1".into()),
            // On the machine from its first moment, so that it can always be told apart.
            (
                "description",
                guest::describe(&Value::Null, &job.instance, Some(&job.id)),
            ),
        ];
        if node != spec.node {
            params.push(("target", spec.node.clone()));
        }
        if let Some(storage) = &spec.storage {
            params.push(("storage", storage.clone()));
        }
        params.extend(self.pve.pool.clone().map(|pool| ("pool", pool)));
        let path = format!("{}/clone", machine_path(node, vmid, false));
        self.change(Method::POST, &path, params).await
    }

    async fn set_up(&self, spec: &CreateSpec) -> Result<()> {
        let Some(guest) = self.find().await? else {
            return fail(ErrorCode::NotFound, "the copied machine is gone");
        };
        if !guest.container {
            self.set_up_machine(&guest, spec).await?;
        }
        if spec.limits != Limits::default() {
            self.set_limits(&spec.limits).await?;
        }
        self.allow_addresses(&guest, &spec.network, true).await?;
        self.set_private(&spec.network).await?;
        self.set_firewall(&guest, &spec.firewall).await
    }

    async fn set_up_machine(&self, guest: &Guest, spec: &CreateSpec) -> Result<()> {
        let vlan_aware = self.vlan_aware(&guest.node, &spec.network.bridge).await?;
        // The panel says anew whether another node is to start it.
        let tags = json!({ "tags": guest::retag(&guest.config, false) });
        let mut params = vec![
            ("name", spec.name.clone()),
            ("sockets", "1".into()),
            ("cores", spec.cores.to_string()),
            ("memory", spec.memory_mb.to_string()),
            ("balloon", "0".into()),
            ("agent", "enabled=1".into()),
            ("onboot", "1".into()),
            ("tags", guest::tag_ha(&tags, false)),
            ("net0", guest::nic(&guest.config, &spec.network, vlan_aware)),
        ];
        params.extend(guest::cloud_network(&spec.network));
        if let Some(user) = &spec.login.username {
            params.push(("ciuser", user.clone()));
        }
        if let Some(password) = &spec.login.password {
            params.push(("cipassword", password.0.clone()));
        }
        if !spec.login.ssh_keys.is_empty() {
            // Proxmox VE wants the value itself encoded as well.
            let keys = spec.login.ssh_keys.join("\n");
            let keys = utf8_percent_encode(&keys, NON_ALPHANUMERIC).to_string();
            params.push(("sshkeys", keys));
        }
        self.configure(guest, params).await?;
        self.grow_disk(guest, spec.disk_gb).await
    }

    async fn destroy(&self) -> Result<JobResult> {
        let guest = self.find().await?;
        if let Some(guest) = &guest {
            if Mark::of(&guest.config).instance.as_deref() != Some(&self.job.instance) {
                return not_managed(self.job.vmid);
            }
            self.wait_unlocked(guest).await?;
        }
        // Afterwards nobody has a right to them.
        let mut left = self.delete_all_backups().await?;
        // The right to its backups goes with the machine, and then they are not even listed.
        if guest.is_none() && !self.may_see_backups().await? {
            left.push("cannot see whether there still are backups of this machine".into());
        }
        if let Some(guest) = &guest {
            self.delete(guest).await?;
        }
        if let Err(err) = self.clear_spare().await {
            left.push(format!("what a new system was made from is left: {err}"));
        }
        Ok(JobResult {
            warning: (!left.is_empty()).then(|| left.join("; ")),
            ..JobResult::default()
        })
    }

    async fn delete(&self, guest: &Guest) -> Result<()> {
        self.step(Step::Deleting);
        if guest::wants_ha(&guest.config) {
            self.leave_ha(guest).await?;
        }
        self.stop(guest).await?;
        let params = vec![
            ("purge", "1".into()),
            ("destroy-unreferenced-disks", "1".into()),
        ];
        self.change(Method::DELETE, &guest.path, params).await
    }

    // ---- Power ----

    async fn start(&self, guest: &Guest) -> Result<()> {
        if guest::is_suspended(&guest.config) {
            return suspended();
        }
        if self.is_running(guest).await? {
            return Ok(());
        }
        self.ledger.end(&self.job.instance);
        self.fit_bridge(guest, &guest.node).await?;
        self.power(guest, "start", vec![]).await
    }

    async fn shut_down(&self, guest: &Guest) -> Result<()> {
        if !self.is_running(guest).await? {
            return Ok(());
        }
        let params = vec![
            ("timeout", SHUTDOWN_SECS.to_string()),
            ("forceStop", "1".into()),
        ];
        self.power(guest, "shutdown", params).await
    }

    async fn stop(&self, guest: &Guest) -> Result<()> {
        if !self.is_running(guest).await? {
            return Ok(());
        }
        self.power(guest, "stop", vec![]).await
    }

    async fn restart(&self, guest: &Guest, how: &'static str) -> Result<()> {
        if guest::is_suspended(&guest.config) || !self.is_running(guest).await? {
            return self.start(guest).await;
        }
        if guest.container && how == "reset" {
            self.stop(guest).await?;
            return self.start(guest).await;
        }
        self.fit_bridge(guest, &guest.node).await?;
        self.power(guest, how, vec![]).await
    }

    async fn power(&self, guest: &Guest, what: &str, params: Params<'_>) -> Result<()> {
        if guest::wants_ha(&guest.config) {
            self.leave_ha(guest).await?;
        }
        let path = format!("{}/status/{what}", guest.path);
        let work = self.change(Method::POST, &path, params);
        if ["start", "reset"].contains(&what) {
            work.await
        } else {
            self.ending(guest, work).await
        }
    }

    /// Does what ends this run of a machine. Its counters go with it, so they are read until
    /// then: else whoever stops a machine often enough pays for little of its traffic.
    async fn ending(&self, guest: &Guest, work: impl Future<Output = Result<()>>) -> Result<()> {
        let mut work = pin!(work);
        // Nothing of the work has begun yet: that takes the first poll.
        let mut uptime = self.count_traffic(guest, 0).await;
        loop {
            tokio::select! {
                _ = tokio::time::sleep(LOOK_EVERY) => {
                    uptime = self.count_traffic(guest, uptime).await;
                }
                done = &mut work => {
                    if done.is_ok() {
                        self.ledger.end(&self.job.instance);
                    }
                    return done;
                }
            }
        }
    }

    /// `seen` is the uptime at the last look, and the answer that of this one. With a lower one
    /// the next run has begun, which counts later.
    async fn count_traffic(&self, guest: &Guest, seen: u64) -> u64 {
        let path = format!("{}/status/current", guest.path);
        let status = self.pve.get(&path).await.unwrap_or_default();
        let uptime = number(&status["uptime"]).map(|n| n as u64);
        let split = guest::is_private(&guest.config) || self.ledger.is_split(self.job.vmid);
        match (uptime, traffic(&status, self.job.vmid, split)) {
            (Some(uptime), Some((rx, tx))) if status["status"] == "running" && uptime >= seen => {
                self.ledger.look(&self.job.instance, uptime, rx, tx);
                uptime
            }
            _ => seen,
        }
    }

    async fn is_running(&self, guest: &Guest) -> Result<bool> {
        let status = self
            .pve
            .get(&format!("{}/status/current", guest.path))
            .await?;
        Ok(status["status"] == "running")
    }

    async fn set_suspended(&self, guest: &Guest, suspended: bool) -> Result<()> {
        let params = vec![
            ("tags", guest::retag(&guest.config, suspended)),
            // Else the machine would come back with the next restart of the host.
            ("onboot", if suspended { "0" } else { "1" }.into()),
        ];
        self.configure(guest, params).await
    }

    // ---- Settings ----

    /// Whether a bridge of this node tells VLANs apart.
    async fn vlan_aware(&self, node: &str, bridge: &str) -> Result<bool> {
        vlan_aware(self.pve, node, bridge).await
    }

    /// Makes the card fit for its bridge on this node; machines of older versions, and those
    /// that move, may not be.
    async fn fit_bridge(&self, guest: &Guest, node: &str) -> Result<()> {
        let nic = guest.config["net0"].as_str().unwrap_or_default();
        let Some(bridge) = guest::bridge(&guest.config) else {
            return Ok(());
        };
        match guest::fit_bridge(nic, self.vlan_aware(node, bridge).await?) {
            Some(nic) => self.configure(guest, vec![("net0", nic)]).await,
            None => Ok(()),
        }
    }

    async fn resize(&self, guest: &Guest, spec: &ResizeSpec) -> Result<()> {
        if spec.cores == Some(0) || spec.memory_mb.is_some_and(|m| m < 16) {
            return fail(ErrorCode::Invalid, "too few cores or too little memory");
        }
        // Checked first, so that a disk that cannot shrink does not leave half a change.
        if let Some(gb) = spec.disk_gb {
            self.disk_to_grow(guest, gb)?;
        }
        let mut params = Params::new();
        if let Some(cores) = spec.cores {
            params.push(("cores", cores.to_string()));
            params.extend((!guest.container).then(|| ("sockets", "1".into())));
        }
        if let Some(memory) = spec.memory_mb {
            params.push(("memory", memory.to_string()));
        }
        if !params.is_empty() {
            self.configure(guest, params).await?;
        }
        if let Some(gb) = spec.disk_gb {
            self.grow_disk(guest, gb).await?;
        }
        Ok(())
    }

    /// The disk that has to grow to reach this size, if it has not already.
    fn disk_to_grow(&self, guest: &Guest, gb: u32) -> Result<Option<String>> {
        match guest::main_disk(&guest.config) {
            Some((_, now)) if now == gb => Ok(None),
            Some((disk, now)) if now < gb => Ok(Some(disk)),
            Some((_, now)) => fail(
                ErrorCode::Invalid,
                format!("the disk has {now} GB and cannot shrink to {gb} GB"),
            ),
            None => fail(ErrorCode::Invalid, "the machine has no disk"),
        }
    }

    async fn grow_disk(&self, guest: &Guest, gb: u32) -> Result<()> {
        let Some(disk) = self.disk_to_grow(guest, gb)? else {
            return Ok(());
        };
        self.resize_drive(guest, disk, gb).await
    }

    async fn resize_drive(&self, guest: &Guest, drive: String, gb: u32) -> Result<()> {
        let params = vec![("disk", drive), ("size", format!("{gb}G"))];
        self.change(Method::PUT, &format!("{}/resize", guest.path), params)
            .await
    }

    /// True if the new password works at once, false if only after the next start.
    async fn set_password(&self, guest: &Guest, password: &Secret) -> Result<bool> {
        if guest.container {
            return fail(
                ErrorCode::Unsupported,
                "Proxmox VE cannot change the password of a container",
            );
        }
        self.configure(guest, vec![("cipassword", password.0.clone())])
            .await?;
        if !self.is_running(guest).await? {
            return Ok(true); // cloud-init sets it when the machine starts
        }
        let Some(user) = guest.config["ciuser"].as_str() else {
            return Ok(false);
        };
        let params = vec![
            ("username", user.to_string()),
            ("password", password.0.clone()),
        ];
        let path = format!("{}/agent/set-user-password", guest.path);
        match self.pve.call(Method::POST, &path, params).await {
            Ok(_) => Ok(true),
            Err(err) => {
                tracing::info!(vmid = self.job.vmid, %err, "no guest agent; the password waits for a restart");
                Ok(false)
            }
        }
    }

    /// Lets the machine send from its own addresses only.
    async fn allow_addresses(&self, guest: &Guest, net: &Network, only: bool) -> Result<()> {
        let config = self.pve.get(&format!("{}/config", guest.path)).await?;
        let wanted = own_addresses(&config, net);
        self.fill_set(guest, IP_FILTER, &wanted, only).await?;
        let options = vec![
            ("enable", "1".into()),
            ("ipfilter", "1".into()),
            ("macfilter", "1".into()),
        ];
        self.change(
            Method::PUT,
            &format!("{}/firewall/options", guest.path),
            options,
        )
        .await
    }

    /// Puts these addresses into a set, and takes out the others if there are to be `only` these.
    async fn fill_set(
        &self,
        guest: &Guest,
        name: &str,
        wanted: &HashSet<Cidr>,
        only: bool,
    ) -> Result<()> {
        let sets = format!("{}/firewall/ipset", guest.path);
        let set = format!("{sets}/{name}");
        let existing = self.pve.get(&sets).await?;
        if !items(&existing).any(|s| s["name"] == *name) {
            self.change(Method::POST, &sets, vec![("name", name.into())])
                .await?;
        }
        let listed = self.pve.get(&set).await?;
        let listed: Vec<(&str, Option<Cidr>)> = items(&listed)
            .filter_map(|e| e["cidr"].as_str())
            .map(|text| (text, text.parse().ok()))
            .collect();
        for cidr in wanted {
            if !listed.iter().any(|(_, c)| c.as_ref() == Some(cidr)) {
                let text = if cidr.is_host() {
                    cidr.addr.to_string()
                } else {
                    cidr.to_string()
                };
                self.change(Method::POST, &set, vec![("cidr", text)])
                    .await?;
            }
        }
        if only {
            for (text, cidr) in &listed {
                if !cidr.is_some_and(|c| wanted.contains(&c)) {
                    let path = format!("{set}/{}", segment(text));
                    self.change(Method::DELETE, &path, vec![]).await?;
                }
            }
        }
        Ok(())
    }

    /// Gives a machine the card for the private network of its owner, or takes it away.
    async fn set_private(&self, net: &Network) -> Result<()> {
        let guest = self.owned_or_new().await?;
        check_private(&guest, net)?;
        let Some(card) = &net.private else {
            if !guest::is_private(&guest.config) {
                return Ok(());
            }
            // A running system may hold on to the card until its next start, but not to the
            // network: that may soon be one of somebody else.
            if let Some(nic) = guest.config["net1"].as_str() {
                self.configure(&guest, vec![("net1", guest::unplugged(nic))])
                    .await?;
            }
            let gone = vec![("net1", String::new()), ("ipconfig1", String::new())];
            self.configure_private(&guest, gone).await?;
            let tags = guest::tag_private(&guest.config, false);
            return self.configure(&guest, vec![("tags", tags)]).await;
        };
        let own = HashSet::from([Cidr::host(card.address.addr)]);
        self.fill_set(&guest, PRIVATE_IP_FILTER, &own, false)
            .await?;
        let params = vec![
            ("tags", guest::tag_private(&guest.config, true)),
            ("net1", guest::private_nic(&guest.config, card)),
            guest::cloud_private(card),
        ];
        self.configure_private(&guest, params).await?;
        self.fill_set(&guest, PRIVATE_IP_FILTER, &own, true).await
    }

    /// Proxmox VE calls it an error if a running system does not take or let go of a card. It
    /// is written down all the same, and done at the next start.
    async fn configure_private(&self, guest: &Guest, params: Params<'_>) -> Result<()> {
        let wanted = params
            .iter()
            .any(|(key, value)| *key == "net1" && !value.is_empty());
        let Err(err) = self.configure(guest, params).await else {
            return Ok(());
        };
        let now = self.owned_or_new().await?;
        if self.is_running(&now).await? && now.config["net1"].is_string() == wanted {
            tracing::info!(vmid = self.job.vmid, %err, "the private card waits for a restart");
            return Ok(());
        }
        Err(err)
    }

    // ---- Snapshots ----

    async fn snapshots(&self, guest: &Guest) -> Result<Vec<Snapshot>> {
        let list = self.pve.get(&format!("{}/snapshot", guest.path)).await?;
        Ok(items(&list)
            // "current" stands for the machine as it is now.
            .filter(|s| s["name"] != "current")
            .filter_map(|s| {
                Some(Snapshot {
                    name: s["name"].as_str()?.to_string(),
                    description: s["description"].as_str().unwrap_or_default().trim().into(),
                    created_at: number(&s["snaptime"]).unwrap_or(0.0) as i64,
                })
            })
            .collect())
    }

    async fn roll_back(
        &self,
        guest: &Guest,
        name: &str,
        memo: Option<Value>,
        done_before: bool,
    ) -> Result<()> {
        check_snapshot_name(name)?;
        let before = match memo {
            Some(before) => before,
            None => {
                if guest::is_suspended(&guest.config) {
                    return suspended();
                }
                let running = self.is_running(guest).await?;
                let before = json!({ "config": guest.config, "running": running });
                self.journal.set_memo(&self.job.id, before.clone());
                before
            }
        };
        if !done_before {
            self.leave_ha(guest).await?;
            let path = format!("{}/snapshot/{}/rollback", guest.path, segment(name));
            let work = self.change(Method::POST, &path, vec![]);
            self.ending(guest, work).await?;
        }
        self.bring_back(&before).await
    }

    /// A snapshot or backup also holds the settings of its time: keep the size, addresses and
    /// owner. Then goes on running if it did.
    async fn bring_back(&self, before: &Value) -> Result<()> {
        let Some(guest) = self.find().await? else {
            return fail(ErrorCode::NotFound, "this machine does not exist");
        };
        let after = &guest.config;
        let disk = guest::main_disk(after).map(|(key, _)| key);
        let mut params = settings_kept(&before["config"], after);
        if let Some(key) = &disk
            && let (Some(old), Some(new)) = (before["config"][key].as_str(), after[key].as_str())
        {
            let limited = guest::limit_disk_like(new, old);
            params.extend((limited != new).then_some((key.as_str(), limited)));
        }
        let data = guest::data_disks_kept(&before["config"], after);
        params.extend(
            data.iter()
                .map(|(key, drive)| (key.as_str(), drive.clone())),
        );
        if !params.is_empty() {
            self.configure(&guest, params).await?;
        }
        self.bring_back_disks(&self.owned().await?, &before["config"])
            .await?;
        if let Some((_, gb)) = guest::main_disk(&before["config"])
            && guest::main_disk(after).is_some_and(|(_, now)| now < gb)
        {
            self.grow_disk(&self.owned().await?, gb).await?;
        }
        if before["running"] == true {
            self.start(&self.owned().await?).await?;
        }
        Ok(())
    }

    // ---- Finding out ----

    async fn find(&self) -> Result<Option<Guest>> {
        find(self.pve, self.job.vmid).await
    }

    /// The machine of this instance, ready to work on.
    async fn owned(&self) -> Result<Guest> {
        owned(self.pve, &self.job.instance, self.job.vmid).await
    }

    /// The machine a restore was cut off on. It may have lost our mark, but this job looked at
    /// it before.
    async fn half_restored(&self) -> Result<Guest> {
        let Some(guest) = self.find().await? else {
            return fail(ErrorCode::NotFound, "this machine does not exist");
        };
        match Mark::of(&guest.config).instance {
            Some(other) if other != self.job.instance => not_managed(self.job.vmid),
            _ => Ok(guest),
        }
    }

    /// The same, also while it is being built.
    async fn owned_or_new(&self) -> Result<Guest> {
        let Some(guest) = self.find().await? else {
            return fail(ErrorCode::NotFound, "this machine does not exist");
        };
        if Mark::of(&guest.config).instance.as_deref() != Some(&self.job.instance) {
            return not_managed(self.job.vmid);
        }
        Ok(guest)
    }

    async fn wait_unlocked(&self, guest: &Guest) -> Result<()> {
        for _ in 0..720 {
            let config = self.pve.get(&format!("{}/config", guest.path)).await?;
            if config["lock"].is_null() {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        fail(ErrorCode::Timeout, "the machine stays locked")
    }

    async fn has_pending(&self, guest: &Guest) -> Result<bool> {
        if !self.is_running(guest).await? {
            return Ok(false);
        }
        let list = self.pve.get(&format!("{}/pending", guest.path)).await?;
        Ok(items(&list)
            // Whether a password still waits is known better where it is set.
            .filter(|i| i["key"] != "cipassword")
            .any(|i| !i["pending"].is_null() || !i["delete"].is_null()))
    }

    async fn machine(&self, guest: &Guest) -> Result<Machine> {
        let running = self.is_running(guest).await?;
        let unlocked = guest.config["lock"].is_null();
        Ok(Machine {
            node: guest.node.clone(),
            running,
            suspended: guest::is_suspended(&guest.config) && !(running && unlocked),
            cores: guest::cores(&guest.config),
            memory_mb: guest::memory_mb(&guest.config),
            disk_gb: guest::main_disk(&guest.config).map_or(0, |(_, gb)| gb),
            mac: guest::mac(&guest.config),
            rescue: guest::in_rescue(&guest.config),
            disks: Some(
                guest::data_disks(&guest.config)
                    .into_iter()
                    .map(|d| DataDisk { id: d.id, gb: d.gb })
                    .collect(),
            ),
        })
    }

    // ---- Doing ----

    async fn configure(&self, guest: &Guest, mut params: Params<'_>) -> Result<()> {
        // An empty value is not allowed; it has to be deleted.
        let empty: Vec<&str> = params
            .extract_if(.., |(_, value)| value.is_empty())
            .map(|(key, _)| key)
            .filter(|key| !guest.config[*key].is_null())
            .collect();
        if !empty.is_empty() {
            params.push(("delete", empty.join(",")));
        }
        // Containers are changed at once, machines by a task.
        let method = if guest.container {
            Method::PUT
        } else {
            Method::POST
        };
        self.change(method, &format!("{}/config", guest.path), params)
            .await
    }

    async fn change(&self, method: Method, path: &str, params: Params<'_>) -> Result<()> {
        self.pve.change(method, path, params, self).await
    }

    fn step(&self, step: Step) {
        self.journal.step(&self.job.id, step);
    }
}

async fn find(pve: &Pve, vmid: u32) -> Result<Option<Guest>> {
    let list = pve.get("/cluster/resources?type=vm").await?;
    let entry = items(&list).find(|r| number(&r["vmid"]) == Some(f64::from(vmid)));
    let Some(entry) = entry else {
        // One that somebody took out of the pool is not gone: whoever believes so reports it
        // as deleted, or puts another one in its place.
        if let Some(pool) = &pve.pool
            && pve.is_taken(vmid).await?
        {
            return fail(
                ErrorCode::NotManaged,
                format!("machine {vmid} is not in the pool '{pool}'"),
            );
        }
        return Ok(None);
    };
    if truthy(&entry["template"]) {
        return fail(
            ErrorCode::IdTaken,
            format!("the id {vmid} is taken by a template"),
        );
    }
    let container = entry["type"] == "lxc";
    let node = entry["node"].as_str().unwrap_or_default().to_string();
    let path = machine_path(&node, vmid, container);
    let config = pve.get(&format!("{path}/config")).await?;
    Ok(Some(Guest {
        node,
        path,
        container,
        config,
    }))
}

/// Whether a bridge of this node tells VLANs apart.
async fn vlan_aware(pve: &Pve, node: &str, bridge: &str) -> Result<bool> {
    let path = format!("/nodes/{}/network?type=any_bridge", segment(node));
    let list = pve.get(&path).await?;
    Ok(items(&list).any(|b| b["iface"] == *bridge && truthy(&b["bridge_vlan_aware"])))
}

/// What a machine with these settings may send from in this network.
fn own_addresses(config: &Value, net: &Network) -> HashSet<Cidr> {
    let own = [&net.ipv4, &net.ipv6].into_iter().flatten();
    let mut wanted: HashSet<Cidr> = own.map(|a| Cidr::host(a.address.addr)).collect();
    wanted.extend(net.extra_ips.iter().map(Cidr::network));
    if wanted.iter().any(|c| c.addr.is_ipv6()) {
        let mac = guest::mac(config).unwrap_or_default();
        wanted.extend(guest::link_local(&mac).map(|a| Cidr::host(a.into())));
    }
    wanted
}

/// The machine of this instance, if it is one of ours and complete.
pub async fn owned(pve: &Pve, instance: &str, vmid: u32) -> Result<Guest> {
    let Some(guest) = find(pve, vmid).await? else {
        return fail(ErrorCode::NotFound, "this machine does not exist");
    };
    let mark = Mark::of(&guest.config);
    if mark.instance.as_deref() != Some(instance) {
        return not_managed(vmid);
    }
    if mark.build.is_some() {
        return fail(
            ErrorCode::Invalid,
            "this machine was never finished; create it again or delete it",
        );
    }
    Ok(guest)
}

pub fn items(list: &Value) -> impl Iterator<Item = &Value> {
    list.as_array().into_iter().flatten()
}

fn machine_path(node: &str, vmid: u32, container: bool) -> String {
    let kind = if container { "lxc" } else { "qemu" };
    format!("/nodes/{}/{kind}/{vmid}", segment(node))
}

/// What has to be set so that the settings that are not rolled back are as they were `before`.
fn settings_kept(before: &Value, after: &Value) -> Params<'static> {
    let mut params = Params::new();
    let mut gone = Vec::new();
    let private = guest::is_private(before) || guest::is_private(after);
    let private = PRIVATE_NOT_ROLLED_BACK.into_iter().filter(|_| private);
    for key in NOT_ROLLED_BACK.into_iter().chain(private) {
        let (old, new) = (&before[key], &after[key]);
        if old == new {
            continue;
        }
        match old {
            Value::Null => gone.push(key),
            Value::String(s) => params.push((key, s.clone())),
            other => params.push((key, other.to_string())),
        }
    }
    if !gone.is_empty() {
        params.push(("delete", gone.join(",")));
    }
    params
}

/// What to set for this network.
fn network_params(guest: &Guest, net: &Network, vlan_aware: bool) -> Params<'static> {
    let mut params = guest::cloud_network(net);
    if guest.container {
        params.remove(0);
        params.push(("net0", guest::container_nic(&guest.config, net, vlan_aware)));
    } else {
        params.push(("net0", guest::nic(&guest.config, net, vlan_aware)));
    }
    params
}

fn suspended<T>() -> Result<T> {
    fail(ErrorCode::Suspended, "this machine is suspended")
}

fn not_managed<T>(vmid: u32) -> Result<T> {
    fail(
        ErrorCode::NotManaged,
        format!("machine {vmid} does not belong to this instance"),
    )
}

// ---- Checks ----
// Several settings share one text in Proxmox VE, separated by commas. What goes in there
// must not bring its own.

/// Whether a job can be taken on at all.
pub fn check_job(job: &Job) -> Result<()> {
    let id = |s: &str| {
        (1..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    if !id(&job.id) || !id(&job.instance) {
        return invalid("ids have 1 to 64 letters, digits and '-'");
    }
    if job.vmid < 100 {
        return invalid("Proxmox VE keeps the ids below 100 for itself");
    }
    Ok(())
}

fn check_spec(spec: &CreateSpec) -> Result<()> {
    if spec.cores == 0 || spec.memory_mb < 16 || spec.disk_gb == 0 {
        return invalid("cores, memory and disk are too small");
    }
    let label = |l: &str| {
        (1..=63).contains(&l.len())
            && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && !l.starts_with('-')
            && !l.ends_with('-')
    };
    if spec.name.len() > 253 || !spec.name.split('.').all(label) {
        return invalid("the name must be a host name");
    }
    if spec.login.password.is_none() && spec.login.ssh_keys.is_empty() {
        return invalid("a password or an SSH key is needed to get in");
    }
    if spec.login.ssh_keys.iter().any(|k| k.contains(['\n', '\r'])) {
        return invalid("an SSH key has one line");
    }
    if spec.container && spec.network.private.is_some() {
        return invalid("containers have no private network");
    }
    if spec.container && spec.storage.as_deref().unwrap_or_default().is_empty() {
        return invalid("a container needs a storage for its disk");
    }
    check_name("node", &spec.node)?;
    if let Some(storage) = &spec.storage {
        check_name("storage", storage)?;
    }
    if spec.container {
        let archive = spec.template.split(':').next().unwrap_or_default();
        check_name("storage", archive)?;
    }
    firewall::check_limits(&spec.limits)?;
    spec.firewall
        .rules
        .iter()
        .try_for_each(firewall::check_rule)?;
    check_network(&spec.network)
}

/// Of a node, a storage or a bridge. `..` would lead to another part of the API.
fn check_name(what: &str, name: &str) -> Result<()> {
    let fine = name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b));
    if fine {
        Ok(())
    } else {
        invalid(&format!("the name of the {what} is not valid"))
    }
}

fn check_network(net: &Network) -> Result<()> {
    check_name("bridge", &net.bridge)?;
    if net.vlan.is_some_and(|v| !(1..=4094).contains(&v)) {
        return invalid("VLANs go from 1 to 4094");
    }
    if net.rate_mbps == Some(0) {
        return invalid("a speed limit of 0 would cut the machine off");
    }
    if net.ipv4.is_none() && net.ipv6.is_none() {
        return invalid("the machine needs an address");
    }
    for (address, v4) in [(&net.ipv4, true), (&net.ipv6, false)] {
        let Some(a) = address else { continue };
        if a.address.addr.is_ipv4() != v4 || a.gateway.is_some_and(|g| g.is_ipv4() != v4) {
            return invalid("IPv4 and IPv6 addresses are mixed up");
        }
    }
    net.private.as_ref().map_or(Ok(()), check_card)
}

fn check_card(card: &PrivateCard) -> Result<()> {
    check_name("bridge", &card.bridge)?;
    if !(2..=4094).contains(&card.vlan) {
        return invalid("VLANs of private networks go from 2 to 4094");
    }
    if !card.address.addr.is_ipv4() || card.address.is_host() {
        return invalid("a private network has IPv4 addresses");
    }
    Ok(())
}

/// Whether the machine can have the private card that is asked for.
fn check_private(guest: &Guest, net: &Network) -> Result<()> {
    if net.private.is_none() {
        return Ok(());
    }
    if guest.container {
        return fail(ErrorCode::Unsupported, "containers have no private network");
    }
    if !guest.config["net1"].is_null() && !guest::is_private(&guest.config) {
        return invalid("the machine has a second card that is not for the private network");
    }
    Ok(())
}

fn check_snapshot_name(name: &str) -> Result<()> {
    let valid = (2..=40).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && name != "current";
    if valid {
        Ok(())
    } else {
        invalid("snapshot names have 2 to 40 letters, digits, '-' and '_', a letter first")
    }
}

fn agent_trouble(message: &str) -> JobError {
    JobError {
        code: ErrorCode::Agent,
        message: message.into(),
    }
}

fn invalid<T>(message: &str) -> Result<T> {
    Err(JobError {
        code: ErrorCode::Invalid,
        message: message.into(),
    })
}
