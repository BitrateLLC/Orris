//! What is not about single wishes of customers: cancelling, comparing, taking on machines,
//! clearing up, whole backups, high availability and templates.

mod common;

use common::{Agent, Setup, failed, job, network, options, panel, pve, spec, succeeded};
use serde_json::{Value, json};
use std::time::Duration;
use thorn_idc_protocol::*;

fn disk(id: &str, gb: u32) -> DataDisk {
    DataDisk { id: id.into(), gb }
}

fn backup(data: bool) -> Action {
    Action::CreateBackup {
        storage: "nas".into(),
        keep: None,
        data,
    }
}

fn wanted() -> Wanted {
    let spec = spec();
    Wanted {
        cores: spec.cores,
        memory_mb: spec.memory_mb,
        disk_gb: spec.disk_gb,
        network: spec.network,
        limits: spec.limits,
        firewall: spec.firewall,
        disks: vec![],
    }
}

fn machine(config: Value) -> pve::Vm {
    pve::Vm {
        node: "pve1".into(),
        config: config.as_object().unwrap().clone(),
        running: true,
        uptime: 500,
        netin: 7000,
        netout: 9000,
        ..pve::Vm::default()
    }
}

async fn ask_all(panel: &mut panel::Connection, id: &str, question: Question) -> Reply {
    let ask = Ask {
        id: id.into(),
        instance: String::new(),
        vmid: 0,
        question,
    };
    panel.send(PanelMessage::Ask(ask)).await;
    panel.answer(id).await.unwrap()
}

#[tokio::test]
async fn a_long_job_says_how_far_it_is_and_can_be_cancelled() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    succeeded(panel.run(&job("j1", 1001, Action::Create(spec()))).await);
    {
        let mut world = s.pve.world();
        world.slow = Some("vzdump");
        world.log = vec!["INFO: starting", "INFO:  42% (4.2 GiB of 10.0 GiB) in 3s"];
    }
    panel.send_job(&job("j2", 1001, backup(false))).await;
    panel
        .find(|m| match m {
            AgentMessage::JobUpdate {
                state: JobState::Running { step, percent },
                ..
            } => (step == Step::BackingUp && percent == Some(42)).then_some(()),
            _ => None,
        })
        .await;
    panel
        .send(PanelMessage::CancelJob { id: "j2".into() })
        .await;
    assert_eq!(failed(panel.outcome("j2").await), ErrorCode::Cancelled);
    assert!(s.pve.world().backups.is_empty());

    // A machine that is moved stays where it was, with the card for that node.
    s.pve.world().vlan_aware = vec!["pve1"];
    let mut net = network("192.0.2.10/24");
    net.vlan = None;
    succeeded(panel.run(&job("j3", 1001, Action::SetNetwork(net))).await);
    let card = s.pve.world().vms[&1001].config["net0"].clone();
    assert!(card.as_str().unwrap().contains("trunks="), "{card}");
    s.pve.world().slow = Some("qmigrate");
    let away = Action::Migrate {
        node: "pve2".into(),
    };
    panel.send_job(&job("j4", 1001, away)).await;
    s.pve.wait_for(|w| w.vms[&1001].node == "pve2").await;
    panel
        .send(PanelMessage::CancelJob { id: "j4".into() })
        .await;
    assert_eq!(failed(panel.outcome("j4").await), ErrorCode::Cancelled);
    let vm = s.pve.world().vms[&1001].clone();
    assert_eq!(vm.node, "pve1");
    assert_eq!(options(&vm.config["net0"]), options(&card));

    // What does not clean up after itself goes on to its end.
    s.pve.world().slow = Some("qmsnapshot");
    let snapshot = Action::CreateSnapshot {
        name: "one".into(),
        description: String::new(),
    };
    panel.send_job(&job("j5", 1001, snapshot)).await;
    s.pve.wait_for(|w| w.count("POST", "/snapshot") == 1).await;
    // One that waits for its turn is not begun.
    panel.send_job(&job("j6", 1001, Action::Stop)).await;
    for id in ["j5", "j6"] {
        panel.send(PanelMessage::CancelJob { id: id.into() }).await;
    }
    assert_eq!(failed(panel.outcome("j6").await), ErrorCode::Cancelled);
    s.pve.world().slow = None;
    succeeded(panel.outcome("j5").await);
    assert!(s.pve.world().vms[&1001].running);
}

