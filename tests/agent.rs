//! The whole agent between a fake panel and a fake Proxmox VE.

mod common;

use common::{Agent, Setup, failed, job, network, panel, pve, spec, succeeded};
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

    // A name becomes a part of a path, or of a setting with commas.
    let mut climbs = spec();
    climbs.node = "..".into();
    let mut sly = spec();
    sly.container = true;
    sly.template = "local:vztmpl/debian-12.tar.zst".into();
    sly.storage = Some("local,mp=/etc".into());
    let mut above = sly.clone();
    above.storage = Some("local".into());
    above.template = "..:vztmpl/x".into();
    for (id, spec) in [("j3", climbs), ("j4", sly), ("j5", above)] {
        let state = panel.run(&job(id, 1001, Action::Create(spec))).await;
        assert_eq!(failed(state), ErrorCode::Invalid, "{id}");
    }
    succeeded(panel.run(&job("j6", 1001, Action::Create(spec()))).await);
    let node = "..".to_string();
    let state = panel.run(&job("j7", 1001, Action::Migrate { node })).await;
    assert_eq!(failed(state), ErrorCode::Invalid);
    let backup = Action::CreateBackup {
        storage: "..".into(),
        keep: None,
        data: false,
    };
    let state = panel.run(&job("j8", 1001, backup)).await;
    assert_eq!(failed(state), ErrorCode::Invalid);
}

/// Someone may switch the firewall off long after the agent said that it is on.
#[tokio::test]
async fn tells_when_the_firewall_goes_off() {
    let mut s = Setup::new().await;
    s.config.report_every = std::time::Duration::from_millis(10);
    s.pve.world().firewall_stopped = vec!["pve3"]; // which is offline
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    assert_eq!(panel.hello().await.firewall_enabled, Some(true));
    let mut says = async |on: bool| {
        let hello = |m| match m {
            AgentMessage::Hello(h) => Some(h.firewall_enabled),
            _ => None,
        };
        assert_eq!(panel.find(hello).await, Some(on));
    };
    s.pve.world().firewall_off = true;
    says(false).await;
    s.pve.world().firewall_off = false;
    says(true).await;
    s.pve.world().firewall_stopped = vec!["pve2"];
    says(false).await;
}

