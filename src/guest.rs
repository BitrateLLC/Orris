//! Reading and writing the settings of a virtual machine.

use serde_json::Value;
use std::net::IpAddr;
use thorn_idc_protocol::{Cidr, DataDisk, Limits, Network, Obstacle, PrivateCard};

use crate::pve::{Params, number};

/// On every machine of the panel, so that they stand out in the web interface.
pub const TAG: &str = "thorn";
pub const TAG_SUSPENDED: &str = "thorn-suspended";
pub const TAG_RESCUE: &str = "thorn-rescue";
/// The second card is ours: it is for the private network.
pub const TAG_PRIVATE: &str = "thorn-private";
/// Proxmox VE is to start it on another node if its own one fails.
pub const TAG_HA: &str = "thorn-ha";
/// On templates the installer made.
pub const TAG_TEMPLATE: &str = "thorn-template";

/// As fast as the private card may be. It is free, but the wire to other nodes is shared.
const PRIVATE_MBPS: u32 = 1000;

const INSTANCE_LINE: &str = "thorn-instance: ";
const BUILD_LINE: &str = "thorn-build: ";
const RESCUE_LINE: &str = "thorn-rescue: ";
const DISK_LINE: &str = "thorn-disk: ";
/// Begins the serial number of a data disk; its id follows.
const DATA_SERIAL: &str = "thorn-";

/// Keeps a card on a bridge that knows VLANs in the one without a tag. Left alone it could
/// send into all of them, and past the firewall, which does not look at frames with a tag.
const NO_TRUNKS: &str = "trunks=1";

/// Whose machine it is, noted in its description.
#[derive(Debug, Default, PartialEq)]
pub struct Mark {
    pub instance: Option<String>,
    /// The job that is still setting the machine up. Its owner never had access to it yet.
    pub build: Option<String>,
}

impl Mark {
    pub fn of(config: &Value) -> Self {
        let line = |prefix: &str| {
            description(config)
                .lines()
                .find_map(|l| Some(l.trim().strip_prefix(prefix.trim_end())?.trim().to_string()))
        };
        Self {
            instance: line(INSTANCE_LINE),
            build: line(BUILD_LINE),
        }
    }
}

fn description(config: &Value) -> &str {
    config["description"].as_str().unwrap_or_default()
}

/// The description with our lines set and everything else in it kept.
pub fn describe(config: &Value, instance: &str, build: Option<&str>) -> String {
    let ours = |l: &&str| {
        let l = l.trim();
        l.starts_with(INSTANCE_LINE.trim_end()) || l.starts_with(BUILD_LINE.trim_end())
    };
    let mut lines: Vec<String> = description(config)
        .lines()
        .filter(|l| !ours(l))
        .map(str::to_string)
        .collect();
    lines.push(format!("{INSTANCE_LINE}{instance}"));
    lines.extend(build.map(|b| format!("{BUILD_LINE}{b}")));
    lines.join("\n")
}

/// A machine that runs from a disc image: the drive it is in, and what it started from before.
#[derive(Debug, PartialEq)]
pub struct Rescue {
    pub slot: String,
    pub boot: String,
}

impl Rescue {
    pub fn of(config: &Value) -> Option<Self> {
        let line = description(config)
            .lines()
            .find_map(|l| l.trim().strip_prefix(RESCUE_LINE))?;
        let (slot, boot) = line.split_once(' ').unwrap_or((line, ""));
        Some(Self {
            slot: slot.to_string(),
            boot: boot.trim().to_string(),
        })
    }

    /// The description with this noted in it.
    pub fn note(&self, config: &Value) -> String {
        let line = format!("{RESCUE_LINE}{} {}", self.slot, self.boot);
        format!("{}\n{}", without_rescue(config), line.trim())
    }
}

pub fn without_rescue(config: &Value) -> String {
    let lines = description(config).lines();
    let kept: Vec<&str> = lines
        .filter(|l| !l.trim().starts_with(RESCUE_LINE.trim_end()))
        .collect();
    kept.join("\n")
}

/// The description with the main disk noted in it: a restore that fails takes the disk and all
/// that was set for it.
pub fn note_disk(config: &Value) -> String {
    let mut text = without_disk_note(config);
    if let Some((key, _)) = main_disk(config) {
        let drive = config[&key].as_str().unwrap_or_default();
        text.push_str(&format!("\n{DISK_LINE}{key} {drive}"));
    }
    text
}