#[tokio::test]
async fn tells_what_is_not_as_the_panel_wants_it() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    let mut all = spec();
    all.limits = Limits {
        cpu: Some(1.5),
        disk_mbps: Some(50),
        ..Limits::default()
    };
    all.firewall.closed = true;
    all.firewall.block_smtp = true;
    all.firewall.rules = vec![Rule {
        accept: true,
        proto: Proto::Tcp,
        ports: Some("22".into()),
        source: None,
    }];
    let mut want = wanted();
    want.limits = all.limits.clone();
    want.firewall = all.firewall.clone();
    want.disks = vec![disk("a1", 50)];
    succeeded(panel.run(&job("j1", 1001, Action::Create(all))).await);
    succeeded(
        panel
            .run(&job("j2", 1001, Action::CreateDisk(disk("a1", 50))))
            .await,
    );
    let compare = Question::Compare(Box::new(want));
    panel.ask("q1", 1001, compare.clone()).await;
    let same = Reply::Differences {
        differences: vec![],
    };
    assert_eq!(panel.answer("q1").await.unwrap(), same);

    // Hand-made rules are nobody's business, and the order of options says nothing.
    {
        let mut world = s.pve.world();
        let vm = world.vms.get_mut(&1001).unwrap();
        let by_hand = json!({ "type": "in", "action": "DROP", "enable": 1 });
        vm.rules.push(by_hand.as_object().unwrap().clone());
        let card = vm.config["net0"].as_str().unwrap();
        let (model, rest) = card.split_once(',').unwrap();
        let mut rest: Vec<&str> = rest.split(',').collect();
        rest.reverse();
        let card = format!("{model},{}", rest.join(","));
        vm.config.insert("net0".into(), card.into());
    }
    panel.ask("q2", 1001, compare.clone()).await;
    assert_eq!(panel.answer("q2").await.unwrap(), same);

    {
        let mut world = s.pve.world();
        let vm = world.vms.get_mut(&1001).unwrap();
        let config = &mut vm.config;
        config.insert("cores".into(), 8.into());
        config.insert("ipconfig0".into(), "ip=192.0.2.99/24".into());
        let disk = config["scsi0"].as_str().unwrap();
        let disk = disk.replace("mbps_rd=50", "mbps_rd=500");
        config.insert("scsi0".into(), disk.into());
        config.retain(|_, v| !v.as_str().is_some_and(|v| v.contains("thorn-a1")));
        vm.ipset.as_mut().unwrap().insert("192.0.2.99".into());
        vm.rules.retain(|r| r.get("dport") != Some(&json!("22")));
    }
    panel.ask("q3", 1001, compare.clone()).await;
    let Reply::Differences { differences } = panel.answer("q3").await.unwrap() else {
        panic!("another answer");
    };
    let parts: Vec<Part> = differences.iter().map(|d| d.part).collect();
    let expected = [
        Part::Cores,
        Part::Network,
        Part::Limits,
        Part::DataDisks,
        Part::Addresses,
        Part::Firewall,
    ];
    assert_eq!(parts, expected, "{differences:?}");
    assert_eq!(
        (
            differences[0].wanted.as_str(),
            differences[0].found.as_str()
        ),
        ("2", "8")
    );
    // Switched off, the filter is worth nothing.
    let firewall = &mut s.pve.world().vms.get_mut(&1001).unwrap().firewall.clone();
    firewall.insert("ipfilter".into(), "0".into());
    s.pve.world().vms.get_mut(&1001).unwrap().firewall = firewall.clone();
    panel.ask("q4", 1001, compare).await;
    let Reply::Differences { differences } = panel.answer("q4").await.unwrap() else {
        panic!("another answer");
    };
    let addresses = differences.iter().find(|d| d.part == Part::Addresses);
    assert!(addresses.unwrap().found.starts_with("off: "));
}

