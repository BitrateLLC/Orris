//! The whole agent between a fake panel and a fake Proxmox VE.

mod common;

use common::{Agent, Setup, failed, job, network, spec, succeeded};
use serde_json::json;
use thorn_idc_protocol::*;

#[tokio::test]
async fn creates_a_machine_once() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    let hello = panel.hello().await;
    assert_eq!(hello.pve_version.as_deref(), Some("9.1.2"));
    assert_eq!(hello.firewall_enabled, Some(true));

    let create = job("j1", 1001, Action::Create(spec()));
    let machine = succeeded(panel.run(&create).await).machine.unwrap();
    assert!(machine.running);
    assert_eq!((machine.cores, machine.memory_mb), (2, 2048));
    assert_eq!(machine.disk_gb, 20);
    {
        let world = s.pve.world();
        let vm = &world.vms[&1001];
        assert_eq!(vm.config["description"], "thorn-instance: instance-1001");
        assert_eq!(vm.config["tags"], "thorn");
        assert_eq!(vm.config["ipconfig0"], "ip=192.0.2.10/24,gw=192.0.2.1");
        assert_eq!(vm.config["cipassword"], "s3cret & more");
        assert_eq!(
            vm.config["sshkeys"],
            "ssh%2Ded25519%20AAAA%2B%2F%3D%20me%40home"
        );
        assert_eq!(
            vm.config["net0"],
            "virtio=BC:24:11:00:00:01,bridge=vmbr0,firewall=1,rate=11.921"
        );
        assert_eq!(vm.firewall["ipfilter"], "1");
        assert!(vm.ipset.as_ref().unwrap().iter().eq(["192.0.2.10"]));
        assert_eq!(world.last("POST", "/900/clone")["storage"], "local-lvm");
    }

    // The same job again brings the same outcome and changes nothing.
    assert_eq!(succeeded(panel.run(&create).await).machine, Some(machine));
    // Another one for the same instance is a mistake.
    let again = job("j2", 1001, Action::Create(spec()));
    assert_eq!(failed(panel.run(&again).await), ErrorCode::AlreadyExists);
    assert_eq!(s.pve.world().count("POST", "/clone"), 1);

    // Nothing of a finished job's password stays behind.
    let record = std::fs::read_to_string(s.state_file("jobs/j1.json")).unwrap();
    assert!(!record.contains("s3cret"), "{record}");
}

#[tokio::test]
async fn goes_on_after_a_crash() {
    let s = Setup::new().await;
    let agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    s.pve.world().hold = true;
    let create = job("j1", 1001, Action::Create(spec()));
    panel.send_job(&create).await;
    panel.reaches("j1", Step::Cloning).await;
    s.pve.wait_for(|w| w.vms.contains_key(&1001)).await;
    // The id of the task is written down right after the answer.
    let file = s.state_file("jobs/j1.json");
    while !std::fs::read_to_string(&file).unwrap().contains("UPID") {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    drop(agent);

    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    assert_eq!(panel.hello().await.unfinished_jobs, ["j1"]);
    panel.send_job(&create).await;
    s.pve.world().hold = false;
    assert!(succeeded(panel.outcome("j1").await).warning.is_none());
    assert_eq!(s.pve.world().count("POST", "/clone"), 1);
}

#[tokio::test]
async fn repeats_an_outcome_until_it_is_acknowledged() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    panel
        .send_job(&job("j1", 1001, Action::Create(spec())))
        .await;
    let first = panel.outcome("j1").await;
    drop(panel); // before the panel could store it

    let mut panel = s.panel.accept().await;
    assert_eq!(panel.outcome("j1").await, first);
}