/// One customer with many windows must not keep the others from their screens.
#[tokio::test]
async fn a_machine_has_only_so_many_screens() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    // The places are counted for the whole program, so this id is only used here.
    for vmid in [1071, 1072] {
        let create = job(&format!("j{vmid}"), vmid, Action::Create(spec()));
        succeeded(panel.run(&create).await);
    }
    let mut screens = Vec::new();
    for n in 0..4 {
        let id = format!("c{n}");
        panel.ask(&id, 1071, Question::Console).await;
        screens.push(s.panel.accept_at(&format!("{CONSOLE_PATH}{id}")).await);
        assert!(panel.answer(&id).await.is_ok());
    }
    panel.ask("c4", 1071, Question::Console).await;
    assert!(panel.answer("c4").await.is_err());
    panel.ask("c5", 1072, Question::Console).await;
    screens.push(s.panel.accept_at(&format!("{CONSOLE_PATH}c5")).await);
    assert!(panel.answer("c5").await.is_ok());

    // With one closed there is room again.
    assert_eq!(screens[0].bytes().await.unwrap(), b"RFB 003.008\n");
    screens[0].send_bytes(b"bye").await;
    assert_eq!(screens[0].bytes().await, None);
    let mut tries = 0;
    loop {
        let id = format!("d{tries}");
        panel.ask(&id, 1071, Question::Console).await;
        let path = format!("{CONSOLE_PATH}{id}");
        let come = s.panel.accept_at(&path);
        tokio::select! {
            screen = come => { screens.push(screen); break; }
            answer = panel.answer(&id) => assert!(answer.is_err() && tries < 100),
        }
        tries += 1;
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// As when an upgrade is taken back: the older version does not know everything in the files.
#[tokio::test]
async fn starts_with_files_it_cannot_read() {
    let s = Setup::new().await;
    let agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    succeeded(panel.run(&job("j1", 1001, Action::Create(spec()))).await);
    drop(agent);
    std::fs::write(s.state_file("traffic.json"), "{").unwrap();
    std::fs::write(s.state_file("jobs/j2.json"), "{}").unwrap();

    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    // It may have run already, so it does not run now.
    let state = panel.run(&job("j2", 1001, Action::Destroy)).await;
    assert_eq!(failed(state), ErrorCode::Agent);
    assert!(s.pve.world().vms.contains_key(&1001));
    succeeded(panel.run(&job("j3", 1001, Action::Stop)).await);
    assert!(s.state_file("traffic.bad").exists());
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
    panel.ask("m1", 1001, metrics.clone()).await;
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
        for question in [metrics.clone(), Question::Console] {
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
        // Somebody adds rules by hand, which no customer can get around.
        for (at, action) in [(0, "REJECT"), (2, "DROP")] {
            let by_hand = json!({ "type": "in", "action": action, "comment": "mine" });
            vm.rules.insert(at, by_hand.as_object().unwrap().clone());
        }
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
            .map(|r| {
                assert_ne!(r.get("enable"), Some(&json!("0")));
                (r["action"].clone(), r.get("proto").cloned())
            })
            .collect();
        let of = |action: &str, proto: Option<&str>| (json!(action), proto.map(|p| json!(p)));
        assert_eq!(
            seen,
            [
                of("REJECT", None),
                of("DROP", None),
                of("DROP", Some("tcp")),
                of("ACCEPT", Some("tcp")),
                of("ACCEPT", Some("icmp")),
                of("ACCEPT", Some("ipv6-icmp")),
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
        job(
            id,
            1001,
            Action::CreateBackup {
                storage,
                keep,
                data: false,
            },
        )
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

/// With a backup comes the firewall of its time. The address it allows may be that of
/// another customer by now.
#[tokio::test]
async fn a_restore_leaves_the_firewall_alone() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    let mut old = spec();
    old.firewall.rules = vec![rule(true, Proto::Tcp, "3306", "")];
    succeeded(panel.run(&job("j1", 1001, Action::Create(old))).await);
    {
        // Set by hand, and gone or different later.
        let mut world = s.pve.world();
        let vm = world.vms.get_mut(&1001).unwrap();
        vm.firewall.insert("radv".into(), "1".into());
        vm.aliases.insert("office".into(), "203.0.113.1".into());
    }
    let storage = "nas".to_string();
    let backup = Action::CreateBackup {
        storage,
        keep: None,
        data: false,
    };
    let backups = succeeded(panel.run(&job("j2", 1001, backup)).await).backups;
    let backup = backups.unwrap()[0].id.clone();

    let net = Action::SetNetwork(network("192.0.2.99/24"));
    succeeded(panel.run(&job("j3", 1001, net)).await);
    let firewall = Firewall {
        block_smtp: true,
        closed: true,
        rules: vec![
            rule(false, Proto::Tcp, "22", "192.0.2.0/24"),
            rule(true, Proto::Tcp, "22,80", ""),
        ],
    };
    succeeded(
        panel
            .run(&job("j4", 1001, Action::SetFirewall(firewall)))
            .await,
    );
    {
        let mut world = s.pve.world();
        let vm = world.vms.get_mut(&1001).unwrap();
        vm.firewall.remove("radv");
        vm.aliases.insert("office".into(), "203.0.113.2".into());
        vm.aliases.insert("home".into(), "203.0.113.3".into());
        let by_hand = json!({ "type": "in", "action": "DROP", "enable": "0",
            "source": "guest/home", "comment": "mine" });
        vm.rules.push(by_hand.as_object().unwrap().clone());
    }
    let state = || {
        let vm = s.pve.world().vms[&1001].clone();
        (vm.ipset, vm.firewall, vm.rules, vm.aliases)
    };
    let before = state();
    assert!(before.0.as_ref().unwrap().contains("192.0.2.99"));
    assert_eq!(before.2.len(), 4);

    let restore = |id| {
        let id_of_backup = backup.clone();
        job(id, 1001, Action::RestoreBackup { id: id_of_backup })
    };
    succeeded(panel.run(&restore("j5")).await);
    assert_eq!(state(), before);
    {
        // It must not run with the wrong one, not even for a moment.
        let world = s.pve.world();
        let last = |what: &str| world.requests.iter().rposition(|r| r.path.ends_with(what));
        let set = |r: &common::pve::Request| r.method != "GET" && r.path.contains("/firewall/");
        assert!(world.requests.iter().rposition(set) < last("/status/start"));
    }

    // Also if there is no room for the disks.
    s.pve.world().fail = Some("qmrestore");
    assert_eq!(failed(panel.run(&restore("j6")).await), ErrorCode::Pve);
    assert_eq!(state(), before);
}

#[tokio::test]
async fn slow_jobs_do_not_keep_a_machine_running() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    let slow = s.config.parallel_jobs as u32;
    for vmid in 1000..=1000 + slow + 1 {
        let create = job(&format!("c{vmid}"), vmid, Action::Create(spec()));
        succeeded(panel.run(&create).await);
    }
    s.pve.world().slow = Some("vzdump");
    // One more than there are places for.
    for vmid in 1000..=1000 + slow {
        let storage = "nas".to_string();
        let backup = Action::CreateBackup {
            storage,
            keep: None,
            data: false,
        };
        panel
            .send_job(&job(&format!("b{vmid}"), vmid, backup))
            .await;
    }
    let running = |w: &common::pve::World| w.count("POST", "/vzdump") == slow as usize;
    s.pve.wait_for(running).await;

    let last = 1000 + slow + 1;
    let machine = succeeded(panel.run(&job("s1", last, Action::Suspend)).await).machine;
    let machine = machine.unwrap();
    assert!(machine.suspended && !machine.running);
    // Still no more backups at once than allowed.
    assert!(running(&s.pve.world()));

    s.pve.world().slow = None;
    s.pve
        .wait_for(|w| w.count("POST", "/vzdump") == slow as usize + 1)
        .await;
}

/// Proxmox VE clears the settings before it copies the disks.
#[tokio::test]
async fn a_restore_that_fails_does_not_lose_the_machine() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    succeeded(panel.run(&job("j1", 1001, Action::Create(spec()))).await);
    let backup = Action::CreateBackup {
        storage: "nas".into(),
        keep: None,
        data: false,
    };
    let backups = succeeded(panel.run(&job("j2", 1001, backup)).await).backups;
    let id = backups.unwrap()[0].id.clone();
    let bigger = ResizeSpec {
        cores: Some(8),
        memory_mb: None,
        disk_gb: Some(80),
    };
    succeeded(panel.run(&job("j3", 1001, Action::Resize(bigger))).await);
    let limits = Limits {
        disk_mbps: Some(50),
        ..Limits::default()
    };
    succeeded(panel.run(&job("j4", 1001, Action::SetLimits(limits))).await);

    let restore = |job_id| job(job_id, 1001, Action::RestoreBackup { id: id.clone() });
    for job_id in ["j5", "j6"] {
        s.pve.world().fail = Some("qmrestore");
        assert_eq!(failed(panel.run(&restore(job_id)).await), ErrorCode::Pve);
        let config = s.pve.world().vms[&1001].config.clone();
        assert_eq!(config["tags"], "thorn");
        assert!(!config.contains_key("scsi0"));
    }
    // Everything that was paid for is there once there is room again.
    let machine = succeeded(panel.run(&restore("j7")).await).machine.unwrap();
    assert_eq!((machine.cores, machine.disk_gb), (8, 80));
    {
        let world = s.pve.world();
        let config = &world.vms[&1001].config;
        assert!(config["scsi0"].as_str().unwrap().contains("mbps_rd=50"));
        assert_eq!(config["description"], "thorn-instance: instance-1001");
    }

    s.pve.world().fail = Some("qmrestore");
    failed(panel.run(&restore("j8")).await);
    succeeded(panel.run(&job("j9", 1001, Action::Reinstall(spec()))).await);
    s.pve.world().fail = Some("qmrestore");
    failed(panel.run(&restore("j10")).await);
    succeeded(panel.run(&job("j11", 1001, Action::Destroy)).await);
    let world = s.pve.world();
    assert!(!world.vms.contains_key(&1001) && world.backups.is_empty());
}

/// The agent is gone while a restore fails, and finds a machine without its mark.
#[tokio::test]
async fn goes_on_with_a_restore_after_a_crash() {
    let s = Setup::new().await;
    let agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    succeeded(panel.run(&job("j1", 1001, Action::Create(spec()))).await);
    let backup = Action::CreateBackup {
        storage: "nas".into(),
        keep: None,
        data: false,
    };
    let backups = succeeded(panel.run(&job("j2", 1001, backup)).await).backups;
    let id = backups.unwrap()[0].id.clone();
    s.pve.world().fail = Some("qmrestore");
    s.pve.world().slow = Some("qmrestore");
    let restore = job("j3", 1001, Action::RestoreBackup { id });
    panel.send_job(&restore).await;
    let file = s.state_file("jobs/j3.json");
    while !std::fs::read_to_string(&file).is_ok_and(|t| t.contains(":qmrestore:")) {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    drop(agent);
    assert!(!s.pve.world().vms[&1001].config.contains_key("description"));

    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    s.pve.world().slow = None;
    let machine = succeeded(panel.outcome("j3").await).machine.unwrap();
    assert!(machine.running);
    assert_eq!((machine.cores, machine.disk_gb), (2, 20));
}

#[tokio::test]
async fn a_container_whose_restore_fails_can_be_made_again() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    let mut spec = spec();
    spec.container = true;
    spec.template = "local:vztmpl/debian-12.tar.zst".into();
    succeeded(
        panel
            .run(&job("j1", 1002, Action::Create(spec.clone())))
            .await,
    );
    let backup = Action::CreateBackup {
        storage: "nas".into(),
        keep: None,
        data: false,
    };
    let backups = succeeded(panel.run(&job("j2", 1002, backup)).await).backups;
    let id = backups.unwrap()[0].id.clone();
    let restore = |job_id| job(job_id, 1002, Action::RestoreBackup { id: id.clone() });
    s.pve.world().fail = Some("qmrestore");
    assert_eq!(failed(panel.run(&restore("j3")).await), ErrorCode::Pve);
    succeeded(panel.run(&job("j4", 1002, Action::Reinstall(spec))).await);
    succeeded(panel.run(&restore("j5")).await);
    // Its backups go with it, also if it is gone already.
    s.pve.world().fail = Some("qmrestore");
    failed(panel.run(&restore("j6")).await);
    succeeded(panel.run(&job("j7", 1002, Action::Destroy)).await);
    assert!(s.pve.world().backups.is_empty());
}

/// Without a VLAN of its own a machine could send into all those of its bridge.
#[tokio::test]
async fn a_machine_stays_out_of_other_vlans() {
    let s = Setup::new().await;
    s.pve.world().vlan_aware = vec!["pve1"];
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    let nic = |vmid| {
        let world = s.pve.world();
        let nic = world.vms[&vmid].config["net0"].as_str().unwrap();
        nic.to_string()
    };
    succeeded(panel.run(&job("j1", 1001, Action::Create(spec()))).await);
    assert!(nic(1001).contains(",trunks=1"), "{}", nic(1001));
    let mut container = spec();
    container.container = true;
    container.template = "local:vztmpl/debian-12.tar.zst".into();
    succeeded(panel.run(&job("j2", 1002, Action::Create(container))).await);
    assert!(nic(1002).contains(",trunks=1"), "{}", nic(1002));

    let mut net = network("192.0.2.10/24");
    net.vlan = Some(20);
    let tagged = Action::SetNetwork(net);
    succeeded(panel.run(&job("j3", 1001, tagged)).await);
    assert!(nic(1001).contains("tag=20") && !nic(1001).contains("trunks"));
    let untagged = Action::SetNetwork(network("192.0.2.10/24"));
    succeeded(panel.run(&job("j4", 1001, untagged)).await);
    assert!(nic(1001).contains(",trunks=1"));

    // One that an older version made is closed when it starts again.
    for (id, action) in [("j5", Action::Reboot), ("j6", Action::Reset)] {
        let open = nic(1001).replace(",trunks=1", "");
        {
            let mut world = s.pve.world();
            let vm = world.vms.get_mut(&1001).unwrap();
            vm.config.insert("net0".into(), open.into());
        }
        succeeded(panel.run(&job(id, 1001, action)).await);
        assert!(nic(1001).contains(",trunks=1"), "{id}");
    }

    // On a bridge that knows none it would not run with this.
    let to = |id, node: &str| job(id, 1001, Action::Migrate { node: node.into() });
    s.pve.world().fail = Some("qmigrate");
    failed(panel.run(&to("j7", "pve2")).await);
    assert!(nic(1001).contains(",trunks=1"));
    succeeded(panel.run(&to("j8", "pve2")).await);
    assert!(!nic(1001).contains("trunks"));
    succeeded(panel.run(&job("j9", 1001, Action::Reboot)).await);
    succeeded(panel.run(&to("j10", "pve1")).await);
    assert!(nic(1001).contains(",trunks=1"));
}

/// The panel stops asking as soon as it hears that a machine is suspended.
#[tokio::test]
async fn only_a_machine_that_is_off_is_suspended() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    succeeded(panel.run(&job("j1", 1001, Action::Create(spec()))).await);
    let set = |key: &str, value: Option<&str>| {
        let mut world = s.pve.world();
        let config = &mut world.vms.get_mut(&1001).unwrap().config;
        match value {
            Some(value) => drop(config.insert(key.into(), value.into())),
            None => drop(config.remove(key)),
        }
    };
    let is = |running, suspended| {
        move |r: &Report| {
            let i = r.instances.iter().find(|i| i.vmid == 1001);
            i.is_some_and(|i| (i.running, i.suspended) == (running, suspended))
        }
    };

    // Neither way to stop it works.
    set("lock", Some("snapshot"));
    failed(panel.run(&job("j2", 1001, Action::Suspend)).await);
    assert_eq!(s.pve.world().vms[&1001].config["tags"], "thorn");
    set("lock", None);

    // If it does not shut down, the power goes.
    s.pve.world().fail = Some("qmstop");
    let machine = succeeded(panel.run(&job("j3", 1001, Action::Suspend)).await).machine;
    let machine = machine.unwrap();
    assert!(machine.suspended && !machine.running);
    panel.report_where(is(false, true)).await;

    // One that runs in spite of it, as those an older version left. But a backup starts a
    // machine only for itself.
    set("lock", Some("backup"));
    s.pve.world().vms.get_mut(&1001).unwrap().running = true;
    panel.report_where(is(true, true)).await;
    set("lock", None);
    panel.report_where(is(true, false)).await;
    let machine = succeeded(panel.run(&job("j4", 1001, Action::Suspend)).await).machine;
    assert!(machine.unwrap().suspended);
}

#[tokio::test]
async fn traffic_counts_up_to_the_stop() {
    let mut s = Setup::new().await;
    // Too rarely to see any of it.
    s.config.report_every = std::time::Duration::from_secs(3600);
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    succeeded(panel.run(&job("j0", 1001, Action::Create(spec()))).await);
    let counted = || {
        let text = std::fs::read_to_string(s.state_file("traffic.json")).unwrap();
        let books: serde_json::Value = serde_json::from_str(&text).unwrap();
        let of = |key: &str| books["instance-1001"][key].as_u64().unwrap();
        (of("rx"), of("tx"))
    };
    let mut sent = 0;
    for (n, action) in [
        Action::Stop,
        Action::Shutdown,
        Action::Reboot,
        Action::Migrate {
            node: "pve2".into(),
        },
        Action::Suspend,
    ]
    .into_iter()
    .enumerate()
    {
        {
            let mut world = s.pve.world();
            let vm = world.vms.get_mut(&1001).unwrap();
            (vm.uptime, vm.netin, vm.netout) = (25, 100, 3_000_000_000);
        }
        sent += 1;
        succeeded(panel.run(&job(&format!("a{n}"), 1001, action)).await);
        assert_eq!(counted(), (sent * 100, sent * 3_000_000_000), "{n}");
        if n < 2 {
            let start = job(&format!("b{n}"), 1001, Action::Start);
            succeeded(panel.run(&start).await);
        }
    }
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
async fn backups_are_found_wherever_the_machine_was() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    succeeded(panel.run(&job("j1", 1001, Action::Create(spec()))).await);
    let backup = |id, keep| {
        let storage = "nas".to_string();
        job(
            id,
            1001,
            Action::CreateBackup {
                storage,
                keep,
                data: false,
            },
        )
    };
    let first = succeeded(panel.run(&backup("j2", None)).await).backups;
    let first = first.unwrap()[0].id.clone();
    let to = |id, node: &str| job(id, 1001, Action::Migrate { node: node.into() });
    succeeded(panel.run(&to("j3", "pve2")).await);
    let two = succeeded(panel.run(&backup("j4", None)).await).backups;
    assert_eq!(two.unwrap().len(), 2);

    let restore = |id| {
        let backup = first.clone();
        job(id, 1001, Action::RestoreBackup { id: backup })
    };
    match panel.run(&restore("j5")).await {
        JobState::Failed { error } => {
            assert_eq!(error.code, ErrorCode::Invalid);
            assert!(error.message.contains("pve1"), "{error}");
        }
        other => panic!("{other:?}"),
    }
    assert!(s.pve.world().vms[&1001].running);
    succeeded(panel.run(&to("j6", "pve1")).await);
    succeeded(panel.run(&restore("j7")).await);
    succeeded(panel.run(&to("j8", "pve2")).await);

    // The oldest goes, on whatever node it is.
    let kept = succeeded(panel.run(&backup("j9", Some(2))).await).backups;
    let kept = kept.unwrap();
    assert!(kept.len() == 2 && kept.iter().all(|b| b.id != first));
    succeeded(panel.run(&to("j10", "pve1")).await);
    succeeded(panel.run(&backup("j11", None)).await);

    s.pve.world().down = vec!["pve2"];
    let gone = succeeded(panel.run(&job("j12", 1001, Action::Destroy)).await);
    assert!(gone.warning.unwrap().contains("nas of pve2"));
    assert_eq!(s.pve.world().backups.len(), 2);
    // Asked again, it finishes what it could not do.
    s.pve.world().down.clear();
    let gone = succeeded(panel.run(&job("j13", 1001, Action::Destroy)).await);
    assert_eq!(gone.warning, None);
    assert!(s.pve.world().backups.is_empty());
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

/// Everything the panel asks for has to work with rights on nothing but the pool: the stand-in
/// refuses the rest, as Proxmox VE does.
#[tokio::test]
async fn does_all_its_work_in_a_pool() {
    let mut s = Setup::new().await;
    s.config.pve_pool = Some("thorn".into());
    s.pve.world().pool = Some("thorn");
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    let mut container = spec();
    container.container = true;
    container.template = "local:vztmpl/debian-12.tar.zst".into();
    let to = |node: &str| Action::Migrate { node: node.into() };
    let backup = Action::CreateBackup {
        storage: "nas".into(),
        keep: None,
        data: false,
    };
    for (vmid, spec) in [(1001, spec()), (1002, container)] {
        let mut n = 0;
        let mut next = |action| {
            n += 1;
            job(&format!("j{vmid}-{n}"), vmid, action)
        };
        succeeded(panel.run(&next(Action::Create(spec.clone()))).await);
        let bigger = ResizeSpec {
            cores: Some(4),
            memory_mb: None,
            disk_gb: Some(40),
        };
        let firewall = Firewall {
            closed: true,
            ..Firewall::default()
        };
        let snapshot = Action::CreateSnapshot {
            name: "before".into(),
            description: String::new(),
        };
        let back = Action::RollbackSnapshot {
            name: "before".into(),
        };
        for action in [
            Action::Resize(bigger),
            Action::SetNetwork(network("192.0.2.31/24")),
            Action::SetFirewall(firewall),
            snapshot,
            back,
            Action::Reboot,
            Action::Suspend,
            Action::Unsuspend,
            to("pve2"),
            to("pve1"),
        ] {
            succeeded(panel.run(&next(action)).await);
        }
        let backups = succeeded(panel.run(&next(backup.clone())).await).backups;
        let id = backups.unwrap()[0].id.clone();
        let restore = Action::RestoreBackup { id };
        succeeded(panel.run(&next(restore.clone())).await);
        s.pve.world().fail = Some("qmrestore");
        assert_eq!(
            failed(panel.run(&next(restore.clone())).await),
            ErrorCode::Pve
        );
        succeeded(panel.run(&next(Action::Reinstall(spec))).await);
        succeeded(panel.run(&next(restore)).await);
        let gone = succeeded(panel.run(&next(Action::Destroy)).await);
        assert_eq!(gone.warning, None);
        let world = s.pve.world();
        assert!(world.backups.is_empty() && !world.members.contains(&vmid));
    }
    assert_eq!(s.pve.world().last("POST", "/clone")["pool"], "thorn");
    panel
        .report_where(|r| r.instances.is_empty() && !r.storages.is_empty())
        .await;
}

/// A machine outside of the pool looks as if it did not exist.
#[tokio::test]
async fn a_machine_that_left_the_pool_is_not_gone() {
    let mut s = Setup::new().await;
    s.config.pve_pool = Some("thorn".into());
    s.pve.world().pool = Some("thorn");
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    // The panel tries another id for this one, but must not for one that is there already.
    let taken = panel.run(&job("j1", 500, Action::Create(spec()))).await;
    assert_eq!(failed(taken), ErrorCode::IdTaken);
    succeeded(panel.run(&job("j2", 1001, Action::Create(spec()))).await);
    s.pve.world().members.remove(&1001);
    for (id, action) in [
        ("j3", Action::Stop),
        ("j4", Action::Destroy),
        ("j5", Action::Reinstall(spec())),
    ] {
        match panel.run(&job(id, 1001, action)).await {
            JobState::Failed { error } => {
                assert_eq!(error.code, ErrorCode::NotManaged, "{id}");
                assert!(error.message.contains("not in the pool 'thorn'"), "{error}");
            }
            other => panic!("{id}: {other:?}"),
        }
    }
    assert!(s.pve.world().vms[&1001].running);

    // Deleted by hand: its backups may be there, but nobody can tell.
    s.pve.world().vms.remove(&1001);
    let gone = succeeded(panel.run(&job("j6", 1001, Action::Destroy)).await);
    assert!(gone.warning.unwrap().contains("backups"));
}

#[tokio::test]
async fn the_check_knows_about_the_pool() {
    let mut s = Setup::new().await;
    let good = orris::check::check(&s.config).await.unwrap().join("\n");
    assert!(good.contains("all permissions are there"), "{good}");

    s.config.pve_pool = Some("thorn".into());
    let bad = orris::check::check(&s.config).await.unwrap_err();
    assert!(bad.join("\n").contains("VM.Clone on /pool/thorn-templates"));
    s.pve.world().pool = Some("thorn");
    let good = orris::check::check(&s.config).await.unwrap().join("\n");
    assert!(good.contains("0 machines and 1 templates"), "{good}");
    s.pve.world().wide = true;
    let bad = orris::check::check(&s.config).await.unwrap_err();
    assert!(bad.join("\n").contains("for all machines"), "{bad:?}");
}

fn disk(id: &str, gb: u32) -> DataDisk {
    DataDisk { id: id.into(), gb }
}

#[tokio::test]
async fn data_disks_come_grow_and_go() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    let mut limited = spec();
    limited.limits.disk_iops = Some(500);
    let made = succeeded(panel.run(&job("j1", 1001, Action::Create(limited))).await);
    assert_eq!(made.machine.unwrap().disks, Some(vec![]));

    let create = Action::CreateDisk(disk("a1", 50));
    let machine = succeeded(panel.run(&job("j2", 1001, create.clone())).await).machine;
    assert_eq!(machine.unwrap().disks, Some(vec![disk("a1", 50)]));
    let (key, drive) = s.pve.world().data(1001, "a1").unwrap();
    assert_eq!(key, "scsi10");
    assert!(drive.starts_with("local-lvm:vm-1001-disk-"), "{drive}");
    for option in ["backup=0", "discard=on", "iops_rd=500", "size=50G"] {
        assert!(drive.contains(option), "{drive}");
    }
    let volume = s.pve.world().volume(1001, "a1");
    // Once more, and another one.
    succeeded(panel.run(&job("j3", 1001, create)).await);
    let second = Action::CreateDisk(disk("b2", 10));
    let machine = succeeded(panel.run(&job("j4", 1001, second)).await).machine;
    let both = vec![disk("a1", 50), disk("b2", 10)];
    assert_eq!(machine.unwrap().disks, Some(both));

    let grow = |gb| Action::GrowDisk(disk("a1", gb));
    let machine = succeeded(panel.run(&job("j5", 1001, grow(80))).await).machine;
    let machine = machine.unwrap();
    assert_eq!(machine.disks.unwrap()[0], disk("a1", 80));
    assert_eq!(machine.disk_gb, 20);
    assert_eq!(s.pve.world().volume(1001, "a1"), volume);
    let state = panel.run(&job("j6", 1001, grow(60))).await;
    assert_eq!(failed(state), ErrorCode::Invalid);
    // An empty one in place of one that is lost would hide the loss.
    let lost = Action::GrowDisk(disk("c3", 60));
    let state = panel.run(&job("j7", 1001, lost)).await;
    assert_eq!(failed(state), ErrorCode::NotFound);
    let state = panel
        .run(&job("j8", 1001, Action::CreateDisk(disk("a,b", 1))))
        .await;
    assert_eq!(failed(state), ErrorCode::Invalid);

    // Limits are for all disks.
    let fewer = Limits {
        disk_iops: Some(100),
        ..Limits::default()
    };
    succeeded(panel.run(&job("j9", 1001, Action::SetLimits(fewer))).await);
    let (_, drive) = s.pve.world().data(1001, "a1").unwrap();
    assert!(
        drive.contains("iops_rd=100") && !drive.contains("=500"),
        "{drive}"
    );

    let snapshot = Action::CreateSnapshot {
        name: "before".into(),
        description: String::new(),
    };
    succeeded(panel.run(&job("j10", 1001, snapshot)).await);
    let delete = Action::DeleteDisk { id: "a1".into() };
    let state = panel.run(&job("j11", 1001, delete.clone())).await;
    assert_eq!(failed(state), ErrorCode::Invalid);
    assert_eq!(s.pve.world().volume(1001, "a1"), volume);
    let name = "before".into();
    succeeded(
        panel
            .run(&job("j12", 1001, Action::DeleteSnapshot { name }))
            .await,
    );
    let machine = succeeded(panel.run(&job("j13", 1001, delete.clone())).await).machine;
    assert_eq!(machine.unwrap().disks, Some(vec![disk("b2", 10)]));
    assert!(!s.pve.world().volumes.contains(&volume));
    succeeded(panel.run(&job("j14", 1001, delete)).await);

    succeeded(panel.run(&job("j15", 1001, Action::Destroy)).await);
    let left = s.pve.world().volumes.clone();
    assert!(left.is_empty(), "{left:?}");
}

#[tokio::test]
async fn containers_have_no_data_disks() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    let mut container = spec();
    container.container = true;
    container.template = "local:vztmpl/debian-12.tar.zst".into();
    succeeded(panel.run(&job("j1", 1001, Action::Create(container))).await);
    let state = panel
        .run(&job("j2", 1001, Action::CreateDisk(disk("a1", 5))))
        .await;
    assert_eq!(failed(state), ErrorCode::Unsupported);
}

