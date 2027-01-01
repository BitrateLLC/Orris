#![allow(dead_code)] // every test file uses another part

use axum::Router;
use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::get;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

pub const TOKEN: &str = "orris@pve!agent=pve-secret";
/// With characters that have to be escaped in a query.
const VNC_TICKET: &str = "PVEVNC:6A3F::a+b/c==";
pub const MAC: &str = "BC:24:11:00:00:01";

#[derive(Clone, Default)]
pub struct Vm {
    pub node: String,
    pub container: bool,
    pub config: Map<String, Value>,
    pub running: bool,
    pub uptime: u64,
    pub netin: u64,
    pub netout: u64,
    pub ipset: Option<BTreeSet<String>>,
    /// The same for the second card, and what went over that.
    pub private_ipset: Option<BTreeSet<String>>,
    pub private: (u64, u64),
    pub firewall: HashMap<String, String>,
    /// Name, config at that time.
    pub snapshots: Vec<(String, Map<String, Value>)>,
    pub rules: Vec<Map<String, Value>>,
    pub aliases: BTreeMap<String, String>,
}

pub struct Request {
    pub method: String,
    pub path: String,
    pub params: HashMap<String, String>,
}

#[derive(Default)]
pub struct World {
    pub vms: BTreeMap<u32, Vm>,
    pub requests: Vec<Request>,
    /// Tasks do not finish as long as this is set.
    pub hold: bool,
    /// The same, only for tasks of this kind.
    pub slow: Option<&'static str>,
    /// The next task of this kind fails.
    pub fail: Option<&'static str>,
    pub guest_agent: bool,
    /// What the systems say about their disks and cards.
    pub fsinfo: Value,
    pub interfaces: Value,
    /// The machines that are started on other nodes, such as `vm:1001`.
    pub ha: BTreeSet<String>,
    /// What all tasks write.
    pub log: Vec<&'static str>,
    /// All storages are the same on every node.
    pub shared: bool,
    /// Systems do not let go of cards while they run.
    pub stubborn: bool,
    /// Nodes whose bridge knows VLANs.
    pub vlan_aware: Vec<&'static str>,
    /// The firewall of the data center is off, or its service on these nodes.
    pub firewall_off: bool,
    pub firewall_stopped: Vec<&'static str>,
    /// Nodes whose storages do not answer.
    pub down: Vec<&'static str>,
    /// The account has rights on machines in this pool only, and may copy the templates.
    pub pool: Option<&'static str>,
    pub members: BTreeSet<u32>,
    /// The account still has the rights it had on everything.
    pub wide: bool,
    /// Id, notes and the machine at that time.
    pub backups: Vec<(String, String, Vm)>,
    /// Task ids and how they end; machines being copied keep their lock until then.
    tasks: HashMap<String, (String, u32)>,
    /// All disks there are. None ever gets the name of an earlier one, so whoever still has
    /// its name still has its data.
    pub volumes: BTreeSet<String>,
    made: u32,
    /// So many changes are still answered.
    pub cut_after: Option<u32>,
    /// What is not answered any more happens all the same.
    pub silent: bool,
    /// It came to that.
    pub cut: bool,
}

impl Vm {
    fn set(&mut self, name: &str) -> &mut Option<BTreeSet<String>> {
        match name {
            "ipfilter-net0" => &mut self.ipset,
            "ipfilter-net1" => &mut self.private_ipset,
            _ => panic!("{name}"),
        }
    }
}

impl World {
    fn new_volume(&mut self, storage: &str, vmid: u32) -> String {
        self.made += 1;
        let volume = format!("{storage}:vm-{vmid}-disk-{}", self.made);
        self.volumes.insert(volume.clone());
        volume
    }

    /// A restore deletes the disks that hang where the backup has one.
    fn drop_replaced(&mut self, old: &Map<String, Value>, new: &Map<String, Value>) {
        for (key, drive) in old {
            if new.contains_key(key) {
                self.volumes.remove(file(drive));
            }
        }
    }

    /// Lists the disks of a machine that do not hang in it.
    fn rescan(&self, vmid: u32, vm: &mut Vm) {
        let owner = format!(":vm-{vmid}-disk-");
        for volume in self.volumes.iter().filter(|v| v.contains(&owner)) {
            if !vm.config.values().any(|d| file(d) == volume) {
                add_unused(vm, volume);
            }
        }
    }

    fn delete_volume(&mut self, vm: &Vm, volume: &str) -> Result<(), (u16, &'static str)> {
        let holds =
            |(_, config): &(String, Map<String, Value>)| config.values().any(|d| file(d) == volume);
        if vm.snapshots.iter().any(holds) {
            return Err((500, "volume is still in use (snapshot?)"));
        }
        self.volumes.remove(volume);
        Ok(())
    }