#[tokio::test]
async fn leaves_machines_of_others_alone() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    succeeded(panel.run(&job("j1", 1001, Action::Create(spec()))).await);

    // Made by hand, and that of another customer.
    let by_hand = job("j2", 500, Action::Destroy);
    assert_eq!(failed(panel.run(&by_hand).await), ErrorCode::NotManaged);
    let mut foreign = job("j3", 1001, Action::Destroy);
    foreign.instance = "instance-2".into();
    assert_eq!(failed(panel.run(&foreign).await), ErrorCode::NotManaged);
    foreign.id = "j4".into();
    foreign.action = Action::Reinstall(spec());
    assert_eq!(failed(panel.run(&foreign).await), ErrorCode::IdTaken);
    let template = job("j5", 900, Action::Destroy);
    assert_eq!(failed(panel.run(&template).await), ErrorCode::IdTaken);
    assert_eq!(s.pve.world().vms.len(), 3);

    // Its own goes, and going twice is fine.
    for id in ["j6", "j7"] {
        let result = succeeded(panel.run(&job(id, 1001, Action::Destroy)).await);
        assert_eq!(result.machine, None);
    }
    assert_eq!(s.pve.world().vms.len(), 2);
}

#[tokio::test]
async fn a_suspended_machine_stays_off() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    succeeded(panel.run(&job("j1", 1001, Action::Create(spec()))).await);

    let off = succeeded(panel.run(&job("j2", 1001, Action::Suspend)).await);
    let off = off.machine.unwrap();
    assert!(off.suspended && !off.running);
    assert_eq!(s.pve.world().vms[&1001].config["onboot"], "0");
    for (id, action) in [
        ("j3", Action::Start),
        ("j4", Action::Reboot),
        ("j5", Action::Reset),
        ("j6", Action::Reinstall(spec())),
    ] {
        let state = panel.run(&job(id, 1001, action)).await;
        assert_eq!(failed(state), ErrorCode::Suspended, "{id}");
    }

    let on = succeeded(panel.run(&job("j7", 1001, Action::Unsuspend)).await);
    let on = on.machine.unwrap();
    assert!(!on.suspended && on.running);
    assert_eq!(s.pve.world().vms[&1001].config["tags"], "thorn");
}

#[tokio::test]
async fn changes_size_network_and_password() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    succeeded(panel.run(&job("j1", 1001, Action::Create(spec()))).await);

    let resize = |id, disk_gb| {
        let spec = ResizeSpec {
            cores: Some(4),
            memory_mb: None,
            disk_gb: Some(disk_gb),
        };
        job(id, 1001, Action::Resize(spec))
    };
    assert_eq!(
        failed(panel.run(&resize("j2", 10)).await),
        ErrorCode::Invalid
    );
    assert_eq!(s.pve.world().vms[&1001].config["cores"], "2");
    let machine = succeeded(panel.run(&resize("j3", 40)).await).machine;
    let machine = machine.unwrap();
    assert_eq!((machine.cores, machine.memory_mb), (4, 2048));
    assert_eq!(machine.disk_gb, 40);

    let mut net = network("192.0.2.20/24");
    net.rate_mbps = None;
    net.nameservers.clear();
    net.extra_ips = vec!["198.51.100.9/29".parse().unwrap()];
    net.ipv6 = Some(Address {
        address: "2001:db8::20/64".parse().unwrap(),
        gateway: None,
    });
    let result = succeeded(panel.run(&job("j4", 1001, Action::SetNetwork(net))).await);
    assert!(result.reboot_required);
    {
        let world = s.pve.world();
        let vm = &world.vms[&1001];
        assert!(!vm.config["net0"].as_str().unwrap().contains("rate"));
        assert!(!vm.config.contains_key("nameserver"));
        let allowed = vm.ipset.as_ref().unwrap().iter();
        assert!(allowed.eq([
            "192.0.2.20",
            "198.51.100.8/29",
            "2001:db8::20",
            "fe80::be24:11ff:fe00:1",
        ]));
    }

    for (id, guest_agent) in [("j5", true), ("j6", false)] {
        s.pve.world().guest_agent = guest_agent;
        let password = Secret("new".into());
        let state = panel
            .run(&job(id, 1001, Action::SetPassword { password }))
            .await;
        assert_eq!(succeeded(state).reboot_required, !guest_agent);
    }
}