#[tokio::test]
async fn data_disks_outlive_a_rollback_and_a_restore() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    succeeded(panel.run(&job("j1", 1001, Action::Create(spec()))).await);
    succeeded(
        panel
            .run(&job("j2", 1001, Action::CreateDisk(disk("a1", 50))))
            .await,
    );
    let backup = Action::CreateBackup {
        storage: "nas".into(),
        keep: None,
        data: false,
    };
    succeeded(panel.run(&job("j3", 1001, backup)).await);
    let name = "before".to_string();
    let snapshot = Action::CreateSnapshot {
        name: name.clone(),
        description: String::new(),
    };
    succeeded(panel.run(&job("j4", 1001, snapshot)).await);
    // One grows and one is new since then.
    succeeded(
        panel
            .run(&job("j5", 1001, Action::GrowDisk(disk("a1", 80))))
            .await,
    );
    succeeded(
        panel
            .run(&job("j6", 1001, Action::CreateDisk(disk("b2", 10))))
            .await,
    );
    let volumes = || ["a1", "b2"].map(|id| s.pve.world().volume(1001, id));
    let mine = volumes();
    let both = Some(vec![disk("a1", 80), disk("b2", 10)]);

    let back = Action::RollbackSnapshot { name };
    let machine = succeeded(panel.run(&job("j7", 1001, back)).await).machine;
    let machine = machine.unwrap();
    assert!(machine.running);
    assert_eq!(machine.disks, both);
    assert_eq!(volumes(), mine);

    let id = s.pve.world().backups[0].0.clone();
    let restore = Action::RestoreBackup { id };
    let machine = succeeded(panel.run(&job("j8", 1001, restore.clone())).await).machine;
    let machine = machine.unwrap();
    assert!(machine.running);
    assert_eq!(machine.disks, both);
    assert_eq!(volumes(), mine);
    let config = s.pve.world().vms[&1001].config.clone();
    assert!(
        !config.keys().any(|k| k.starts_with("unused")),
        "{config:?}"
    );

    // Not even one that fails, after which only a reinstall helps.
    s.pve.world().fail = Some("qmrestore");
    let state = panel.run(&job("j9", 1001, restore)).await;
    assert_eq!(failed(state), ErrorCode::Pve);
    assert_eq!(volumes(), mine);
    let machine = succeeded(
        panel
            .run(&job("j10", 1001, Action::Reinstall(spec())))
            .await,
    )
    .machine;
    let machine = machine.unwrap();
    assert!(machine.running);
    assert_eq!((machine.disk_gb, machine.disks), (20, both));
    assert_eq!(volumes(), mine);
}