#[tokio::test]
async fn takes_on_a_machine_that_was_there_before() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    let by_hand = json!({
        "name": "old-web", "description": "keep me", "tags": "web", "boot": "order=scsi0",
        "scsi0": "local-lvm:vm-700-disk-0,size=30G", "scsi1": "local-lvm:vm-700-disk-1,size=100G",
        "net0": "virtio=BC:24:11:0A:0B:0C,bridge=vmbr0,tag=20", "cores": 4, "memory": "4096",
        "agent": "1",
    });
    s.pve.world().vms.insert(700, machine(by_hand));
    for volume in ["local-lvm:vm-700-disk-0", "local-lvm:vm-700-disk-1"] {
        s.pve.world().volumes.insert(volume.into());
    }
    s.pve.world().interfaces = json!([
        { "name": "lo", "ip-addresses": [{ "ip-address": "127.0.0.1" }] },
        { "name": "eth0", "ip-addresses": [
            { "ip-address": "192.0.2.70" }, { "ip-address": "fe80::1" },
        ] },
    ]);
    let Reply::Machines { machines } = ask_all(&mut panel, "q1", Question::Machines).await else {
        panic!("another answer");
    };
    // The template is none.
    let ids: Vec<u32> = machines.iter().map(|m| m.vmid).collect();
    assert_eq!(ids, [500, 700]);
    assert_eq!(machines[0].obstacle, Some(Obstacle::NoCard));
    let found = &machines[1];
    assert_eq!((found.obstacle, found.instance.as_deref()), (None, None));
    assert_eq!((found.cores, found.memory_mb, found.disk_gb), (4, 4096, 30));
    assert_eq!(
        (&found.more_disks_gb[..], found.vlan),
        (&[100][..], Some(20))
    );
    assert_eq!(found.storage.as_deref(), Some("local-lvm"));
    assert_eq!(
        found.addresses,
        ["192.0.2.70".parse::<std::net::IpAddr>().unwrap()]
    );

    let adopt = |id, vmid, from: Option<&str>| {
        let action = Action::Adopt {
            from: from.map(str::to_string),
            username: Some("root".into()),
        };
        job(id, vmid, action)
    };
    let refused = panel.run(&adopt("j1", 500, None)).await;
    assert_eq!(failed(refused), ErrorCode::Invalid);
    let refused = panel.run(&adopt("j2", 700, Some("somebody"))).await;
    assert_eq!(failed(refused), ErrorCode::NotManaged);
    let result = succeeded(panel.run(&adopt("j3", 700, None)).await);
    let taken = result.machine.unwrap();
    assert!(taken.running);
    assert_eq!((taken.cores, taken.disk_gb), (4, 30));
    let disks = taken.disks.unwrap();
    assert_eq!((disks.len(), disks[0].gb), (1, 100));
    {
        let world = s.pve.world();
        let config = &world.vms[&700].config;
        let text = config["description"].as_str().unwrap();
        assert!(text.contains("keep me") && text.contains("thorn-instance: instance-700"));
        assert_eq!(config["tags"], "web;thorn");
        assert_eq!(config["ciuser"], "root");
        assert_eq!(world.count("POST", "/status/stop"), 0);
    }
    // What went over its card before is not for the new owner to pay.
    let report = panel
        .report_where(|r| r.instances.iter().any(|i| i.instance == "instance-700"))
        .await;
    let usage = report.instances.iter().find(|i| i.vmid == 700).unwrap();
    assert_eq!((usage.rx_bytes, usage.tx_bytes), (0, 0));
    {
        let mut world = s.pve.world();
        let vm = world.vms.get_mut(&700).unwrap();
        (vm.netin, vm.netout) = (7005, 9006);
    }
    panel
        .report_where(|r| {
            let usage = r.instances.iter().find(|i| i.vmid == 700).unwrap();
            (usage.rx_bytes, usage.tx_bytes) == (5, 6)
        })
        .await;
    // It is an ordinary one now, and so nobody else's to take.
    succeeded(panel.run(&job("j4", 700, Action::Reboot)).await);
    let mut other = adopt("j5", 700, None);
    other.instance = "somebody".into();
    assert_eq!(failed(panel.run(&other).await), ErrorCode::NotManaged);
    // Only who knows whose it was gets it.
    other.id = "j6".into();
    other.action = Action::Adopt {
        from: Some("instance-700".into()),
        username: None,
    };
    succeeded(panel.run(&other).await);
}

#[tokio::test]
async fn finds_and_clears_what_machines_left() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    succeeded(panel.run(&job("j1", 1001, Action::Create(spec()))).await);
    succeeded(panel.run(&job("j2", 1001, backup(false))).await);
    let by_hand = machine(json!({ "name": "x" }));
    s.pve
        .world()
        .backups
        .push(("nas:backup/hand.zst".into(), "weekly".into(), by_hand));
    let Reply::Backups { backups, unseen } = ask_all(&mut panel, "q1", Question::Backups).await
    else {
        panic!("another answer");
    };
    assert_eq!((backups.len(), unseen.len()), (1, 0));
    assert_eq!(
        (backups[0].instance.as_str(), backups[0].vmid),
        ("instance-1001", 1001)
    );

    let clear = |id| job(id, 1001, Action::ClearBackups);
    let refused = panel.run(&clear("j3")).await;
    assert_eq!(failed(refused), ErrorCode::Invalid);
    assert_eq!(s.pve.world().backups.len(), 2);
    // Deleted by hand, and the id has gone to somebody else.
    let other = machine(json!({ "description": "thorn-instance: other" }));
    s.pve.world().vms.insert(1001, other);
    succeeded(panel.run(&clear("j4")).await);
    let left: Vec<String> = s.pve.world().backups.iter().map(|b| b.0.clone()).collect();
    assert_eq!(left, ["nas:backup/hand.zst"]);
    assert!(s.pve.world().vms.contains_key(&1001));
}