/// The settings with the disk that was noted, if it has none since.
pub fn with_noted_disk(config: &Value) -> Value {
    let mut whole = config.clone();
    let line = |l: &str| Some(l.trim().strip_prefix(DISK_LINE)?.to_string());
    let Some(noted) = description(config).lines().find_map(line) else {
        return whole;
    };
    whole["description"] = without_disk_note(config).into();
    if let (None, Some((key, drive))) = (main_disk(config), noted.split_once(' ')) {
        whole["boot"] = format!("order={key}").into();
        whole[key] = drive.into();
    }
    whole
}

fn without_disk_note(config: &Value) -> String {
    let lines = description(config).lines();
    let kept: Vec<&str> = lines
        .filter(|l| !l.trim().starts_with(DISK_LINE.trim_end()))
        .collect();
    kept.join("\n")
}

/// Tags of a machine, from its settings or from the list of all machines.
pub fn tags(value: &Value) -> Vec<String> {
    value["tags"]
        .as_str()
        .unwrap_or_default()
        .split([';', ',', ' '])
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect()
}

pub fn is_suspended(value: &Value) -> bool {
    tags(value).iter().any(|t| t == TAG_SUSPENDED)
}

/// The tags to set for a machine of the panel, others kept.
pub fn retag(config: &Value, suspended: bool) -> String {
    let mut tags = tags(config);
    tags.retain(|t| ![TAG, TAG_SUSPENDED, TAG_TEMPLATE].contains(&t.as_str()));
    tags.push(TAG.into());
    if suspended {
        tags.push(TAG_SUSPENDED.into());
    }
    tags.join(";")
}

/// The tags with or without this one.
fn tag(config: &Value, name: &str, on: bool) -> String {
    let mut tags = tags(config);
    tags.retain(|t| t != name);
    tags.extend(on.then(|| name.to_string()));
    tags.join(";")
}

fn has_tag(value: &Value, name: &str) -> bool {
    tags(value).iter().any(|t| t == name)
}

pub fn in_rescue(value: &Value) -> bool {
    has_tag(value, TAG_RESCUE)
}

pub fn tag_rescue(config: &Value, on: bool) -> String {
    tag(config, TAG_RESCUE, on)
}

pub fn is_private(value: &Value) -> bool {
    has_tag(value, TAG_PRIVATE)
}

pub fn tag_private(config: &Value, on: bool) -> String {
    tag(config, TAG_PRIVATE, on)
}

pub fn wants_ha(value: &Value) -> bool {
    has_tag(value, TAG_HA)
}

pub fn tag_ha(config: &Value, on: bool) -> String {
    tag(config, TAG_HA, on)
}

pub fn is_our_template(value: &Value) -> bool {
    has_tag(value, TAG_TEMPLATE)
}

/// The disk the machine starts from and its size in GiB, rounded up.
pub fn main_disk(config: &Value) -> Option<(String, u32)> {
    let boot = config["boot"].as_str().unwrap_or_default();
    let order = boot.strip_prefix("order=").unwrap_or_default().split(';');
    order
        .chain(config["bootdisk"].as_str())
        // The last one is that of a container.
        .chain(["scsi0", "virtio0", "sata0", "ide0", "rootfs"])
        .find_map(|key| {
            let on_disk_bus = ["scsi", "virtio", "sata", "ide", "rootfs"]
                .iter()
                .any(|bus| key.starts_with(bus));
            let drive = config[key].as_str().filter(|_| on_disk_bus)?;
            if is_disc(drive) || data_id(drive).is_some() {
                return None;
            }
            Some((key.to_string(), size_of(drive)?))
        })
}

fn option<'a>(drive: &'a str, name: &str) -> Option<&'a str> {
    let mut options = drive.split(',').filter_map(|o| o.split_once('='));
    options.find_map(|(key, value)| (key == name).then_some(value))
}

pub fn size_of(drive: &str) -> Option<u32> {
    gib(option(drive, "size")?)
}

/// Whether there is a disc in the drive, or the settings for cloud-init, and no disk.
fn is_disc(drive: &str) -> bool {
    drive.contains("media=cdrom") || drive.contains("cloudinit")
}