/// A machine with a data disk, and with a template of another make to put on it.
async fn with_data(s: &Setup, panel: &mut panel::Connection) -> String {
    let uefi = json!({
        "name": "windows", "template": 1, "boot": "order=virtio0;net0", "bios": "ovmf",
        "ostype": "win11", "virtio0": "local-lvm:base-901-disk-0,size=15G",
        "efidisk0": "local-lvm:base-901-disk-1,efitype=4m,size=4M",
        "sata1": "local-lvm:vm-901-cloudinit,media=cdrom",
        "net0": format!("e1000={},bridge=vmbr9", pve::MAC),
    });
    let uefi = pve::Vm {
        node: "pve1".into(),
        config: uefi.as_object().unwrap().clone(),
        ..pve::Vm::default()
    };
    s.pve.world().vms.insert(901, uefi);
    succeeded(panel.run(&job("a1", 1001, Action::Create(spec()))).await);
    succeeded(
        panel
            .run(&job("a2", 1001, Action::CreateDisk(disk("a1", 50))))
            .await,
    );
    let snapshot = Action::CreateSnapshot {
        name: "before".into(),
        description: String::new(),
    };
    succeeded(panel.run(&job("a3", 1001, snapshot)).await);
    s.pve.world().volume(1001, "a1")
}