#[tokio::test]
async fn a_whole_backup_brings_the_data_back_too() {
    let s = Setup::new().await;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    succeeded(panel.run(&job("j1", 1001, Action::Create(spec()))).await);
    succeeded(
        panel
            .run(&job("j2", 1001, Action::CreateDisk(disk("a1", 50))))
            .await,
    );
    let only_system = succeeded(panel.run(&job("j3", 1001, backup(false))).await);
    let only_system = only_system.backups.unwrap()[0].clone();
    let both = succeeded(panel.run(&job("j4", 1001, backup(true))).await);
    let both = both.backups.unwrap()[1].clone();
    assert_eq!((only_system.data, both.data), (false, true));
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
    let volume = |id: &str| s.pve.world().volume(1001, id);
    let (old, other) = (volume("a1"), volume("b2"));

    let restore = |id: &str| Action::RestoreBackup { id: id.into() };
    succeeded(panel.run(&job("j7", 1001, restore(&only_system.id))).await);
    assert_eq!((volume("a1"), volume("b2")), (old.clone(), other.clone()));
    let machine = succeeded(panel.run(&job("j8", 1001, restore(&both.id))).await).machine;
    let machine = machine.unwrap();
    assert!(machine.running);
    // The content is that of the backup, the size the one that is paid for.
    assert_eq!(machine.disks, Some(vec![disk("a1", 80), disk("b2", 10)]));
    assert_ne!(volume("a1"), old);
    assert_eq!(volume("b2"), other);

    // One that fails loses what the backup holds, and no more.
    let (new, id) = (volume("a1"), both.id.clone());
    s.pve.world().fail = Some("qmrestore");
    let state = panel.run(&job("j9", 1001, restore(&id))).await;
    assert_eq!(failed(state), ErrorCode::Pve);
    assert!(!s.pve.world().volumes.contains(&new));
    assert_eq!(volume("b2"), other);
    succeeded(panel.run(&job("j10", 1001, restore(&id))).await);

    // A disk that is not there any more does not come back either,
    let delete = |id: &str| Action::DeleteDisk { id: id.into() };
    succeeded(panel.run(&job("j11", 1001, delete("a1"))).await);
    let machine = succeeded(panel.run(&job("j12", 1001, restore(&id))).await).machine;
    assert_eq!(machine.unwrap().disks, Some(vec![disk("b2", 10)]));
    // and must not cost the one that is in its place now.
    succeeded(
        panel
            .run(&job("j13", 1001, Action::CreateDisk(disk("c3", 5))))
            .await,
    );
    let mine = volume("c3");
    let state = panel.run(&job("j14", 1001, restore(&id))).await;
    assert_eq!(failed(state), ErrorCode::Invalid);
    assert_eq!(volume("c3"), mine);
}

#[tokio::test]
async fn reports_how_full_the_disks_are() {
    let s = Setup::new().await;
    s.pve.world().fsinfo = json!([
        { "name": "sda1", "mountpoint": "/", "type": "ext4", "used-bytes": 40, "total-bytes": 100 },
        { "name": "sdb", "mountpoint": "/data", "type": "xfs", "used-bytes": 9, "total-bytes": 10 },
        { "name": "sdb", "mountpoint": "/again", "type": "xfs", "used-bytes": 9, "total-bytes": 10 },
        { "name": "loop0", "mountpoint": "/snap/core", "type": "squashfs", "used-bytes": 1, "total-bytes": 1 },
        { "name": "sda15", "mountpoint": "/boot/efi", "type": "vfat", "used-bytes": 1, "total-bytes": 9 },
        { "name": "sdc", "mountpoint": "/no-size", "type": "ext4" },
    ]);
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    succeeded(panel.run(&job("j1", 1001, Action::Create(spec()))).await);
    let report = panel
        .report_where(|r| r.instances.iter().any(|i| i.filesystems.is_some()))
        .await;
    let seen = report.instances[0].filesystems.clone().unwrap();
    let seen: Vec<(&str, u64, u64)> = seen
        .iter()
        .map(|f| (f.mount.as_str(), f.used, f.total))
        .collect();
    assert_eq!(seen, [("/", 40, 100), ("/data", 9, 10)]);
    // One that is off says nothing.
    succeeded(panel.run(&job("j2", 1001, Action::Stop)).await);
    panel
        .report_where(|r| r.instances.iter().all(|i| i.filesystems.is_none()))
        .await;
}

