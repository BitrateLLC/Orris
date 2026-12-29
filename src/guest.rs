//! Reading and writing the settings of a virtual machine.

use serde_json::Value;
use thorn_idc_protocol::{Limits, Network};

use crate::pve::{Params, number};

/// On every machine of the panel, so that they stand out in the web interface.
pub const TAG: &str = "thorn";
pub const TAG_SUSPENDED: &str = "thorn-suspended";
pub const TAG_RESCUE: &str = "thorn-rescue";

const INSTANCE_LINE: &str = "thorn-instance: ";
const BUILD_LINE: &str = "thorn-build: ";
const RESCUE_LINE: &str = "thorn-rescue: ";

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
    tags.retain(|t| t != TAG && t != TAG_SUSPENDED);
    tags.push(TAG.into());
    if suspended {
        tags.push(TAG_SUSPENDED.into());
    }
    tags.join(";")
}

pub fn in_rescue(value: &Value) -> bool {
    tags(value).iter().any(|t| t == TAG_RESCUE)
}

pub fn tag_rescue(config: &Value, on: bool) -> String {
    let mut tags = tags(config);
    tags.retain(|t| t != TAG_RESCUE);
    tags.extend(on.then(|| TAG_RESCUE.to_string()));
    tags.join(";")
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
            if drive.contains("media=cdrom") || drive.contains("cloudinit") {
                return None;
            }
            let size = drive.split(',').find_map(|o| o.strip_prefix("size="))?;
            Some((key.to_string(), gib(size)?))
        })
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
pub fn nic(config: &Value, net: &Network) -> String {
    let current = config["net0"].as_str().unwrap_or("virtio");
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
    options.extend(on_the_wire(net));
    options.join(",")
}

fn on_the_wire(net: &Network) -> Vec<String> {
    let mut options = vec![format!("bridge={}", net.bridge), "firewall=1".into()];
    options.extend(net.vlan.map(|v| format!("tag={v}")));
    // Proxmox VE counts in MiB per second.
    options.extend(
        net.rate_mbps
            .map(|r| format!("rate={:.3}", f64::from(r) * 125_000.0 / 1_048_576.0)),
    );
    options
}

/// `net0` of a container, which also says how the system in it is set up.
pub fn container_nic(config: &Value, net: &Network) -> String {
    let mut options = vec!["name=eth0".to_string(), "type=veth".into()];
    options.extend(mac(config).map(|m| format!("hwaddr={m}")));
    options.extend(on_the_wire(net));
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

/// Whether the settings the system reads at its start differ.
pub fn cloud_network_differs(config: &Value, net: &Network) -> bool {
    cloud_network(net)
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
            nic(&config, &net()),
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
            container_nic(&config, &net()),
            "name=eth0,type=veth,hwaddr=BC:24:11:00:00:02,bridge=vmbr1,firewall=1,tag=20,\
             rate=11.921,ip=192.0.2.10/24,gw=192.0.2.1,ip6=2001:db8::10/64,gw6=2001:db8::1"
        );
        assert_eq!(main_disk(&config), Some(("rootfs".into(), 8)));
        assert_eq!(mac(&json!({ "net0": "name=eth0,bridge=x" })), None);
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
    fn suspending_keeps_other_tags() {
        let config = json!({ "tags": "web;thorn" });
        assert_eq!(retag(&config, true), "web;thorn;thorn-suspended");
        assert!(is_suspended(&json!({ "tags": "thorn;thorn-suspended" })));
        assert_eq!(memory_mb(&json!({ "memory": "current=2048" })), 2048);
        assert_eq!(cores(&json!({ "cores": 2, "sockets": "2" })), 4);
    }
}