/// Whether this is the name of a drive, and not of its controller as `scsihw`.
fn is_drive(key: &str) -> bool {
    let buses = ["scsi", "virtio", "sata", "ide", "efidisk", "tpmstate"];
    buses.iter().any(|bus| {
        let slot = key.strip_prefix(bus);
        slot.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// Whether the setting is a disk on a storage, that of cloud-init included.
pub fn is_volume(key: &str, drive: &str) -> bool {
    let disc = is_disc(drive) && !drive.contains("cloudinit");
    (is_drive(key) || key == "rootfs") && !disc && !drive.starts_with('/') && drive.contains(':')
}

pub fn is_cloud_init(key: &str, drive: &str) -> bool {
    is_drive(key) && drive.contains("cloudinit")
}

// ---- Data disks ----

/// A data disk and where it hangs.
#[derive(Debug, Clone, PartialEq)]
pub struct DataDrive {
    pub key: String,
    pub id: String,
    pub gb: u32,
    /// The whole setting.
    pub drive: String,
}

fn data_id(drive: &str) -> Option<&str> {
    option(drive, "serial")?.strip_prefix(DATA_SERIAL)
}

pub fn data_disks(config: &Value) -> Vec<DataDrive> {
    let settings = config.as_object().into_iter().flatten();
    let mut disks: Vec<DataDrive> = settings
        .filter(|(key, _)| is_drive(key))
        .filter_map(|(key, value)| {
            let drive = value.as_str()?;
            Some(DataDrive {
                key: key.clone(),
                id: data_id(drive)?.to_string(),
                gb: size_of(drive).unwrap_or(0),
                drive: drive.to_string(),
            })
        })
        .collect();
    disks.sort_by(|a, b| a.id.cmp(&b.id));
    disks
}

pub fn data_disk(config: &Value, id: &str) -> Option<DataDrive> {
    data_disks(config).into_iter().find(|d| d.id == id)
}

/// The disks a system is on: neither discs nor data disks.
pub fn system_drives(config: &Value) -> Vec<(String, String)> {
    let settings = config.as_object().into_iter().flatten();
    settings
        .filter(|(key, _)| is_drive(key))
        .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_string())))
        .filter(|(_, drive)| !is_disc(drive) && data_id(drive).is_none() && drive.contains(':'))
        .collect()
}

/// Disks that belong to the machine but do not hang in it.
pub fn unused(config: &Value) -> impl Iterator<Item = (String, &str)> {
    let settings = config.as_object().into_iter().flatten();
    settings
        .filter(|(key, _)| key.starts_with("unused"))
        .filter_map(|(key, value)| Some((key.clone(), value.as_str()?)))
}

/// Where a new data disk can hang. Next to the main disk, as the system has the driver for
/// that, but well behind where templates have theirs.
pub fn free_slot(config: &Value, taken: &[&str]) -> Option<String> {
    let (main, _) = main_disk(config)?;
    let (bus, slots) = match main.trim_end_matches(|c: char| c.is_ascii_digit()) {
        "scsi" => ("scsi", 10..=30),
        "virtio" => ("virtio", 8..=15),
        _ => ("sata", 3..=5),
    };
    slots
        .map(|n| format!("{bus}{n}"))
        .find(|key| config[key].is_null() && !taken.contains(&key.as_str()))
}

/// The setting that makes a data disk, on the storage of the main one and as fast.
pub fn new_data_drive(main: &str, disk: &DataDisk) -> Option<String> {
    const ALIKE: [&str; 6] = [
        "discard",
        "ssd",
        "iothread",
        "cache",
        "aio",
        "detect_zeroes",
    ];
    let volume = main.split(',').next()?;
    let (storage, _) = volume.split_once(':')?;
    let mut options = vec![
        format!("{storage}:{}", disk.gb),
        "backup=0".into(),
        format!("serial={DATA_SERIAL}{}", disk.id),
    ];
    // Else a storage of files may choose a format without snapshots.
    options.extend(volume.ends_with(".qcow2").then(|| "format=qcow2".into()));
    options.extend(
        main.split(',')
            .skip(1)
            .filter(|o| {
                let key = o.split('=').next().unwrap_or_default();
                ALIKE.contains(&key) || DISK_LIMITS.contains(&key)
            })
            .map(str::to_string),
    );
    Some(options.join(","))
}

/// What to set so that the data disks `before` hang in the machine as they did. One that came
/// back with a backup has another volume now, as the old one is gone.
pub fn data_disks_kept(before: &Value, after: &Value) -> Vec<(String, String)> {
    let now = data_disks(after);
    let kept = data_disks(before).into_iter().filter_map(|old| {
        let there = |d: &&DataDrive| d.key == old.key && d.id == old.id;
        let drive = match now.iter().find(there) {
            // Its size may be another one now.
            Some(now) => limit_disk_like(&now.drive, &old.drive),
            None => old.drive.clone(),
        };
        (after[&old.key] != *drive).then_some((old.key, drive))
    });
    kept.collect()
}

/// A drive that backups hold or leave out.
pub fn in_backups(drive: &str, held: bool) -> String {
    let mut options: Vec<&str> = drive
        .split(',')
        .filter(|o| !o.starts_with("backup="))
        .collect();
    options.extend((!held).then_some("backup=0"));
    options.join(",")
}

// ---- Taking on machines ----