#[tokio::test]
async fn a_rollback_keeps_what_was_paid_for() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    succeeded(panel.run(&job("j1", 1001, Action::Create(spec()))).await);
    let name = "before".to_string();
    let snapshot = Action::CreateSnapshot {
        name: name.clone(),
        description: String::new(),
    };
    let result = succeeded(panel.run(&job("j2", 1001, snapshot)).await);
    assert_eq!(result.snapshots.len(), 1);
    let bigger = ResizeSpec {
        cores: Some(8),
        memory_mb: Some(8192),
        disk_gb: Some(80),
    };
    succeeded(panel.run(&job("j3", 1001, Action::Resize(bigger))).await);
    let net = Action::SetNetwork(network("192.0.2.30/24"));
    succeeded(panel.run(&job("j4", 1001, net)).await);

    let back = Action::RollbackSnapshot { name: name.clone() };
    let machine = succeeded(panel.run(&job("j5", 1001, back)).await).machine;
    let machine = machine.unwrap();
    assert!(machine.running);
    assert_eq!((machine.cores, machine.memory_mb), (8, 8192));
    assert_eq!(machine.disk_gb, 80);
    let ip = s.pve.world().vms[&1001].config["ipconfig0"].clone();
    assert_eq!(ip, "ip=192.0.2.30/24,gw=192.0.2.1");

    let delete = Action::DeleteSnapshot { name };
    let result = succeeded(panel.run(&job("j6", 1001, delete)).await);
    assert!(result.snapshots.is_empty());
}

#[tokio::test]
async fn failures_leave_nothing_half_done() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;

    // The copy fails; so does a later step, which leaves an unfinished machine behind.
    s.pve.world().fail = Some("qmclone");
    let state = panel.run(&job("j1", 1001, Action::Create(spec()))).await;
    let JobState::Failed { error } = state else {
        panic!("{state:?}")
    };
    assert_eq!(error.message, "out of space");
    s.pve.world().fail = Some("resize");
    let state = panel.run(&job("j2", 1001, Action::Create(spec()))).await;
    assert_eq!(failed(state), ErrorCode::Pve);
    let state = panel.run(&job("j3", 1001, Action::Start)).await;
    assert_eq!(failed(state), ErrorCode::Invalid);
    // A new attempt clears it away.
    succeeded(panel.run(&job("j4", 1001, Action::Create(spec()))).await);

    // Nothing is deleted for a system that is not there.
    let mut wrong = spec();
    wrong.template = "debian-99".into();
    let state = panel.run(&job("j5", 1001, Action::Reinstall(wrong))).await;
    assert_eq!(failed(state), ErrorCode::NotFound);
    assert!(s.pve.world().vms[&1001].running);

    let state = panel.run(&job("j6", 1001, Action::Reinstall(spec()))).await;
    assert!(succeeded(state).machine.unwrap().running);
    assert_eq!(s.pve.world().count("DELETE", "/qemu/1001"), 2);
}

#[tokio::test]
async fn refuses_what_it_does_not_understand() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    let unknown = json!({
        "type": "job", "id": "j1", "instance": "i", "vmid": 1001,
        "action": { "kind": "teleport" },
    });
    panel.send_raw(&unknown.to_string()).await;
    assert_eq!(failed(panel.outcome("j1").await), ErrorCode::Unsupported);

    panel.send_job(&job("../../x", 1001, Action::Start)).await;
    assert_eq!(failed(panel.outcome("../../x").await), ErrorCode::Invalid);

    let mut sly = spec();
    sly.network.bridge = "vmbr0,firewall=0".into();
    let state = panel.run(&job("j2", 1001, Action::Create(sly))).await;
    assert_eq!(failed(state), ErrorCode::Invalid);
}

