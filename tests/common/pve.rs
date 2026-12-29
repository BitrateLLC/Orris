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
    pub firewall: HashMap<String, String>,
    /// Name, config at that time.
    pub snapshots: Vec<(String, Map<String, Value>)>,
    pub rules: Vec<Map<String, Value>>,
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
    /// The next task of this kind fails.
    pub fail: Option<&'static str>,
    pub guest_agent: bool,
    /// Id, notes and the machine at that time.
    pub backups: Vec<(String, String, Vm)>,
    /// Task ids and how they end; machines being copied keep their lock until then.
    tasks: HashMap<String, (String, u32)>,
}

impl World {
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
    let answer = if authorized {
        let mut world = pve.world();
        world.requests.push(Request {
            method: method.to_string(),
            path: path.clone(),
            params: params.clone(),
        });
        let decoded = percent_encoding::percent_decode_str(&path).decode_utf8_lossy();
        let parts: Vec<&str> = decoded.split('/').skip(1).collect();
        answer(&mut world, method.as_str(), &parts, &params)
    } else {
        Err((401, "invalid token value!"))
    };
    match answer {
        Ok(data) => Json(json!({ "data": data })).into_response(),
        Err((status, reason)) => {
            // As the real one does: the explanation is in the status line.
            let mut response = Json(json!({ "data": null })).into_response();
            *response.status_mut() = StatusCode::from_u16(status).unwrap();
            let reason = hyper::ext::ReasonPhrase::from_static(reason.as_bytes());
            response.extensions_mut().insert(reason);
            response
        }
    }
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
        ("GET", ["cluster", "firewall", "options"]) => Ok(json!({ "enable": 1 })),
        ("GET", ["cluster", "resources"]) => Ok(resources(world, params.get("type"))),
        ("GET", ["nodes", _, "network"]) => Ok(json!([{ "iface": "vmbr0", "type": "bridge" }])),
        ("GET", ["nodes", _, "tasks", id, "status"]) => {
            let hold = world.hold;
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
        ("GET", ["nodes", _, "storage", storage, "content"]) => {
            let file = |id: &str| json!([{ "volid": id }]);
            Ok(match (*storage, params["content"].as_str()) {
                ("local", "iso") => file("local:iso/rescue.iso"),
                ("local", "vztmpl") => file("local:vztmpl/debian-12.tar.zst"),
                ("nas", "backup") => {
                    let list = world.backups.iter().enumerate();
                    let list = list.map(|(n, (id, notes, _))| {
                        json!({ "volid": id, "notes": notes, "ctime": n, "size": 7 })
                    });
                    json!(list.collect::<Vec<_>>())
                }
                _ => return Err((500, "no such storage")),
            })
        }
        ("DELETE", ["nodes", _, "storage", "nas", "content", id @ ..]) => {
            let id = id.join("/");
            world.backups.retain(|(b, ..)| *b != id);
            Ok(Value::Null)
        }
        ("POST", ["nodes", _, "vzdump"]) => {
            assert_eq!(params["remove"], "0");
            let vmid = params["vmid"].parse().unwrap();
            let id = format!("{}:backup/{}.zst", params["storage"], world.requests.len());
            let vm = world.vms[&vmid].clone();
            world
                .backups
                .push((id, params["notes-template"].clone(), vm));
            Ok(task(world, "vzdump", vmid, "OK"))
        }
        ("POST", ["nodes", node, kind @ ("qemu" | "lxc")]) => {
            let vmid = params["vmid"].parse().unwrap();
            let archive = params.get("archive").or(params.get("ostemplate"));
            let backup = world.backups.iter().find(|(id, ..)| Some(id) == archive);
            if let Some((_, _, then)) = backup.cloned() {
                if world.vms[&vmid].running {
                    return Err((500, "unable to restore VM - VM is running"));
                }
                if !params.contains_key("allow-identity-mismatch") {
                    return Err((400, "different uid; use 'allow-identity-mismatch' to go on"));
                }
                let vm = Vm {
                    running: false,
                    snapshots: Vec::new(),
                    ..then
                };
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
        list.push(json!({
            "type": if vm.container { "lxc" } else { "qemu" }, "vmid": vmid, "node": vm.node, "name": vm.config.get("name"),
            "template": vm.config.get("template").unwrap_or(&json!(0)),
            "tags": vm.config.get("tags"),
            "status": if vm.running { "running" } else { "stopped" },
            "maxdisk": 3u64 << 30, "cpu": 0.5, "mem": 1000,
            "uptime": vm.uptime, "netin": vm.netin, "netout": vm.netout,
        }));
    }
    if kind.is_none_or(|k| k == "storage") {
        list.push(json!({
            "type": "node", "node": "pve1", "status": "online", "uptime": 99, "cpu": 0.25,
            "maxcpu": 32, "mem": 1, "maxmem": 8u64 << 30,
        }));
        for (storage, content) in [
            ("local-lvm", "images,rootdir"),
            ("local", "iso,vztmpl"),
            ("nas", "backup"),
        ] {
            list.push(json!({
                "type": "storage", "storage": storage, "node": "pve1", "content": content,
                "plugintype": "lvmthin", "shared": 0, "disk": 10u64 << 30, "maxdisk": 100u64 << 30,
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
        ("GET", ["pending"]) => return Ok(json!([{ "key": "cores", "value": 1 }])),
        ("GET", ["status", "current"]) => {
            return Ok(json!({ "status": if vm.running { "running" } else { "stopped" } }));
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
            let sets = vm.ipset.iter().map(|_| json!({ "name": "ipfilter-net0" }));
            return Ok(json!(sets.collect::<Vec<_>>()));
        }
        ("GET", ["firewall", "ipset", "ipfilter-net0"]) => {
            let list = vm.ipset.iter().flatten().map(|c| json!({ "cidr": c }));
            return Ok(json!(list.collect::<Vec<_>>()));
        }
        ("POST", ["firewall", "ipset"]) => vm.ipset = Some(BTreeSet::new()),
        ("POST", ["firewall", "ipset", _]) => {
            vm.ipset.as_mut().unwrap().insert(get("cidr"));
        }
        ("DELETE", ["firewall", "ipset", _, cidr @ ..]) => {
            assert!(vm.ipset.as_mut().unwrap().remove(&cidr.join("/")));
        }
        ("GET", ["firewall", "rules"]) => {
            let list = vm.rules.iter().enumerate().map(|(pos, rule)| {
                let mut rule = rule.clone();
                rule.insert("pos".into(), pos.into());
                rule
            });
            return Ok(json!(list.collect::<Vec<_>>()));
        }
        ("POST", ["firewall", "rules"]) => {
            let rule = params.iter().map(|(k, v)| (k.clone(), json!(v)));
            vm.rules.insert(0, rule.collect());
        }
        ("DELETE", ["firewall", "rules", pos]) => {
            vm.rules.remove(pos.parse().unwrap());
        }
        ("POST", ["migrate"]) => {
            kind = "qmigrate";
            vm.node = get("target");
        }
        ("PUT", ["firewall", "options"]) => vm.firewall.extend(params.clone()),
        ("POST", ["agent", "set-user-password"]) => {
            return if world.guest_agent {
                Ok(json!({ "result": {} }))
            } else {
                Err((500, "QEMU guest agent is not running"))
            };
        }
        ("POST" | "PUT", ["config"]) => {
            assert_eq!(method == "PUT", vm.container);
            for (key, value) in params {
                if key == "delete" {
                    for key in value.split(',') {
                        vm.config.remove(key);
                    }
                } else {
                    vm.config.insert(key.clone(), value.clone().into());
                }
            }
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
            vm.running = false;
        }
        ("POST", ["clone"]) => {
            kind = "qmclone";
            let id = get("newid").parse().unwrap();
            if world.vms.contains_key(&id) {
                return Err((500, "unable to create VM: config file already exists"));
            }
            vm.config.remove("template");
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
        "UPID:pve1:{:08X}:{kind}:{vmid}:orris@pve!agent:",
        world.tasks.len()
    );
    world.tasks.insert(id.clone(), (exit.into(), vmid));
    id.into()
}