/// The disks besides the one with the system, leaving out what belongs to the firmware.
pub fn further_drives(config: &Value) -> Vec<(String, String)> {
    let main = main_disk(config).map(|(key, _)| key);
    let mut drives = system_drives(config);
    drives.retain(|(key, _)| {
        Some(key) != main.as_ref() && !key.starts_with("efidisk") && !key.starts_with("tpmstate")
    });
    drives
}

/// Makes data disks of them. The name of its place will do as the id: whatever hangs there
/// later gets another one from the panel.
pub fn as_data_disks(config: &Value) -> Vec<(String, String)> {
    let drives = further_drives(config).into_iter();
    let ours = |(key, drive): (String, String)| {
        let kept: Vec<&str> = drive
            .split(',')
            .filter(|o| !o.starts_with("serial="))
            .collect();
        let drive = format!("{},serial={DATA_SERIAL}{key}", kept.join(","));
        (key, in_backups(&drive, false))
    };
    drives.map(ours).collect()
}

/// Why a machine that somebody made by hand cannot be taken on.
pub fn obstacle(config: &Value, container: bool) -> Option<Obstacle> {
    /// Every kind of controller has room for so many data disks.
    const MOST_DISKS: usize = 8;
    if !config["lock"].is_null() {
        return Some(Obstacle::Locked);
    }
    let count = |kind: &str| {
        let digits = |n: &str| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
        let keys = config.as_object().into_iter().flat_map(|c| c.keys());
        keys.filter(|k| k.strip_prefix(kind).is_some_and(digits))
            .count()
    };
    match count("net") {
        0 => return Some(Obstacle::NoCard),
        1 if !config["net0"].is_null() => {}
        _ => return Some(Obstacle::ManyCards),
    }
    if main_disk(config).is_none() {
        return Some(Obstacle::NoDisk);
    }
    if container {
        let privileged = number(&config["unprivileged"]) != Some(1.0);
        return match count("mp") {
            _ if privileged => Some(Obstacle::Privileged),
            0 => None,
            _ => Some(Obstacle::Disks),
        };
    }
    let more = further_drives(config);
    let odd = |(_, drive): &(String, String)| drive.starts_with('/') || size_of(drive).is_none();
    (more.len() > MOST_DISKS || more.iter().any(odd)).then_some(Obstacle::Disks)
}

pub fn vlan(config: &Value) -> Option<u16> {
    option(config["net0"].as_str()?, "tag")?.parse().ok()
}

/// The addresses its settings name.
pub fn addresses(config: &Value) -> Vec<IpAddr> {
    let cloud = config["ipconfig0"].as_str().unwrap_or_default();
    let nic = config["net0"].as_str().unwrap_or_default();
    cloud
        .split(',')
        .chain(nic.split(','))
        .filter_map(|o| o.strip_prefix("ip=").or(o.strip_prefix("ip6=")))
        .filter_map(|a| Some(a.parse::<Cidr>().ok()?.addr))
        .collect()
}

const DISK_LIMITS: [&str; 6] = ["iops", "iops_rd", "iops_wr", "mbps", "mbps_rd", "mbps_wr"];

/// A drive with these limits instead of those it had.
pub fn limit_disk(drive: &str, limits: &Limits) -> String {
    let own = |o: &&str| !DISK_LIMITS.contains(&o.split('=').next().unwrap_or_default());
    let mut options: Vec<String> = drive.split(',').filter(own).map(str::to_string).collect();
    for (value, read, write) in [
        (limits.disk_iops, "iops_rd", "iops_wr"),
        (limits.disk_mbps, "mbps_rd", "mbps_wr"),
    ] {
        options.extend(value.map(|v| format!("{read}={v}")));
        options.extend(value.map(|v| format!("{write}={v}")));
    }
    options.join(",")
}

/// Only the limits of a drive.
pub fn limits_in(drive: &str) -> String {
    let is = |o: &&str| DISK_LIMITS.contains(&o.split('=').next().unwrap_or_default());
    drive.split(',').filter(is).collect::<Vec<_>>().join(",")
}

/// `drive` with the limits `other` has.
pub fn limit_disk_like(drive: &str, other: &str) -> String {
    let of = |drive: &str, limits: bool| -> Vec<String> {
        let is = |o: &&str| DISK_LIMITS.contains(&o.split('=').next().unwrap_or_default());
        let options = drive.split(',').filter(|o| is(o) == limits);
        options.map(str::to_string).collect()
    };
    [of(drive, false), of(other, true)].concat().join(",")
}

pub fn has_cloud_init(config: &Value) -> bool {
    config.as_object().is_some_and(|c| {
        c.iter().any(|(key, value)| {
            ["ide", "sata", "scsi"]
                .iter()
                .any(|bus| key.starts_with(bus))
                && value.as_str().is_some_and(|v| v.contains("cloudinit"))
        })
    })
}