fn windows() -> Action {
    let mut windows = spec();
    windows.template = "windows".into();
    windows.name = "win.example.com".into();
    windows.disk_gb = 30;
    Action::Reinstall(windows)
}

/// The machine runs the new system, has its data, and nothing else is left.
fn is_renewed(world: &pve::World, volume: &str) {
    let vm = &world.vms[&1001];
    assert!(vm.running && vm.snapshots.is_empty());
    let config = &vm.config;
    for (key, value) in [
        ("name", "win.example.com"),
        ("bios", "ovmf"),
        ("ostype", "win11"),
        ("sata1", "local-lvm:vm-1001-cloudinit,media=cdrom"),
        ("boot", "order=virtio0;net0"),
        ("tags", "thorn"),
        ("description", "thorn-instance: instance-1001"),
    ] {
        assert_eq!(config[key], value, "{key}");
    }
    assert!(config["net0"].as_str().unwrap().starts_with("e1000="));
    assert!(config["virtio0"].as_str().unwrap().contains("size=30G"));
    assert!(config["efidisk0"].as_str().unwrap().contains("efitype=4m"));
    let gone = |k: &String| ["scsi0", "ide2"].contains(&&**k) || k.starts_with("unused");
    assert!(!config.keys().any(gone), "{config:?}");
    assert_eq!(world.volume(1001, "a1"), volume);
    assert_eq!(world.data(1001, "a1").unwrap().0, "scsi10");
    // The system, its EFI settings and the data.
    assert_eq!(world.volumes.len(), 3, "{:?}", world.volumes);
    let machines: Vec<u32> = world.vms.keys().copied().collect();
    assert_eq!(machines, [500, 900, 901, 1001]);
}