#[tokio::test]
async fn proxmox_ve_looks_after_a_machine_while_it_runs() {
    let mut s = Setup::new().await;
    let refused = {
        let _agent = Agent::start(&s.config);
        let mut panel = s.panel.accept().await;
        succeeded(panel.run(&job("j1", 1001, Action::Create(spec()))).await);
        panel
            .run(&job("j2", 1001, Action::SetHa { on: true }))
            .await
    };
    assert_eq!(failed(refused), ErrorCode::Unsupported);

    s.config.pve_ha = true;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    assert!(panel.hello().await.features.iter().any(|f| f == HA));
    let on = |id| job(id, 1001, Action::SetHa { on: true });
    let refused = panel.run(&on("j3")).await;
    assert_eq!(
        failed(refused),
        ErrorCode::Invalid,
        "its disk is on pve1 only"
    );
    s.pve.world().shared = true;
    succeeded(panel.run(&on("j4")).await);
    let in_ha = || s.pve.world().ha.contains("vm:1001");
    assert!(in_ha());

    // The fake one refuses what would only be a wish of the machine.
    succeeded(panel.run(&job("j5", 1001, Action::Reboot)).await);
    assert!(in_ha());
    let away = Action::Migrate {
        node: "pve2".into(),
    };
    succeeded(panel.run(&job("j6", 1001, away)).await);
    assert!(in_ha());
    succeeded(panel.run(&job("j7", 1001, Action::Stop)).await);
    assert!(!in_ha());
    succeeded(panel.run(&job("j8", 1001, Action::Start)).await);
    assert!(in_ha());
    // Just failed and about to be started again: that must not undo a suspension.
    s.pve.world().vms.get_mut(&1001).unwrap().running = false;
    succeeded(panel.run(&job("j9", 1001, Action::Suspend)).await);
    assert!(!in_ha());
    succeeded(panel.run(&job("j10", 1001, Action::Unsuspend)).await);
    assert!(in_ha());
    // Also a job that fails leaves it looked after.
    s.pve.world().fail = Some("qmigrate");
    let away = Action::Migrate {
        node: "pve1".into(),
    };
    failed(panel.run(&job("j11", 1001, away)).await);
    assert!(in_ha());
    succeeded(
        panel
            .run(&job("j12", 1001, Action::SetHa { on: false }))
            .await,
    );
    assert!(!in_ha());
    succeeded(panel.run(&on("j13")).await);
    succeeded(panel.run(&job("j14", 1001, Action::Destroy)).await);
    assert!(!in_ha());
}

#[tokio::test]
async fn has_the_installer_make_templates() {
    let mut s = Setup::new().await;
    s.config.can_build = true;
    let _agent = Agent::start(&s.config);
    let mut panel = s.panel.accept().await;
    assert!(panel.hello().await.features.iter().any(|f| f == TEMPLATES));
    let build = |id, system: &str| {
        let action = Action::BuildTemplate {
            system: system.into(),
            storage: "local-lvm".into(),
        };
        let mut job = job(id, 950, action);
        job.instance = "cluster".into();
        job
    };
    let odd = panel.run(&build("t1", "debian-12; reboot")).await;
    assert_eq!(failed(odd), ErrorCode::Invalid);

    let note = s.state_file("template-request");
    let results = s.config.template_results.clone();
    std::fs::create_dir_all(&results).unwrap();
    let wait = async || {
        for _ in 0..500 {
            if let Ok(text) = std::fs::read_to_string(&note) {
                std::fs::remove_file(&note).unwrap();
                return text;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("nobody asks");
    };
    // Two at once take turns.
    panel.send_job(&build("t2", "debian-12")).await;
    let mut second = build("t3", "rocky-9");
    second.vmid = 951;
    assert_eq!(wait().await, "t2 build 950 debian-12 local-lvm\n");
    panel.send_job(&second).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!note.exists());
    std::fs::write(
        results.join("t2"),
        "done the older template 940 is still there\n",
    )
    .unwrap();
    let result = succeeded(panel.outcome("t2").await);
    assert_eq!(
        result.warning.as_deref(),
        Some("the older template 940 is still there")
    );
    assert_eq!(wait().await, "t3 build 951 rocky-9 local-lvm\n");
    std::fs::write(results.join("t3"), "the checksum of x is wrong\n").unwrap();
    assert_eq!(failed(panel.outcome("t3").await), ErrorCode::Pve);
}