    /// Changes one setting as Proxmox VE does; for a drive that may mean a new disk.
    fn set(
        &mut self,
        vmid: u32,
        vm: &mut Vm,
        key: &str,
        value: &str,
    ) -> Result<(), (u16, &'static str)> {
        let mut value = value.to_string();
        if key.starts_with("net") && value.starts_with("virtio,") {
            value = value.replacen("virtio", "virtio=BC:24:11:00:00:02", 1);
        }
        if is_drive(key) && !vm.container {
            let (volume, options) = value.split_once(',').unwrap_or((&value, ""));
            let (storage, what) = volume.split_once(':').unwrap_or((volume, ""));
            let volume = volume.to_string();
            if what == "cloudinit" {
                if vm.config.values().any(|d| file(d).ends_with("-cloudinit")) {
                    return Err((500, "cloud-init drive is already attached"));
                }
                value = format!("{storage}:vm-{vmid}-cloudinit,media=cdrom");
            } else if let Ok(gb) = what.parse::<u32>() {
                let volume = self.new_volume(storage, vmid);
                value = format!("{volume},{options},size={gb}G");
            } else if what.contains("-disk-") {
                if !volume.contains(&format!(":vm-{vmid}-")) || !self.volumes.contains(&volume) {
                    return Err((500, "the volume does not exist or is not ours"));
                }
                vm.config
                    .retain(|k, d| !(k.starts_with("unused") && file(d) == volume));
            }
            let old = vm.config.get(key).map(|d| file(d).to_string());
            if let Some(old) =
                old.filter(|old| *old != file(&json!(value)) && old.contains("-disk-"))
            {
                vm.config.remove(key);
                add_unused(vm, &old);
            }
        }
        vm.config.insert(key.to_string(), value.into());
        Ok(())
    }

    fn unset(&mut self, vm: &mut Vm, key: &str, force: bool) -> Result<(), (u16, &'static str)> {
        let old = vm.config.get(key).map(|d| file(d).to_string());
        if let Some(old) = old.filter(|old| old.contains("-disk-")) {
            if force || key.starts_with("unused") {
                self.delete_volume(vm, &old)?;
            } else {
                add_unused(vm, &old);
            }
        }
        vm.config.remove(key);
        Ok(())
    }
    /// The setting of a data disk of this machine.
    pub fn data(&self, vmid: u32, id: &str) -> Option<(String, String)> {
        let serial = format!("serial=thorn-{id},");
        let config = self.vms.get(&vmid)?.config.iter();
        let mut found = config.filter_map(|(key, drive)| {
            let drive = drive.as_str()?;
            let ours = format!("{drive},").contains(&serial);
            ours.then(|| (key.clone(), drive.to_string()))
        });
        let data = found.next();
        assert_eq!(found.next(), None);
        data
    }

    pub fn volume(&self, vmid: u32, id: &str) -> String {
        let (_, drive) = self
            .data(vmid, id)
            .expect("the data disk hangs in the machine");
        let volume = drive.split(',').next().unwrap().to_string();
        assert!(self.volumes.contains(&volume));
        volume
    }

    /// How many changing requests went to paths with this ending.
    pub fn count(&self, method: &str, ending: &str) -> usize {
        let fits = |r: &&Request| r.method == method && r.path.ends_with(ending);
        self.requests.iter().filter(fits).count()
    }

    pub fn last(&self, method: &str, ending: &str) -> &HashMap<String, String> {
        let fits = |r: &&Request| r.method == method && r.path.ends_with(ending);
        &self.requests.iter().rev().find(fits).expect(ending).params
    }
}

#[derive(Clone)]
pub struct FakePve {
    pub url: String,
    world: Arc<Mutex<World>>,
}

impl FakePve {
    pub async fn start() -> Self {
        let mut world = World::default();
        let template = json!({
            "name": "debian-12",
            "template": 1,
            "boot": "order=scsi0",
            "scsi0": "local-lvm:base-900-disk-0,discard=on,size=3G",
            "ide2": "local-lvm:vm-900-cloudinit,media=cdrom",
            "net0": format!("virtio={MAC},bridge=vmbr9"),
            "cores": 1,
            "memory": "512",
        });
        let machine = |config: Value| Vm {
            node: "pve1".into(),
            config: config.as_object().unwrap().clone(),
            ..Vm::default()
        };
        world.vms.insert(900, machine(template));
        world.vms.insert(500, machine(json!({ "name": "by hand" })));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let pve = Self {
            url,
            world: Arc::new(Mutex::new(world)),
        };
        let app = Router::new()
            .route(
                "/api2/json/nodes/{node}/{kind}/{vmid}/vncwebsocket",
                get(screen),
            )
            .fallback(handle)
            .with_state(pve.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        pve
    }

    pub fn world(&self) -> MutexGuard<'_, World> {
        self.world.lock().unwrap()
    }