fn gib(size: &str) -> Option<u32> {
    let digits = size.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let kib = match &size[digits.len()..] {
        "K" => 1.0,
        "M" => 1024.0,
        "G" => 1024.0 * 1024.0,
        "T" => 1024.0 * 1024.0 * 1024.0,
        "" => 1.0 / 1024.0,
        _ => return None,
    };
    Some((digits.parse::<f64>().ok()? * kib / 1024.0 / 1024.0).ceil() as u32)
}

pub fn mac(config: &Value) -> Option<String> {
    let mut options = config["net0"].as_str()?.split(',');
    // That of a container has a name of its own; else it comes with the model of the card.
    let named = options.clone().find_map(|o| o.strip_prefix("hwaddr="));
    let mac = named.or_else(|| Some(options.next()?.split_once('=')?.1))?;
    mac.contains(':').then(|| mac.to_string())
}

/// `net0` for this network: the card, its MAC address and options we do not know are kept.
/// `vlan_aware` is the bridge.
pub fn nic(config: &Value, net: &Network, vlan_aware: bool) -> String {
    let current = config["net0"].as_str().unwrap_or("virtio");
    rewire(current, on_the_wire(net, vlan_aware))
}

/// `net1` for the private network.
pub fn private_nic(config: &Value, card: &PrivateCard) -> String {
    let wire = vec![
        format!("bridge={}", card.bridge),
        "firewall=1".into(),
        format!("tag={}", card.vlan),
        rate(PRIVATE_MBPS),
    ];
    rewire(config["net1"].as_str().unwrap_or("virtio"), wire)
}

/// The same card with its cable out, which the system in it cannot prevent.
pub fn unplugged(nic: &str) -> String {
    let kept = nic.split(',').filter(|o| !o.starts_with("link_down="));
    let mut options: Vec<&str> = kept.collect();
    options.push("link_down=1");
    options.join(",")
}

/// The card, its MAC address and options we do not know, on another wire.
fn rewire(current: &str, wire: Vec<String>) -> String {
    let mut parts = current.split(',');
    let mut options = vec![parts.next().unwrap_or("virtio").to_string()];
    options.extend(
        parts
            .filter(|o| {
                let key = o.split('=').next().unwrap_or_default();
                !["bridge", "tag", "rate", "firewall", "link_down", "trunks"].contains(&key)
            })
            .map(str::to_string),
    );
    options.extend(wire);
    options.join(",")
}

/// `net0` as it has to be on such a bridge, if it is not yet. Proxmox VE does not start a
/// machine with trunks on a bridge that knows no VLANs.
pub fn fit_bridge(nic: &str, vlan_aware: bool) -> Option<String> {
    let options = || nic.split(',');
    let has = |key: &str| options().any(|o| o.split('=').next() == Some(key));
    if vlan_aware && !has("tag") && !has("trunks") {
        return Some(format!("{nic},{NO_TRUNKS}"));
    }
    if !vlan_aware && options().any(|o| o == NO_TRUNKS) {
        let kept: Vec<&str> = options().filter(|o| *o != NO_TRUNKS).collect();
        return Some(kept.join(","));
    }
    None
}

pub fn bridge(config: &Value) -> Option<&str> {
    let mut options = config["net0"].as_str()?.split(',');
    options.find_map(|o| o.strip_prefix("bridge="))
}

fn on_the_wire(net: &Network, vlan_aware: bool) -> Vec<String> {
    let mut options = vec![format!("bridge={}", net.bridge), "firewall=1".into()];
    match net.vlan {
        Some(vlan) => options.push(format!("tag={vlan}")),
        None if vlan_aware => options.push(NO_TRUNKS.into()),
        None => {}
    }
    options.extend(net.rate_mbps.map(rate));
    options
}

/// Proxmox VE counts in MiB per second.
fn rate(mbps: u32) -> String {
    format!("rate={:.3}", f64::from(mbps) * 125_000.0 / 1_048_576.0)
}

/// `net0` of a container, which also says how the system in it is set up.
pub fn container_nic(config: &Value, net: &Network, vlan_aware: bool) -> String {
    let mut options = vec!["name=eth0".to_string(), "type=veth".into()];
    options.extend(mac(config).map(|m| format!("hwaddr={m}")));
    options.extend(on_the_wire(net, vlan_aware));
    let addresses = cloud_network(net).swap_remove(0).1;
    options.extend((!addresses.is_empty()).then_some(addresses));
    options.join(",")
}