#[tokio::test]
async fn a_reinstall_leaves_the_data_alone() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    let volume = with_data(&s, &mut panel).await;
    let result = succeeded(panel.run(&job("j1", 1001, windows())).await);
    assert_eq!(result.warning, None);
    let machine = result.machine.unwrap();
    assert_eq!(
        (machine.disk_gb, machine.disks),
        (30, Some(vec![disk("a1", 50)]))
    );
    is_renewed(&s.pve.world(), &volume);
    // The machine itself was never deleted.
    assert_eq!(s.pve.world().count("DELETE", "/qemu/1001"), 0);

    // Without data everything is made anew, as ever.
    let delete = Action::DeleteDisk { id: "a1".into() };
    succeeded(panel.run(&job("j2", 1001, delete)).await);
    succeeded(panel.run(&job("j3", 1001, windows())).await);
    assert_eq!(s.pve.world().count("DELETE", "/qemu/1001"), 1);
}

#[tokio::test]
async fn a_reinstall_that_fails_costs_no_data() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    let volume = with_data(&s, &mut panel).await;
    let system = s.pve.world().vms[&1001].config["scsi0"].clone();

    // No room for the new system: the old one goes on running.
    s.pve.world().fail = Some("qmclone");
    let state = panel.run(&job("j1", 1001, windows())).await;
    assert_eq!(failed(state), ErrorCode::Pve);
    {
        let world = s.pve.world();
        let vm = &world.vms[&1001];
        assert!(vm.running && vm.snapshots.len() == 1);
        assert_eq!(vm.config["scsi0"], system);
    }
    // A storage that cannot hand over disks: the old system is still there.
    s.pve.world().fail = Some("qmmove");
    let state = panel.run(&job("j2", 1001, windows())).await;
    assert_eq!(failed(state), ErrorCode::Pve);
    {
        let world = s.pve.world();
        assert_eq!(world.vms[&1001].config["scsi0"], system);
        assert_eq!(world.volume(1001, "a1"), volume);
        assert_eq!(world.vms.len(), 4, "the new system is cleared away");
    }
    // The panel may well take it for one that was never complete.
    let Action::Reinstall(spec) = windows() else {
        unreachable!()
    };
    s.pve.world().fail = Some("resize");
    let state = panel
        .run(&job("j3", 1001, Action::Create(spec.clone())))
        .await;
    assert_eq!(failed(state), ErrorCode::Pve);
    assert_eq!(s.pve.world().volume(1001, "a1"), volume);
    succeeded(
        panel
            .run(&job("j4", 1001, Action::Create(spec.clone())))
            .await,
    );
    is_renewed(&s.pve.world(), &volume);
    let state = panel.run(&job("j5", 1001, Action::Create(spec))).await;
    assert_eq!(failed(state), ErrorCode::AlreadyExists);
}