    pub async fn wait_for(&self, what: impl Fn(&World) -> bool) {
        for _ in 0..500 {
            if what(&self.world()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("it does not happen");
    }
}

/// Greets like a VNC server and then says everything back, until `bye`.
async fn screen(
    ws: WebSocketUpgrade,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let expected = format!("PVEAPIToken={TOKEN}");
    let known = headers
        .get("authorization")
        .is_some_and(|h| *h == *expected);
    if !known || params["port"] != "5900" || params["vncticket"] != VNC_TICKET {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    ws.protocols(["binary"]).on_upgrade(async |mut socket| {
        let hello = Message::Binary("RFB 003.008\n".into());
        if socket.send(hello).await.is_err() {
            return;
        }
        while let Some(Ok(message)) = socket.recv().await {
            let bye = matches!(&message, Message::Binary(b) if b[..] == *b"bye");
            if bye || socket.send(message).await.is_err() {
                return;
            }
        }
    })
}

/// The volume of a drive; of other settings something that is none.
fn file(drive: &Value) -> &str {
    let drive = drive.as_str().unwrap_or_default();
    drive.split(',').next().unwrap()
}

fn is_drive(key: &str) -> bool {
    let bus = key.trim_end_matches(|c: char| c.is_ascii_digit());
    bus != key && ["scsi", "virtio", "sata", "ide", "efidisk", "tpmstate"].contains(&bus)
}

fn add_unused(vm: &mut Vm, volume: &str) {
    let mut keys = (0..).map(|n| format!("unused{n}"));
    let key = keys.find(|k| !vm.config.contains_key(k)).unwrap();
    vm.config.insert(key, volume.into());
}

type Answer = Result<Value, (u16, &'static str)>;

async fn handle(
    State(pve): State<FakePve>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path = uri
        .path()
        .strip_prefix("/api2/json")
        .unwrap_or("")
        .to_string();
    let query = uri.query().unwrap_or_default().as_bytes();
    let form = if body.is_empty() { query } else { &body };
    let params: HashMap<String, String> = form_urlencoded::parse(form).into_owned().collect();
    let authorized = headers.get("authorization").is_some_and(|h| {
        let expected = format!("PVEAPIToken={TOKEN}");
        h.as_bytes() == expected.as_bytes()
    });
    let (cut, silent) = {
        let mut world = pve.world();
        let cut = method != Method::GET && world.cut_after == Some(0);
        if method != Method::GET {
            world.cut_after = world.cut_after.map(|n| n.saturating_sub(1));
        }
        (cut, world.silent)
    };
    if cut && !silent {
        pve.world().cut = true;
        std::future::pending::<()>().await;
    }
    let answer = if authorized {
        let mut world = pve.world();
        world.requests.push(Request {
            method: method.to_string(),
            path: path.clone(),
            params: params.clone(),
        });
        let decoded = percent_encoding::percent_decode_str(&path).decode_utf8_lossy();
        let parts: Vec<&str> = decoded.split('/').skip(1).collect();
        may(&world, method.as_str(), &parts, &params)
            .and_then(|()| answer(&mut world, method.as_str(), &parts, &params))
            .inspect(|_| join_pool(&mut world, method.as_str(), &parts, &params))
    } else {
        Err((401, "invalid token value!"))
    };
    if cut {
        {
            let mut world = pve.world();
            world.cut = true;
            // Tasks end whether or not anybody asks.
            for vm in world.vms.values_mut() {
                vm.config.remove("lock");
            }
        }
        std::future::pending::<()>().await;
    }
    match answer {
        Ok(data) => Json(json!({ "data": data })).into_response(),
        Err((status, reason)) => {
            // As the real one does: the explanation is in the status line.
            let mut body = json!({ "data": null });
            let mut reason = reason;
            if let Some(error) = reason.strip_prefix("vmid: ") {
                body["errors"] = json!({ "vmid": error });
                reason = "Parameter verification failed.";
            }
            let mut response = Json(body).into_response();
            *response.status_mut() = StatusCode::from_u16(status).unwrap();
            let reason = hyper::ext::ReasonPhrase::from_static(reason.as_bytes());
            response.extensions_mut().insert(reason);
            response
        }
    }
}

/// The checks of Proxmox VE for an account that only has rights in a pool.
fn may(
    world: &World,
    method: &str,
    parts: &[&str],
    params: &HashMap<String, String>,
) -> Result<(), (u16, &'static str)> {
    let Some(pool) = world.pool else {
        return Ok(());
    };
    let id = |text: &str| text.parse::<u32>().unwrap();
    let into_pool = params.get("pool").is_some_and(|p| p == pool);
    let allowed = match (method, parts) {
        (_, ["nodes", _, "qemu" | "lxc", vmid, rest @ ..]) => {
            let vmid = id(vmid);
            let template = world.vms.get(&vmid);
            let template = template.is_some_and(|vm| vm.config.contains_key("template"));
            let copy = method == "POST" && rest == ["clone"];
            (world.members.contains(&vmid) || (template && (method == "GET" || copy)))
                && (!copy || into_pool)
        }
        ("POST", ["nodes", _, "qemu" | "lxc"]) => {
            let vmid = id(&params["vmid"]);
            world.members.contains(&vmid) || (into_pool && !world.vms.contains_key(&vmid))
        }
        ("POST", ["nodes", _, "vzdump"]) => world.members.contains(&id(&params["vmid"])),
        _ => true,
    };
    allowed
        .then_some(())
        .ok_or((403, "Permission check failed"))
}

fn join_pool(world: &mut World, method: &str, parts: &[&str], params: &HashMap<String, String>) {
    match (method, parts) {
        ("POST", ["nodes", _, "qemu", _, "clone"]) if params.contains_key("pool") => {
            world.members.insert(params["newid"].parse().unwrap());
        }
        ("POST", ["nodes", _, "qemu" | "lxc"]) if params.contains_key("pool") => {
            world.members.insert(params["vmid"].parse().unwrap());
        }
        ("DELETE", ["nodes", _, "qemu" | "lxc", vmid]) => {
            world.members.remove(&vmid.parse().unwrap());
        }
        _ => {}
    }
}

/// By path, as the account sees it.
fn permissions(world: &World) -> Value {
    let all = |names: &[&str]| -> Value {
        let names = names.iter().map(|n| (n.to_string(), json!(1)));
        names.collect::<Map<_, _>>().into()
    };
    let machines = [
        "VM.Allocate",
        "VM.Audit",
        "VM.Backup",
        "VM.Clone",
        "VM.Console",
        "VM.Config.CDROM",
        "VM.Config.CPU",
        "VM.Config.Cloudinit",
        "VM.Config.Disk",
        "VM.Config.HWType",
        "VM.Config.Memory",
        "VM.Config.Network",
        "VM.Config.Options",
        "VM.Migrate",
        "VM.PowerMgmt",
        "VM.Snapshot",
        "VM.GuestAgent.Unrestricted",
    ];
    let mut granted = json!({
        "/": all(&["Sys.Audit"]),
        "/storage": all(&["Datastore.AllocateSpace", "Datastore.Audit"]),
        "/sdn": all(&["SDN.Use", "SDN.Audit"]),
    });
    if world.pool.is_none() || world.wide {
        granted["/vms"] = all(&machines);
    }
    if let Some(pool) = world.pool {
        granted[format!("/pool/{pool}")] = all(&machines);
        granted[format!("/pool/{pool}-templates")] = all(&["VM.Audit", "VM.Clone"]);
        for vmid in &world.members {
            granted[format!("/vms/{vmid}")] = all(&machines);
        }
    }
    granted
}

fn answer(
    world: &mut World,
    method: &str,
    parts: &[&str],
    params: &HashMap<String, String>,
) -> Answer {
    if params.values().any(String::is_empty) {
        return Err((400, "Parameter verification failed."));
    }
    match (method, parts) {
        ("GET", ["version"]) => Ok(json!({ "version": "9.1.2" })),
        ("GET", ["cluster", "firewall", "options"]) => {
            Ok(json!({ "enable": u8::from(!world.firewall_off) }))
        }
        ("GET", ["nodes"]) => Ok(json!([
            { "node": "pve1", "status": "online" },
            { "node": "pve2", "status": "online" },
            { "node": "pve3", "status": "offline" },
        ])),
        ("GET", ["nodes", node, "services", "pve-firewall", "state"]) => {
            let stopped = world.firewall_stopped.contains(node);
            let state = if stopped { "inactive" } else { "active" };
            Ok(json!({ "service": "pve-firewall", "active-state": state }))
        }
        ("GET", ["cluster", "nextid"]) => {
            let Some(vmid) = params.get("vmid") else {
                let free = (100..).find(|id| !world.vms.contains_key(id));
                return Ok(json!(free.unwrap().to_string()));
            };
            let vmid = vmid.parse().unwrap();
            if world.vms.contains_key(&vmid) {
                return Err((400, "vmid: guest ID is already in use"));
            }
            Ok(json!(params["vmid"]))
        }
        ("GET", ["access", "permissions"]) => {
            let all = permissions(world);
            Ok(match params.get("path") {
                Some(path) => json!({ path: all.get(path).unwrap_or(&json!({})) }),
                None => all,
            })
        }
        ("GET", ["cluster", "resources"]) => Ok(resources(world, params.get("type"))),
        ("GET", ["nodes", node, "network"]) => {
            let mut bridge = json!({ "iface": "vmbr0", "type": "bridge" });
            if world.vlan_aware.contains(node) {
                bridge["bridge_vlan_aware"] = 1.into();
            }
            Ok(json!([bridge]))
        }
        ("GET", ["nodes", _, "tasks", id, "status"]) => {
            let kind = id.split(':').nth(5);
            let hold = world.hold || world.slow.is_some_and(|slow| kind == Some(slow));
            let Some((exit, vmid)) = world.tasks.get(*id).cloned() else {
                return Err((500, "no such task"));
            };
            if hold {
                return Ok(json!({ "status": "running" }));
            }
            if let Some(vm) = world.vms.get_mut(&vmid) {
                vm.config.remove("lock");
            }
            Ok(json!({ "status": "stopped", "exitstatus": exit }))
        }
        ("GET", ["nodes", _, "tasks", _, "log"]) => {
            let start: usize = params["start"].parse().unwrap();
            let lines = world.log.iter().enumerate().skip(start);
            let lines = lines.map(|(n, t)| json!({ "n": n + 1, "t": t }));
            Ok(json!(lines.collect::<Vec<_>>()))
        }
        ("DELETE", ["nodes", _, "tasks", id]) => {
            let (exit, vmid) = world.tasks.get_mut(*id).expect("the task is there");
            *exit = "interrupted by signal".into();
            let vmid = *vmid;
            match id.split(':').nth(5) {
                Some("vzdump") => drop(world.backups.pop()),
                Some("qmigrate") => world.vms.get_mut(&vmid).unwrap().node = "pve1".into(),
                other => panic!("{other:?} does not clean up"),
            }
            (world.hold, world.slow) = (false, None);
            Ok(Value::Null)
        }
        ("GET", ["cluster", "ha", "resources"]) => {
            let list = world.ha.iter().map(|sid| json!({ "sid": sid }));
            Ok(json!(list.collect::<Vec<_>>()))
        }
        ("POST", ["cluster", "ha", "resources"]) => {
            assert_eq!(params["state"], "started");
            assert!(world.ha.insert(params["sid"].clone()));
            Ok(Value::Null)
        }
        ("DELETE", ["cluster", "ha", "resources", sid]) => {
            assert!(world.ha.remove(*sid));
            Ok(Value::Null)
        }
        ("GET", ["nodes", node, "storage", ..]) if world.down.contains(node) => {
            Err((595, "No route to host"))
        }
        ("GET", ["nodes", node, "storage", storage, "content"]) => {
            let file = |id: &str| json!([{ "volid": id }]);
            Ok(match (*storage, params["content"].as_str()) {
                ("local", "iso") => file("local:iso/rescue.iso"),
                ("local", "vztmpl") => file("local:vztmpl/debian-12.tar.zst"),
                ("nas", "backup")
                    if world.pool.is_some()
                        && !params
                            .get("vmid")
                            .is_some_and(|id| world.members.contains(&id.parse().unwrap())) =>
                {
                    json!([])
                }
                ("nas", "backup") => {
                    let list = world.backups.iter().enumerate();
                    let list = list.filter(|(_, (.., vm))| vm.node == *node);
                    let list = list.map(|(n, (id, notes, _))| {
                        json!({ "volid": id, "notes": notes, "ctime": n, "size": 7, "vmid": 1001 })
                    });
                    json!(list.collect::<Vec<_>>())
                }
                _ => return Err((500, "no such storage")),
            })
        }
        ("DELETE", ["nodes", node, "storage", "nas", "content", id @ ..]) => {
            let id = id.join("/");
            let before = world.backups.len();
            world
                .backups
                .retain(|(b, _, vm)| *b != id || vm.node != *node);
            assert_eq!(world.backups.len(), before - 1);
            Ok(Value::Null)
        }
        ("POST", ["nodes", _, "vzdump"]) => {
            assert_eq!(params["remove"], "0");
            let vmid = params["vmid"].parse().unwrap();
            let id = format!("{}:backup/{}.zst", params["storage"], world.requests.len());
            let notes = params["notes-template"].replace("\\n", "\n");
            let mut vm = world.vms[&vmid].clone();
            vm.config.retain(|key, drive| {
                let left_out = drive.as_str().is_some_and(|d| d.contains("backup=0"));
                !left_out && !key.starts_with("unused")
            });
            world.backups.push((id, notes, vm));
            Ok(task(world, "vzdump", vmid, "OK"))
        }
        ("POST", ["nodes", node, kind @ ("qemu" | "lxc")]) => {
            let vmid = params["vmid"].parse().unwrap();
            let archive = params.get("archive").or(params.get("ostemplate"));
            let backup = world.backups.iter().find(|(id, ..)| Some(id) == archive);
            if let Some((_, _, then)) = backup.cloned() {
                assert_eq!(then.node, *node);
                if world.vms[&vmid].running {
                    return Err((500, "unable to restore VM - VM is running"));
                }
                if !params.contains_key("allow-identity-mismatch") {
                    return Err((400, "different uid; use 'allow-identity-mismatch' to go on"));
                }
                if world.fail.take_if(|f| *f == "qmrestore").is_some() {
                    // By then the firewall is that of the backup already.
                    let old = world.vms[&vmid].config.clone();
                    let vm = world.vms.get_mut(&vmid).unwrap();
                    (vm.ipset, vm.firewall) = (then.ipset, then.firewall);
                    (vm.rules, vm.aliases) = (then.rules, then.aliases);
                    // And nothing is left of the settings; of a container not even that.
                    vm.config = Map::from_iter([("memory".to_string(), json!("128"))]);
                    vm.snapshots.clear();
                    world.drop_replaced(&old, &then.config);
                    let vm = &world.vms[&vmid];
                    if vm.container {
                        world.vms.remove(&vmid);
                    }
                    return Ok(task(world, "qmrestore", vmid, "out of space"));
                }
                let mut vm = Vm {
                    running: false,
                    snapshots: Vec::new(),
                    ..then
                };
                let old = world.vms[&vmid].config.clone();
                world.drop_replaced(&old, &vm.config);
                for (key, drive) in vm.config.clone() {
                    if is_drive(&key) && file(&drive).contains("-disk-") {
                        let volume = world.new_volume("local-lvm", vmid);
                        let drive = drive.as_str().unwrap().replacen(file(&drive), &volume, 1);
                        vm.config.insert(key, drive.into());
                    }
                }
                if !vm.container {
                    world.rescan(vmid, &mut vm);
                }
                world.vms.insert(vmid, vm);
                return Ok(task(world, "qmrestore", vmid, "OK"));
            }
            assert_eq!((*kind, params["unprivileged"].as_str()), ("lxc", "1"));
            let mut vm = Vm {
                node: node.to_string(),
                container: true,
                ..Vm::default()
            };
            for (key, value) in params {
                vm.config.insert(key.clone(), value.clone().into());
            }
            for secret in ["password", "ssh-public-keys", "vmid", "ostemplate"] {
                vm.config.remove(secret);
            }
            let (storage, gb) = params["rootfs"].split_once(':').unwrap();
            let disk = format!("{storage}:vm-{vmid}-disk-0,size={gb}G");
            vm.config.insert("rootfs".into(), disk.into());
            let net = format!("{},hwaddr={MAC}", params["net0"]);
            vm.config.insert("net0".into(), net.into());
            world.vms.insert(vmid, vm);
            Ok(task(world, "vzcreate", vmid, "OK"))
        }
        (_, ["nodes", node, kind @ ("qemu" | "lxc"), vmid, rest @ ..]) => {
            let vmid = vmid.parse().unwrap();
            let there = |vm: &Vm| vm.node == *node && vm.container == (*kind == "lxc");
            if !world.vms.get(&vmid).is_some_and(there) {
                return Err((500, "Configuration file does not exist"));
            }
            machine(world, method, vmid, rest, params)
        }
        _ => Err((501, "Method not implemented")),
    }
}

fn resources(world: &World, kind: Option<&String>) -> Value {
    let mut list = Vec::new();
    for (vmid, vm) in &world.vms {
        let template = vm.config.contains_key("template");
        if world.pool.is_some() && !template && !world.members.contains(vmid) {
            continue;
        }
        list.push(json!({
            "type": if vm.container { "lxc" } else { "qemu" }, "vmid": vmid, "node": vm.node, "name": vm.config.get("name"),
            "template": vm.config.get("template").unwrap_or(&json!(0)),
            "tags": vm.config.get("tags"), "lock": vm.config.get("lock"),
            "status": if vm.running { "running" } else { "stopped" },
            "disk": 1u64 << 30, "maxdisk": 3u64 << 30, "cpu": 0.5, "mem": 1000,
            "uptime": vm.uptime, "netin": vm.netin + vm.private.0,
            "netout": vm.netout + vm.private.1,
        }));
    }
    if kind.is_none_or(|k| k == "storage") {
        list.push(json!({
            "type": "node", "node": "pve1", "status": "online", "uptime": 99, "cpu": 0.25,
            "maxcpu": 32, "mem": 1, "maxmem": 8u64 << 30,
        }));
        for (storage, content, node) in [
            ("local-lvm", "images,rootdir", "pve1"),
            ("local", "iso,vztmpl", "pve1"),
            ("nas", "backup", "pve1"),
            ("nas", "backup", "pve2"),
        ] {
            list.push(json!({
                "type": "storage", "storage": storage, "node": node, "content": content,
                "plugintype": "lvmthin", "shared": u8::from(world.shared), "disk": 10u64 << 30, "maxdisk": 100u64 << 30,
            }));
        }
    }
    json!(list)
}

fn machine(
    world: &mut World,
    method: &str,
    vmid: u32,
    rest: &[&str],
    params: &HashMap<String, String>,
) -> Answer {
    let get = |key: &str| params.get(key).cloned().unwrap_or_default();
    let mut vm = world.vms[&vmid].clone();
    if vm.config.contains_key("lock") && method != "GET" {
        return Err((500, "VM is locked (clone)"));
    }
    let nic = vm.config.get("net0").and_then(Value::as_str);
    let trunks = nic.is_some_and(|n| n.contains("trunks="));
    // Proxmox VE takes these only as a wish then.
    let sid = format!("{}:{vmid}", if vm.container { "ct" } else { "vm" });
    let moves = matches!(rest, ["status", _] | ["migrate"]) || (method, rest) == ("DELETE", &[]);
    assert!(
        method == "GET" || !moves || !world.ha.contains(&sid),
        "{rest:?}"
    );
    // What the change leaves; none if the machine is gone.
    let mut kind = "qmconfig";
    let mut after = Some(vmid);
    match (method, rest) {
        ("GET", ["config"]) => {
            if vm.config.contains_key("cipassword") {
                vm.config.insert("cipassword".into(), "**********".into());
            }
            return Ok(Value::Object(vm.config));
        }
        ("GET", ["rrddata"]) => {
            assert_eq!(params["cf"], "AVERAGE");
            // It was off at first.
            return Ok(json!([
                { "time": 60, "maxcpu": 2 },
                { "time": 120, "cpu": 0.25, "mem": 1000.5, "netin": 10, "netout": 20.5,
                  "diskread": 0, "diskwrite": 7 },
            ]));
        }
        ("POST", ["vncproxy"]) => {
            assert_eq!(params["websocket"], "1");
            if vm.container {
                assert!(!params.contains_key("generate-password"));
                return Ok(json!({ "port": 5900, "ticket": VNC_TICKET }));
            }
            assert_eq!(params["generate-password"], "1");
            return if vm.running {
                Ok(
                    json!({ "port": "5900", "ticket": VNC_TICKET, "password": "8chars!~",
                           "user": "orris@pve!agent" }),
                )
            } else {
                Err((500, "VM is not running"))
            };
        }
        ("GET", ["pending"]) => {
            let list = vm
                .config
                .iter()
                .map(|(k, v)| json!({ "key": k, "value": v }));
            return Ok(json!(list.collect::<Vec<_>>()));
        }
        ("GET", ["status", "current"]) => {
            let mut status = json!({
                "status": if vm.running { "running" } else { "stopped" }, "uptime": vm.uptime,
                "netin": vm.netin + vm.private.0, "netout": vm.netout + vm.private.1,
            });
            if vm.config.contains_key("net1") {
                let card = json!({ "netin": vm.private.0, "netout": vm.private.1 });
                status["nics"] = json!({ format!("tap{vmid}i1"): card });
            }
            return Ok(status);
        }
        ("GET", ["snapshot"]) => {
            let mut list: Vec<Value> = vm
                .snapshots
                .iter()
                .map(|(name, _)| json!({ "name": name, "description": "d\n", "snaptime": 5 }))
                .collect();
            list.push(json!({ "name": "current" }));
            return Ok(json!(list));
        }
        ("GET", ["firewall", "ipset"]) => {
            let first = vm.ipset.iter().map(|_| "ipfilter-net0");
            let second = vm.private_ipset.iter().map(|_| "ipfilter-net1");
            let sets = first.chain(second).map(|name| json!({ "name": name }));
            return Ok(json!(sets.collect::<Vec<_>>()));
        }
        ("GET", ["firewall", "ipset", name]) => {
            let list = vm.set(name).iter().flatten().map(|c| json!({ "cidr": c }));
            return Ok(json!(list.collect::<Vec<_>>()));
        }
        ("POST", ["firewall", "ipset"]) => *vm.set(&get("name")) = Some(BTreeSet::new()),
        ("POST", ["firewall", "ipset", name]) => {
            vm.set(name).as_mut().unwrap().insert(get("cidr"));
        }
        ("DELETE", ["firewall", "ipset", name, cidr @ ..]) => {
            assert!(vm.set(name).as_mut().unwrap().remove(&cidr.join("/")));
        }
        ("GET", ["firewall", "rules"]) => {
            let list = vm.rules.iter().enumerate().map(|(pos, rule)| {
                let mut rule = rule.clone();
                rule.insert("pos".into(), pos.into());
                rule.insert("digest".into(), "d1".into());
                rule
            });
            return Ok(json!(list.collect::<Vec<_>>()));
        }
        ("POST", ["firewall", "rules"]) => {
            assert!(!params.contains_key("pos") && !params.contains_key("digest"));
            // Proxmox VE looks whether what a rule names is there.
            let source = params.get("source").and_then(|s| s.strip_prefix("guest/"));
            if source.is_some_and(|alias| !vm.aliases.contains_key(alias)) {
                return Err((400, "no such alias"));
            }
            let rule = params.iter().map(|(k, v)| (k.clone(), json!(v)));
            vm.rules.insert(0, rule.collect());
        }
        ("PUT", ["firewall", "rules", pos]) => {
            let pos: usize = pos.parse().unwrap();
            if let Some(to) = params.get("moveto") {
                // Like the real one: in front of the rule that is there now.
                let to: usize = to.parse().unwrap();
                let rule = vm.rules.remove(pos);
                vm.rules.insert(if to > pos { to - 1 } else { to }, rule);
            } else {
                for (key, value) in params {
                    vm.rules[pos].insert(key.clone(), value.clone().into());
                }
            }
        }
        ("DELETE", ["firewall", "rules", pos]) => {
            vm.rules.remove(pos.parse().unwrap());
        }
        ("POST", ["migrate"]) if trunks && !world.vlan_aware.contains(&&*get("target")) => {
            return Err((500, "vlan aware feature need to be enabled to use trunks"));
        }
        ("POST", ["status", "start" | "reboot"])
            if trunks && !world.vlan_aware.contains(&&*vm.node) =>
        {
            return Err((500, "vlan aware feature need to be enabled to use trunks"));
        }
        ("POST", ["migrate"]) => {
            kind = "qmigrate";
            vm.node = get("target");
        }
        ("GET", ["firewall", "options"]) => {
            let mut options = json!(vm.firewall);
            options["digest"] = "d2".into();
            return Ok(options);
        }
        ("PUT", ["firewall", "options"]) => {
            let mut options = params.clone();
            for key in options.remove("delete").iter().flat_map(|d| d.split(',')) {
                vm.firewall.remove(key);
            }
            vm.firewall.extend(options);
        }
        ("GET", ["firewall", "aliases"]) => {
            let list = vm.aliases.iter();
            let list = list.map(|(n, c)| json!({ "name": n, "cidr": c, "digest": "d3" }));
            return Ok(json!(list.collect::<Vec<_>>()));
        }
        ("POST", ["firewall", "aliases"]) => {
            let old = vm.aliases.insert(get("name"), get("cidr"));
            assert_eq!(old, None);
        }
        ("PUT", ["firewall", "aliases", name]) => {
            *vm.aliases.get_mut(*name).unwrap() = get("cidr");
        }
        ("GET", ["agent", what @ ("get-fsinfo" | "network-get-interfaces")]) => {
            let said = match *what {
                "get-fsinfo" => &world.fsinfo,
                _ => &world.interfaces,
            };
            return if said.is_null() {
                Err((500, "QEMU guest agent is not running"))
            } else {
                Ok(json!({ "result": said }))
            };
        }
        ("POST", ["agent", "set-user-password"]) => {
            return if world.guest_agent {
                Ok(json!({ "result": {} }))
            } else {
                Err((500, "QEMU guest agent is not running"))
            };
        }
        ("POST" | "PUT", ["config"]) => {
            assert_eq!(method == "PUT", vm.container);
            // A change that fails halfway leaves nothing in here; the real one is as careful.
            let force = params.get("force").is_some_and(|f| f == "1");
            for key in get("delete").split(',').filter(|k| !k.is_empty()) {
                assert!(!params.contains_key(key), "{key} is set and deleted");
                world.unset(&mut vm, key, force)?;
            }
            let settings = params
                .iter()
                .filter(|(k, _)| !["delete", "force"].contains(&&***k));
            for (key, value) in settings {
                world.set(vmid, &mut vm, key, value)?;
            }
            let order = vm
                .config
                .get("boot")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let order = order.strip_prefix("order=").unwrap_or_default().to_string();
            let there = |d: &&str| vm.config.contains_key(*d);
            let order: Vec<&str> = order.split(';').filter(there).collect();
            if params.contains_key("boot") && order.is_empty() {
                return Err((400, "invalid bootorder: device does not exist"));
            }
            if get("delete").contains("net1") && vm.running && world.stubborn {
                // It is written down, but the system does not let go of the card.
                world.vms.insert(vmid, vm);
                return Ok(task(
                    world,
                    "qmconfig",
                    vmid,
                    "error on hot-unplugging 'net1'",
                ));
            }
            if vm.config.contains_key("boot") {
                let order = format!("order={}", order.join(";"));
                vm.config.insert("boot".into(), order.into());
            }
        }
        ("POST", ["move_disk"]) => {
            kind = "qmmove";
            let (key, to) = (get("disk"), get("target-disk"));
            let target: u32 = get("target-vmid").parse().unwrap();
            let there = world.vms.get(&target).is_some_and(|t| t.node == vm.node);
            if vm.running || !there || !vm.snapshots.is_empty() {
                return Err((500, "Can't move disk"));
            }
            let mut other = world.vms[&target].clone();
            if other.config.contains_key(&to) || !to.starts_with("unused") {
                return Err((500, "Target disk key is already in use"));
            }
            if world.fail.take_if(|f| *f == "qmmove").is_some() {
                return Ok(task(world, "qmmove", vmid, "no rename"));
            }
            let old = file(&vm.config[&key]).to_string();
            assert!(world.volumes.remove(&old));
            let storage = old.split(':').next().unwrap();
            let volume = world.new_volume(storage, target);
            other.config.insert(to, volume.into());
            vm.config.remove(&key);
            world.vms.insert(target, other);
        }
        ("PUT", ["resize"]) => {
            kind = "resize";
            let drive = vm.config[&get("disk")].as_str().unwrap();
            let (drive, rest) = drive.split_once(",size=").unwrap();
            let rest = rest
                .split_once(',')
                .map_or(String::new(), |r| format!(",{}", r.1));
            let drive = format!("{drive},size={}{rest}", get("size"));
            vm.config.insert(get("disk"), drive.into());
        }
        ("POST", ["status", what]) => {
            kind = match *what {
                "start" => "qmstart",
                _ => "qmstop",
            };
            vm.running = !matches!(*what, "stop" | "shutdown");
            vm.uptime = 0;
            (vm.netin, vm.netout) = (0, 0);
        }
        ("POST", ["snapshot"]) => {
            kind = "qmsnapshot";
            vm.snapshots.push((get("snapname"), vm.config.clone()));
        }
        ("DELETE", ["snapshot", name]) => vm.snapshots.retain(|(n, _)| n != name),
        ("POST", ["snapshot", name, "rollback"]) => {
            kind = "qmrollback";
            let (_, then) = vm.snapshots.iter().find(|(n, _)| n == name).unwrap();
            let description = vm.config["description"].clone();
            vm.config = then.clone();
            vm.config.insert("description".into(), description);
            if !vm.container {
                world.rescan(vmid, &mut vm);
            }
            vm.running = false;
        }
        ("POST", ["clone"]) => {
            kind = "qmclone";
            let id = get("newid").parse().unwrap();
            if world.vms.contains_key(&id) {
                return Err((500, "unable to create VM: config file already exists"));
            }
            vm.config.remove("template");
            for (key, drive) in vm.config.clone() {
                let text = drive.as_str().unwrap_or_default();
                if !is_drive(&key) || !text.contains(':') {
                    continue;
                }
                let volume = if text.contains("-cloudinit") {
                    format!("local-lvm:vm-{id}-cloudinit")
                } else {
                    world.new_volume("local-lvm", id)
                };
                let drive = text.replacen(file(&drive), &volume, 1);
                vm.config.insert(key, drive.into());
            }
            vm.config.insert("lock".into(), "clone".into());
            vm.config.insert("name".into(), get("name").into());
            vm.config
                .insert("description".into(), get("description").into());
            after = Some(id);
        }
        ("DELETE", []) => {
            kind = "qmdestroy";
            if vm.running {
                return Err((500, "VM is running - destroy failed"));
            }
            let owner = format!(":vm-{vmid}-disk-");
            world.volumes.retain(|v| !v.contains(&owner));
            after = None;
        }
        _ => return Err((501, "Method not implemented")),
    }
    let fails = world.fail.take_if(|f| *f == kind).is_some();
    match after {
        _ if fails => {}
        Some(id) => drop(world.vms.insert(id, vm)),
        None => drop(world.vms.remove(&vmid)),
    }
    if rest.first() == Some(&"firewall") || method == "PUT" && kind == "qmconfig" {
        return Ok(Value::Null);
    }
    let exit = if fails { "out of space" } else { "OK" };
    Ok(task(world, kind, after.unwrap_or(vmid), exit))
}

fn task(world: &mut World, kind: &str, vmid: u32, exit: &str) -> Value {
    let id = format!(
        "UPID:pve1:{:08X}:0000A1B2:6A3F0000:{kind}:{vmid}:orris@pve!agent:",
        world.tasks.len()
    );
    world.tasks.insert(id.clone(), (exit.into(), vmid));
    id.into()
}