/// The network as cloud-init sets it up in the system.
pub fn cloud_network(net: &Network) -> Params<'static> {
    let mut ip = Vec::new();
    for (address, ip_key, gateway_key) in [(&net.ipv4, "ip", "gw"), (&net.ipv6, "ip6", "gw6")] {
        if let Some(a) = address {
            ip.push(format!("{ip_key}={}", a.address));
            ip.extend(a.gateway.map(|g| format!("{gateway_key}={g}")));
        }
    }
    let servers: Vec<String> = net.nameservers.iter().map(ToString::to_string).collect();
    vec![
        ("ipconfig0", ip.join(",")),
        ("nameserver", servers.join(" ")),
    ]
}

/// The same for the private card. It leads nowhere else, so there is no gateway.
pub fn cloud_private(card: &PrivateCard) -> (&'static str, String) {
    ("ipconfig1", format!("ip={}", card.address))
}

/// Whether the settings the system reads at its start differ. It does without a card that is
/// gone.
pub fn cloud_network_differs(config: &Value, net: &Network) -> bool {
    let mut wanted = cloud_network(net);
    wanted.extend(net.private.as_ref().map(cloud_private));
    wanted
        .iter()
        .any(|(key, value)| config[*key].as_str().unwrap_or_default() != value)
}

/// The address an IPv6 system gives itself on its own network from the MAC address.
pub fn link_local(mac: &str) -> Option<std::net::Ipv6Addr> {
    let mut b = [0u8; 6];
    let mut parts = mac.split(':');
    for byte in &mut b {
        *byte = u8::from_str_radix(parts.next()?, 16).ok()?;
    }
    let pair = |a: u8, b: u8| u16::from_be_bytes([a, b]);
    Some(std::net::Ipv6Addr::new(
        0xfe80,
        0,
        0,
        0,
        pair(b[0] ^ 2, b[1]),
        pair(b[2], 0xff),
        pair(0xfe, b[3]),
        pair(b[4], b[5]),
    ))
}

pub fn cores(config: &Value) -> u32 {
    let of = |key: &str| number(&config[key]).unwrap_or(1.0) as u32;
    of("cores") * of("sockets")
}