#[tokio::test]
async fn a_reinstall_goes_on_wherever_it_was_cut_off() {
    cut_a_reinstall(false).await;
}

#[tokio::test]
async fn a_reinstall_goes_on_if_it_missed_an_answer() {
    cut_a_reinstall(true).await;
}

/// At each of its requests that change something, until there are none left.
async fn cut_a_reinstall(silent: bool) {
    for cut in 0.. {
        let s = Setup::new().await;
        let agent = Agent::start(&s.config);
        let mut panel = s.panel.accept().await;
        let volume = with_data(&s, &mut panel).await;
        {
            let mut world = s.pve.world();
            (world.cut_after, world.silent) = (Some(cut), silent);
        }
        panel.send_job(&job("j1", 1001, windows())).await;
        let done = |w: &pve::World| {
            let vm = &w.vms[&1001];
            vm.running && vm.config["name"] == "win.example.com"
        };
        s.pve.wait_for(|w| w.cut || done(w)).await;
        let cut_off = s.pve.world().cut;
        drop(agent);
        s.pve.world().cut_after = None;
        assert_eq!(s.pve.world().volume(1001, "a1"), volume, "cut {cut}");
        let _agent = Agent::start(&s.config);
        let mut panel = s.panel.accept().await;
        succeeded(panel.outcome("j1").await);
        is_renewed(&s.pve.world(), &volume);
        if !cut_off {
            assert!(cut > 15, "{cut}");
            break;
        }
    }
}