#[tokio::test]
async fn reports_offers_and_traffic() {
    let s = Setup::new().await;
    let agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    let inventory = panel
        .find(|m| match m {
            AgentMessage::Inventory(i) => Some(i),
            _ => None,
        })
        .await;
    assert_eq!(inventory.templates[0].name, "debian-12");
    assert_eq!(inventory.templates[0].disk_gb, 3);
    assert_eq!(inventory.storages.len(), 1);
    assert_eq!(inventory.bridges[0].name, "vmbr0");
    let storage = inventory.templates[0].storage.as_deref();
    assert_eq!(storage, Some("local-lvm"));
    assert_eq!(inventory.backup_storages[0].name, "nas");
    assert_eq!(inventory.isos[0].id, "local:iso/rescue.iso");
    let containers = &inventory.container_templates;
    assert_eq!(containers[0].id, "local:vztmpl/debian-12.tar.zst");

    succeeded(panel.run(&job("j1", 1001, Action::Create(spec()))).await);
    let used = |s: &Setup, uptime, netin, netout| {
        let mut world = s.pve.world();
        let vm = world.vms.get_mut(&1001).unwrap();
        (vm.uptime, vm.netin, vm.netout) = (uptime, netin, netout);
    };
    let has = |rx, tx| {
        move |r: &Report| {
            let i = r.instances.iter().find(|i| i.vmid == 1001);
            i.is_some_and(|i| (i.rx_bytes, i.tx_bytes) == (rx, tx))
        }
    };
    used(&s, 100, 1000, 10);
    let report = panel.report_where(has(1000, 10)).await;
    assert_eq!(report.instances.len(), 1); // not the one made by hand
    assert_eq!(report.instances[0].instance, "instance-1001");
    assert_eq!(report.nodes[0].cpus, 32);

    // The machine restarts and the agent, too.
    used(&s, 5, 200, 1);
    panel.report_where(has(1200, 11)).await;
    drop(agent);
    used(&s, 50, 700, 4);
    let _agent = Agent::start(&s.config);
    s.panel.accept().await.report_where(has(1700, 14)).await;
}

#[tokio::test]
async fn answers_who_waits_at_a_page() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    succeeded(panel.run(&job("j1", 1001, Action::Create(spec()))).await);

    let metrics = Question::Metrics { span: Span::Day };
    panel.ask("m1", 1001, metrics).await;
    let Ok(Reply::Metrics { points }) = panel.answer("m1").await else {
        panic!()
    };
    let off = Point {
        at: 60,
        ..Point::default()
    };
    let on = Point {
        at: 120,
        cpu: Some(0.25),
        memory_used: Some(1000.5),
        net_in: Some(10.0),
        net_out: Some(20.5),
        disk_read: Some(0.0),
        disk_write: Some(7.0),
    };
    assert_eq!(points, [off, on]);

    // The screen comes on a connection of its own.
    panel.ask("c1", 1001, Question::Console).await;
    let mut screen = s.panel.accept_at(&format!("{CONSOLE_PATH}c1")).await;
    let password = Secret("8chars!~".into());
    assert_eq!(panel.answer("c1").await, Ok(Reply::Console { password }));
    assert_eq!(screen.bytes().await.unwrap(), b"RFB 003.008\n");
    screen.send_bytes(b"key").await;
    assert_eq!(screen.bytes().await.unwrap(), b"key");
    screen.send_bytes(b"bye").await;
    assert_eq!(screen.bytes().await, None);

    // Nobody sees machines of others, or gets the agent to call elsewhere.
    for (id, vmid) in [("x1", 500), ("x2", 7)] {
        for question in [metrics, Question::Console] {
            panel.ask(id, vmid, question).await;
            assert!(panel.answer(id).await.is_err());
        }
    }
    panel.ask("../x", 1001, Question::Console).await;
    let error = panel.answer("../x").await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Invalid);
}

fn rule(accept: bool, proto: Proto, ports: &str, source: &str) -> Rule {
    Rule {
        accept,
        proto,
        ports: (!ports.is_empty()).then(|| ports.into()),
        source: (!source.is_empty()).then(|| source.parse().unwrap()),
    }
}