pub fn memory_mb(config: &Value) -> u32 {
    // Newer versions allow options after the size: `current=2048`.
    let text = config["memory"].as_str().map(|m| {
        let first = m.split(',').next().unwrap_or_default();
        Value::from(first.strip_prefix("current=").unwrap_or(first))
    });
    number(text.as_ref().unwrap_or(&config["memory"])).unwrap_or(512.0) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn net() -> Network {
        serde_json::from_value(json!({
            "bridge": "vmbr1", "vlan": 20, "rate_mbps": 100,
            "ipv4": { "address": "192.0.2.10/24", "gateway": "192.0.2.1" },
            "ipv6": { "address": "2001:db8::10/64", "gateway": "2001:db8::1" },
        }))
        .unwrap()
    }

    #[test]
    fn the_mark_survives_other_notes() {
        let config =
            json!({ "description": "ask Kim first\nthorn-instance: old\nthorn-build: j0\n" });
        assert_eq!(Mark::of(&config).build.as_deref(), Some("j0"));
        let text = describe(&config, "i1", None);
        assert_eq!(text, "ask Kim first\nthorn-instance: i1");
        let mark = Mark::of(&json!({ "description": text }));
        assert_eq!((mark.instance.as_deref(), mark.build), (Some("i1"), None));
        assert_eq!(Mark::of(&json!({})), Mark::default());
    }

    #[test]
    fn finds_the_main_disk() {
        let config = json!({
            "boot": "order=ide2;scsi0;net0",
            "ide2": "local:vm-1-cloudinit,media=cdrom,size=4M",
            "scsi0": "local-lvm:base-1-disk-0,discard=on,size=2252M",
        });
        assert_eq!(main_disk(&config), Some(("scsi0".into(), 3)));
        assert!(has_cloud_init(&config));
        assert_eq!(
            main_disk(&json!({ "virtio0": "a:b,size=1T" })).unwrap().1,
            1024
        );
        assert_eq!(main_disk(&json!({ "scsi0": "none" })), None);
    }

    #[test]
    fn the_card_keeps_its_mac_and_unknown_options() {
        let config = json!({ "net0": "virtio=BC:24:11:00:00:01,bridge=vmbr0,rate=1,queues=4" });
        assert_eq!(
            nic(&config, &net(), true),
            "virtio=BC:24:11:00:00:01,queues=4,bridge=vmbr1,firewall=1,tag=20,rate=11.921"
        );
        assert_eq!(mac(&config).unwrap(), "BC:24:11:00:00:01");
        assert_eq!(
            cloud_network(&net())[0].1,
            "ip=192.0.2.10/24,gw=192.0.2.1,ip6=2001:db8::10/64,gw6=2001:db8::1"
        );
        assert_eq!(
            link_local("BC:24:11:00:00:01").unwrap().to_string(),
            "fe80::be24:11ff:fe00:1"
        );
    }

    #[test]
    fn a_card_without_a_vlan_gets_into_no_other() {
        let mut net = net();
        net.vlan = None;
        let config = json!({ "net0": "virtio=BC:24:11:00:00:01,bridge=vmbr0,trunks=5;6" });
        let closed = nic(&config, &net, true);
        assert!(
            closed.ends_with("firewall=1,trunks=1,rate=11.921"),
            "{closed}"
        );
        assert!(container_nic(&config, &net, true).contains(",trunks=1,"));
        assert!(!nic(&config, &net, false).contains("trunks"));

        let open = "virtio=BC:24:11:00:00:01,bridge=vmbr0";
        let closed = fit_bridge(open, true).unwrap();
        assert_eq!(closed, format!("{open},trunks=1"));
        assert_eq!(fit_bridge(&closed, true), None);
        assert_eq!(fit_bridge(&closed, false).unwrap(), open);
        assert_eq!(fit_bridge(open, false), None);
        // Neither one with a VLAN nor what somebody set by hand.
        assert_eq!(fit_bridge(&format!("{open},tag=20"), true), None);
        assert_eq!(fit_bridge(&format!("{open},trunks=5;6"), true), None);
        assert_eq!(bridge(&config), Some("vmbr0"));
    }

    #[test]
    fn a_lost_disk_is_remembered() {
        let drive = "local-lvm:vm-1-disk-0,mbps_rd=5,size=80G";
        let config = json!({ "description": "thorn-instance: i1", "boot": "order=scsi1",
            "scsi1": drive });
        let left = json!({ "description": note_disk(&config), "memory": 128 });
        assert_eq!(Mark::of(&left).instance.as_deref(), Some("i1"));
        assert_eq!(main_disk(&left), None);
        let whole = with_noted_disk(&left);
        assert_eq!(main_disk(&whole), Some(("scsi1".into(), 80)));
        assert_eq!(whole["scsi1"], drive);
        assert_eq!(whole["description"], "thorn-instance: i1");
        assert_eq!(with_noted_disk(&config), config);
        // Failing twice does not note it twice.
        assert_eq!(note_disk(&whole), left["description"].as_str().unwrap());
    }

    #[test]
    fn limits_replace_older_ones() {
        let limits = |iops, mbps| Limits {
            cpu: None,
            disk_iops: iops,
            disk_mbps: mbps,
        };
        let drive = "local-lvm:vm-1-disk-0,discard=on,iops=9,mbps_rd=1,size=20G";
        let limited = limit_disk(drive, &limits(Some(500), Some(80)));
        assert_eq!(
            limited,
            "local-lvm:vm-1-disk-0,discard=on,size=20G,iops_rd=500,iops_wr=500,mbps_rd=80,mbps_wr=80"
        );
        let free = limit_disk(&limited, &limits(None, None));
        assert_eq!(free, "local-lvm:vm-1-disk-0,discard=on,size=20G");
        assert_eq!(limit_disk_like(&free, &limited), limited);
        assert_eq!(limit_disk_like(&limited, &free), free);
    }

    #[test]
    fn containers_have_their_network_in_one_line() {
        let config = json!({ "net0": "name=eth0,bridge=x,hwaddr=BC:24:11:00:00:02,type=veth",
            "rootfs": "local-lvm:vm-1-disk-0,size=8G" });
        assert_eq!(
            container_nic(&config, &net(), true),
            "name=eth0,type=veth,hwaddr=BC:24:11:00:00:02,bridge=vmbr1,firewall=1,tag=20,\
             rate=11.921,ip=192.0.2.10/24,gw=192.0.2.1,ip6=2001:db8::10/64,gw6=2001:db8::1"
        );
        assert_eq!(main_disk(&config), Some(("rootfs".into(), 8)));
        assert_eq!(mac(&json!({ "net0": "name=eth0,bridge=x" })), None);
    }

    #[test]
    fn data_disks_are_told_by_their_serial_number() {
        let disk = DataDisk {
            id: "a1".into(),
            gb: 50,
        };
        let main = "nas:100/vm-100-disk-0.qcow2,discard=on,iops_rd=9,serial=x,size=20G";
        let made = new_data_drive(main, &disk).unwrap();
        assert_eq!(
            made,
            "nas:50,backup=0,serial=thorn-a1,format=qcow2,discard=on,iops_rd=9"
        );
        let drive = "nas:100/vm-100-disk-1.qcow2,backup=0,serial=thorn-a1,size=50G";
        let config = json!({ "scsihw": "virtio-scsi-pci", "scsi0": main, "scsi10": drive,
            "ide2": "nas:vm-100-cloudinit,media=cdrom", "unused0": "nas:x" });
        let found = data_disk(&config, "a1").unwrap();
        assert_eq!((found.key.as_str(), found.gb), ("scsi10", 50));
        assert_eq!(system_drives(&config), [("scsi0".into(), main.into())]);
        assert_eq!(free_slot(&config, &["scsi11"]).unwrap(), "scsi12");
        assert_eq!(
            free_slot(&json!({ "ide0": "a:b,size=1G" }), &[]).unwrap(),
            "sata3"
        );
        // Never the one to start from, even if it is all there is.
        let left = json!({ "boot": "order=scsi10", "scsi10": drive });
        assert_eq!(main_disk(&left), None);

        // Lost, smaller and without its limits, or as it was.
        assert_eq!(
            data_disks_kept(
                &config,
                &json!({ "unused0": "nas:100/vm-100-disk-1.qcow2" })
            ),
            [("scsi10".into(), drive.into())]
        );
        assert_eq!(data_disks_kept(&config, &config), []);
        let small = drive.replace("50G", "20G");
        let limited = json!({ "scsi10": format!("{drive},mbps_rd=5") });
        assert_eq!(
            data_disks_kept(&limited, &json!({ "scsi10": small })),
            [("scsi10".into(), format!("{small},mbps_rd=5"))]
        );
    }

    #[test]
    fn a_rescue_remembers_how_to_end() {
        let config = json!({ "description": "thorn-instance: i1" });
        assert_eq!(Rescue::of(&config), None);
        let rescue = Rescue {
            slot: "ide0".into(),
            boot: "order=scsi0;net0".into(),
        };
        let noted = json!({ "description": rescue.note(&config) });
        assert_eq!(Rescue::of(&noted), Some(rescue));
        assert_eq!(Mark::of(&noted).instance.as_deref(), Some("i1"));
        assert_eq!(without_rescue(&noted), "thorn-instance: i1");
    }

    #[test]
    fn a_machine_made_by_hand_can_be_taken_on() {
        let config = json!({
            "boot": "order=scsi0;ide2;net0", "scsi0": "lvm:vm-5-disk-0,size=20G",
            "scsi1": "lvm:vm-5-disk-1,iothread=1,serial=old,size=50G",
            "efidisk0": "lvm:vm-5-disk-2,size=4M", "ide2": "none,media=cdrom",
            "net0": "virtio=BC:24:11:00:00:01,bridge=vmbr0,tag=20",
            "ipconfig0": "ip=192.0.2.7/24,gw=192.0.2.1,ip6=auto",
        });
        assert_eq!(obstacle(&config, false), None);
        assert_eq!(
            as_data_disks(&config),
            [(
                "scsi1".to_string(),
                "lvm:vm-5-disk-1,iothread=1,size=50G,serial=thorn-scsi1,backup=0".to_string()
            )]
        );
        assert_eq!(vlan(&config), Some(20));
        assert_eq!(addresses(&config), ["192.0.2.7".parse::<IpAddr>().unwrap()]);
        let with = |key: &str, value: Value| {
            let mut config = config.clone();
            config.as_object_mut().unwrap().remove(key);
            if !value.is_null() {
                config[key] = value;
            }
            obstacle(&config, false)
        };
        assert_eq!(with("lock", json!("backup")), Some(Obstacle::Locked));
        assert_eq!(with("net1", json!("virtio=x")), Some(Obstacle::ManyCards));
        assert_eq!(with("net0", Value::Null), Some(Obstacle::NoCard));
        assert_eq!(with("virtio3", json!("/dev/sdb:x")), Some(Obstacle::Disks));
        assert_eq!(with("scsi0", Value::Null), Some(Obstacle::NoDisk));
        let container = json!({
            "rootfs": "lvm:vm-5-disk-0,size=8G", "net0": "name=eth0,bridge=vmbr0,ip=192.0.2.8/24",
        });
        assert_eq!(obstacle(&container, true), Some(Obstacle::Privileged));
        assert_eq!(addresses(&container).len(), 1);
    }

    #[test]
    fn suspending_keeps_other_tags() {
        let config = json!({ "tags": "web;thorn;thorn-template" });
        assert_eq!(retag(&config, true), "web;thorn;thorn-suspended");
        assert!(is_suspended(&json!({ "tags": "thorn;thorn-suspended" })));
        assert_eq!(memory_mb(&json!({ "memory": "current=2048" })), 2048);
        assert_eq!(cores(&json!({ "cores": 2, "sockets": "2" })), 4);
    }
}