fn with_private(address: &str, private: &str) -> Network {
    Network {
        private: Some(PrivateCard {
            bridge: "vmbr1".into(),
            vlan: 2000,
            address: private.parse().unwrap(),
        }),
        ..network(address)
    }
}

#[tokio::test]
async fn a_second_card_leads_into_a_private_network() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    let hello = panel.hello().await;
    assert!(hello.features.iter().any(|f| f == PRIVATE));
    succeeded(panel.run(&job("j1", 1001, Action::Create(spec()))).await);

    let join = Action::SetNetwork(with_private("192.0.2.10/24", "10.66.0.2/24"));
    let result = succeeded(panel.run(&job("j2", 1001, join)).await);
    assert!(result.reboot_required, "the system has to set it up");
    let card = "virtio=BC:24:11:00:00:02,bridge=vmbr1,firewall=1,tag=2000,rate=119.209";
    {
        let world = s.pve.world();
        let vm = &world.vms[&1001];
        assert_eq!(vm.config["net1"], card);
        assert_eq!(vm.config["ipconfig1"], "ip=10.66.0.2/24");
        assert_eq!(vm.config["tags"], "thorn;thorn-private");
        assert!(vm.private_ipset.as_ref().unwrap().iter().eq(["10.66.0.2"]));
        assert!(vm.ipset.as_ref().unwrap().iter().eq(["192.0.2.10"]));
    }

    // What the machines of a customer say to each other is free.
    let used = |uptime, out: (u64, u64), inside| {
        let mut world = s.pve.world();
        let vm = world.vms.get_mut(&1001).unwrap();
        (vm.uptime, vm.netin, vm.netout) = (uptime, out.0, out.1);
        vm.private = inside;
    };
    let has = |rx, tx| {
        move |r: &Report| {
            let i = r.instances.iter().find(|i| i.vmid == 1001);
            i.is_some_and(|i| (i.rx_bytes, i.tx_bytes) == (rx, tx))
        }
    };
    used(100, (1000, 10), (5_000_000, 7_000_000));
    panel.report_where(has(1000, 10)).await;
    used(200, (1500, 20), (9_000_000, 9_000_000));
    succeeded(panel.run(&job("j3", 1001, Action::Stop)).await);
    used(0, (0, 0), (0, 0));
    panel.report_where(has(1500, 20)).await;

    // It is there after a new system, and a snapshot of before does not take it away.
    let net = with_private("192.0.2.10/24", "10.66.0.2/24");
    let again = CreateSpec {
        network: net.clone(),
        ..spec()
    };
    succeeded(panel.run(&job("j4", 1001, Action::Reinstall(again))).await);
    assert_eq!(s.pve.world().vms[&1001].config["net1"], card);
    let leave = || Action::SetNetwork(network("192.0.2.10/24"));
    s.pve.world().stubborn = true;
    succeeded(panel.run(&job("j5", 1001, leave())).await);
    {
        let world = s.pve.world();
        let vm = &world.vms[&1001];
        assert!(!vm.config.contains_key("net1") && !vm.config.contains_key("ipconfig1"));
        assert_eq!(vm.config["tags"], "thorn");
        let unplugged = world.requests.iter().any(|r| {
            let nic = r.params.get("net1").map(String::as_str).unwrap_or_default();
            nic.ends_with(",link_down=1")
        });
        assert!(unplugged, "a system that holds on to the card is cut off");
    }
    let name = "before".to_string();
    let snapshot = Action::CreateSnapshot {
        name: name.clone(),
        description: String::new(),
    };
    succeeded(panel.run(&job("j6", 1001, snapshot)).await);
    succeeded(panel.run(&job("j7", 1001, Action::SetNetwork(net))).await);
    let back = Action::RollbackSnapshot { name: name.clone() };
    succeeded(panel.run(&job("j8", 1001, back)).await);
    let config = s.pve.world().vms[&1001].config.clone();
    assert_eq!(config["net1"], card);
    assert_eq!(config["tags"], "thorn;thorn-private");

    // The other way round: nobody comes back into a network that is not theirs any more.
    let snapshot = Action::CreateSnapshot {
        name: "inside".into(),
        description: String::new(),
    };
    succeeded(panel.run(&job("j9", 1001, snapshot)).await);
    succeeded(panel.run(&job("j10", 1001, leave())).await);
    let back = Action::RollbackSnapshot {
        name: "inside".into(),
    };
    succeeded(panel.run(&job("j11", 1001, back)).await);
    let config = s.pve.world().vms[&1001].config.clone();
    assert!(!config.contains_key("net1") && !config.contains_key("ipconfig1"));
}

#[tokio::test]
async fn cards_that_are_not_ours_are_left_alone() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    succeeded(panel.run(&job("j1", 1001, Action::Create(spec()))).await);
    let by_hand = "virtio=BC:24:11:00:00:09,bridge=vmbr7";
    let set = |card: &str| {
        let mut world = s.pve.world();
        let vm = world.vms.get_mut(&1001).unwrap();
        vm.config.insert("net1".into(), card.into());
    };
    set(by_hand);
    let join = Action::SetNetwork(with_private("192.0.2.10/24", "10.66.0.2/24"));
    let answer = panel.run(&job("j2", 1001, join.clone())).await;
    assert_eq!(failed(answer), ErrorCode::Invalid);
    let plain = Action::SetNetwork(network("192.0.2.11/24"));
    succeeded(panel.run(&job("j3", 1001, plain)).await);
    assert_eq!(s.pve.world().vms[&1001].config["net1"], by_hand);

    for (id, vlan, address) in [("j4", 1, "10.66.0.2/24"), ("j5", 2000, "fd00::2/64")] {
        let mut net = with_private("192.0.2.10/24", address);
        net.private.as_mut().unwrap().vlan = vlan;
        let answer = panel.run(&job(id, 1001, Action::SetNetwork(net))).await;
        assert_eq!(failed(answer), ErrorCode::Invalid);
    }
}