#[tokio::test]
async fn limits_and_firewall_follow_the_panel() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    let hello = panel.hello().await;
    assert!(hello.features.iter().any(|f| f == UPGRADE));
    let mut spec = spec();
    spec.limits = Limits {
        cpu: Some(0.5),
        disk_iops: Some(500),
        disk_mbps: None,
    };
    spec.firewall.block_smtp = true;
    succeeded(panel.run(&job("j1", 1001, Action::Create(spec))).await);
    {
        let mut world = s.pve.world();
        let vm = world.vms.get_mut(&1001).unwrap();
        assert_eq!(vm.config["cpulimit"], "0.5");
        let disk = vm.config["scsi0"].as_str().unwrap();
        assert!(disk.ends_with("size=20G,iops_rd=500,iops_wr=500"), "{disk}");
        assert_eq!(vm.rules.len(), 1);
        assert_eq!(
            (&vm.rules[0]["type"], &vm.rules[0]["dport"]),
            (&json!("out"), &json!("25"))
        );
        assert_eq!(vm.firewall["policy_in"], "ACCEPT");
        // Somebody adds a rule by hand.
        let by_hand = json!({ "type": "in", "action": "DROP", "comment": "mine" });
        vm.rules.push(by_hand.as_object().unwrap().clone());
    }

    let firewall = Firewall {
        block_smtp: false,
        closed: true,
        rules: vec![
            rule(false, Proto::Tcp, "22", "192.0.2.0/24"),
            rule(true, Proto::Tcp, "22,80", ""),
            rule(true, Proto::Icmp, "", ""),
        ],
    };
    let set = |id| job(id, 1001, Action::SetFirewall(firewall.clone()));
    for id in ["j2", "j3"] {
        succeeded(panel.run(&set(id)).await);
        let world = s.pve.world();
        let vm = &world.vms[&1001];
        let seen: Vec<_> = vm
            .rules
            .iter()
            .map(|r| (r["action"].clone(), r.get("proto").cloned()))
            .collect();
        let of = |action: &str, proto: Option<&str>| (json!(action), proto.map(|p| json!(p)));
        assert_eq!(
            seen,
            [
                of("DROP", Some("tcp")),
                of("ACCEPT", Some("tcp")),
                of("ACCEPT", Some("icmp")),
                of("ACCEPT", Some("ipv6-icmp")),
                of("DROP", None),
            ]
        );
        assert_eq!(vm.firewall["policy_in"], "DROP");
    }
    // A new address does not open it again.
    let net = Action::SetNetwork(network("192.0.2.31/24"));
    succeeded(panel.run(&job("j4", 1001, net)).await);
    assert_eq!(s.pve.world().vms[&1001].firewall["policy_in"], "DROP");

    let free = Action::SetLimits(Limits::default());
    succeeded(panel.run(&job("j5", 1001, free)).await);
    let config = s.pve.world().vms[&1001].config.clone();
    assert!(!config.contains_key("cpulimit"));
    assert!(!config["scsi0"].as_str().unwrap().contains("iops"));
    let bad = Firewall {
        rules: vec![rule(true, Proto::Tcp, "ssh", "")],
        ..Firewall::default()
    };
    let state = panel.run(&job("j6", 1001, Action::SetFirewall(bad))).await;
    assert_eq!(failed(state), ErrorCode::Invalid);
}

#[tokio::test]
async fn backups_bring_the_disk_back_and_nothing_else() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    succeeded(panel.run(&job("j1", 1001, Action::Create(spec()))).await);
    let foreign = s.pve.world().vms[&500].clone();
    let foreign = (
        "nas:backup/other.zst".to_string(),
        "by hand".to_string(),
        foreign,
    );
    s.pve.world().backups.push(foreign);

    let backup = |id, keep| {
        let storage = "nas".to_string();
        job(id, 1001, Action::CreateBackup { storage, keep })
    };
    let one = succeeded(panel.run(&backup("j2", None)).await)
        .backups
        .unwrap();
    assert_eq!((one.len(), one[0].bytes), (1, 7));
    succeeded(panel.run(&backup("j3", Some(2))).await);
    let two = succeeded(panel.run(&backup("j4", Some(2))).await)
        .backups
        .unwrap();
    assert_eq!(two.len(), 2);
    assert!(two.iter().all(|b| b.id != one[0].id));

    let bigger = ResizeSpec {
        cores: Some(8),
        memory_mb: None,
        disk_gb: Some(80),
    };
    succeeded(panel.run(&job("j5", 1001, Action::Resize(bigger))).await);
    let limits = Limits {
        disk_mbps: Some(50),
        ..Limits::default()
    };
    succeeded(panel.run(&job("j6", 1001, Action::SetLimits(limits))).await);
    let restore = |id, backup: &str| {
        let backup = backup.to_string();
        job(id, 1001, Action::RestoreBackup { id: backup })
    };
    let other = panel.run(&restore("j7", "nas:backup/other.zst")).await;
    assert_eq!(failed(other), ErrorCode::NotFound);
    let machine = succeeded(panel.run(&restore("j8", &two[0].id)).await).machine;
    let machine = machine.unwrap();
    assert!(machine.running);
    assert_eq!((machine.cores, machine.disk_gb), (8, 80));
    let disk = s.pve.world().vms[&1001].config["scsi0"].clone();
    assert!(disk.as_str().unwrap().contains("mbps_rd=50"), "{disk}");

    let delete = Action::DeleteBackup {
        id: two[0].id.clone(),
    };
    let left = succeeded(panel.run(&job("j9", 1001, delete)).await).backups;
    assert_eq!(left.unwrap().len(), 1);
    // With the machine go its backups, but not those of others.
    succeeded(panel.run(&job("j10", 1001, Action::Destroy)).await);
    assert_eq!(s.pve.world().backups.len(), 1);
}

#[tokio::test]
async fn a_rescue_ends_where_it_began() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    succeeded(panel.run(&job("j1", 1001, Action::Create(spec()))).await);
    let before = s.pve.world().vms[&1001].config.clone();

    let iso = "local:iso/rescue.iso".to_string();
    let start = |id| job(id, 1001, Action::StartRescue { iso: iso.clone() });
    for id in ["j2", "j3"] {
        let machine = succeeded(panel.run(&start(id)).await).machine.unwrap();
        assert!(machine.rescue && machine.running);
        let config = s.pve.world().vms[&1001].config.clone();
        assert_eq!(config["ide0"], "local:iso/rescue.iso,media=cdrom");
        assert_eq!(config["boot"], "order=ide0");
    }
    panel
        .report_where(|r| r.instances.iter().any(|i| i.rescue))
        .await;
    let snapshot = Action::CreateSnapshot {
        name: "now".into(),
        description: String::new(),
    };
    let state = panel.run(&job("j4", 1001, snapshot)).await;
    assert_eq!(failed(state), ErrorCode::Invalid);

    let machine = succeeded(panel.run(&job("j5", 1001, Action::EndRescue)).await).machine;
    assert!(!machine.unwrap().rescue);
    assert_eq!(s.pve.world().vms[&1001].config, before);
    let iso = "local:iso/../../etc/passwd".to_string();
    let state = panel
        .run(&job("j6", 1001, Action::StartRescue { iso }))
        .await;
    assert_eq!(failed(state), ErrorCode::Invalid);
}

#[tokio::test]
async fn moves_to_another_node() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    succeeded(panel.run(&job("j1", 1001, Action::Create(spec()))).await);
    let to = |id| {
        job(
            id,
            1001,
            Action::Migrate {
                node: "pve2".into(),
            },
        )
    };
    for id in ["j2", "j3"] {
        let machine = succeeded(panel.run(&to(id)).await).machine.unwrap();
        assert_eq!((machine.node.as_str(), machine.running), ("pve2", true));
    }
    let world = s.pve.world();
    assert_eq!(world.count("POST", "/migrate"), 1);
    assert_eq!(world.last("POST", "/migrate")["online"], "1");
}

#[tokio::test]
async fn runs_containers_too() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    let mut spec = spec();
    spec.container = true;
    spec.template = "local:vztmpl/debian-12.tar.zst".into();
    spec.limits.cpu = Some(1.5);
    let machine = succeeded(
        panel
            .run(&job("j1", 1002, Action::Create(spec.clone())))
            .await,
    );
    let machine = machine.machine.unwrap();
    assert!(machine.running);
    assert_eq!((machine.cores, machine.disk_gb), (2, 20));
    assert_eq!(machine.mac.as_deref(), Some(common::pve::MAC));
    {
        let world = s.pve.world();
        let vm = &world.vms[&1002];
        assert_eq!(vm.config["description"], "thorn-instance: instance-1002");
        assert_eq!(vm.config["cpulimit"], "1.5");
        assert!(vm.ipset.as_ref().unwrap().contains("192.0.2.10"));
        let sent = world.last("POST", "/lxc");
        assert_eq!(sent["password"], "s3cret & more");
        assert_eq!(sent["rootfs"], "local-lvm:20");
    }

    let net = Action::SetNetwork(network("192.0.2.40/24"));
    succeeded(panel.run(&job("j2", 1002, net)).await);
    let net0 = s.pve.world().vms[&1002].config["net0"].clone();
    let net0 = net0.as_str().unwrap();
    assert!(
        net0.contains("ip=192.0.2.40/24") && net0.contains(common::pve::MAC),
        "{net0}"
    );
    let bigger = ResizeSpec {
        cores: Some(4),
        memory_mb: Some(4096),
        disk_gb: Some(40),
    };
    let machine = succeeded(panel.run(&job("j3", 1002, Action::Resize(bigger))).await);
    assert_eq!(machine.machine.unwrap().disk_gb, 40);
    succeeded(panel.run(&job("j4", 1002, Action::Reset)).await);
    let password = Secret("new".into());
    let state = panel
        .run(&job("j5", 1002, Action::SetPassword { password }))
        .await;
    assert_eq!(failed(state), ErrorCode::Unsupported);
    panel
        .report_where(|r| r.instances.iter().any(|i| i.vmid == 1002))
        .await;

    // Only what the screen needs of the ticket gets out.
    panel.ask("c1", 1002, Question::Console).await;
    let _screen = s.panel.accept_at(&format!("{CONSOLE_PATH}c1")).await;
    let password = Secret("PVEVNC:6".into());
    assert_eq!(panel.answer("c1").await, Ok(Reply::Console { password }));

    spec.template = "local:vztmpl/gone.tar.zst".into();
    let state = panel
        .run(&job("j6", 1002, Action::Reinstall(spec.clone())))
        .await;
    assert_eq!(failed(state), ErrorCode::NotFound);
    assert!(s.pve.world().vms[&1002].running);
    spec.template = "local:vztmpl/debian-12.tar.zst".into();
    succeeded(panel.run(&job("j7", 1002, Action::Reinstall(spec))).await);
    succeeded(panel.run(&job("j8", 1002, Action::Destroy)).await);
    assert!(!s.pve.world().vms.contains_key(&1002));
}

#[tokio::test]
async fn leaves_a_note_for_an_upgrade() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    for version in ["v9.9.9; reboot", "v0.3.0"] {
        let ask = json!({ "type": "upgrade", "version": version });
        panel.send_raw(&ask.to_string()).await;
    }
    let file = s.state_file("upgrade-request");
    for _ in 0..500 {
        if let Ok(note) = std::fs::read_to_string(&file) {
            assert_eq!(note, "v0.3.0");
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("no note");
}
