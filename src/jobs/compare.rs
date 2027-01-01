//! Whether a machine is as the panel wants it. Somebody may have changed it in Proxmox VE.

use serde_json::{Value, json};
use std::collections::{BTreeSet, HashSet};
use thorn_idc_protocol::{Cidr, Difference, Firewall, Network, Part, Reply, Wanted};

use super::{
    Guest, IP_FILTER, PRIVATE_IP_FILTER, firewall, items, own_addresses, owned, vlan_aware,
};
use crate::guest;
use crate::pve::{Pve, Result, number, segment, truthy};

pub async fn compare(pve: &Pve, instance: &str, vmid: u32, wanted: &Wanted) -> Result<Reply> {
    let guest = owned(pve, instance, vmid).await?;
    let config = &guest.config;
    let mut found = Differences::default();
    found.look(Part::Cores, &wanted.cores, &guest::cores(config));
    found.look(Part::Memory, &wanted.memory_mb, &guest::memory_mb(config));
    let disk = guest::main_disk(config).map_or(0, |(_, gb)| gb);
    found.look(Part::Disk, &wanted.disk_gb, &disk);

    let net = &wanted.network;
    let aware = vlan_aware(pve, &guest.node, &net.bridge).await?;
    found.network(&guest, net, aware);
    found.limits(&guest, wanted);
    if !guest.container {
        let list = |disks: Vec<(String, u32)>| {
            let mut disks: Vec<String> = disks
                .into_iter()
                .map(|(id, gb)| format!("{id}={gb}G"))
                .collect();
            disks.sort();
            disks.join(",")
        };
        let has = guest::data_disks(config).into_iter();
        let should = wanted.disks.iter().map(|d| (d.id.clone(), d.gb));
        found.look(
            Part::DataDisks,
            &list(should.collect()),
            &list(has.map(|d| (d.id, d.gb)).collect()),
        );
    }

    let base = format!("{}/firewall", guest.path);
    let sets = pve.get(&format!("{base}/ipset")).await?;
    let entries = async |name: &str| -> Result<BTreeSet<String>> {
        if !items(&sets).any(|s| s["name"] == *name) {
            return Ok(BTreeSet::new());
        }
        let list = pve.get(&format!("{base}/ipset/{}", segment(name))).await?;
        let listed = items(&list).filter_map(|e| e["cidr"].as_str());
        Ok(listed
            .map(|text| {
                text.parse()
                    .map_or(text.to_string(), |c: Cidr| c.to_string())
            })
            .collect())
    };
    let options = pve.get(&format!("{base}/options")).await?;
    let text = |set: BTreeSet<String>, kept: bool| {
        let set: Vec<String> = set.into_iter().collect();
        format!("{}{}", if kept { "" } else { "off: " }, set.join(","))
    };
    let on = ["enable", "ipfilter", "macfilter"]
        .iter()
        // The last one is on unless it is switched off.
        .all(|key| truthy(&options[*key]) || (*key == "macfilter" && options[*key].is_null()));
    let own = |addresses: HashSet<Cidr>| addresses.iter().map(Cidr::to_string).collect();
    found.look(
        Part::Addresses,
        &text(own(own_addresses(config, net)), true),
        &text(entries(IP_FILTER).await?, on),
    );
    if let Some(card) = &net.private {
        let own = own(HashSet::from([Cidr::host(card.address.addr)]));
        let has = entries(PRIVATE_IP_FILTER).await?;
        found.look(Part::Private, &text(own, true), &text(has, true));
    }
    let rules = pve.get(&format!("{base}/rules")).await?;
    found.look(
        Part::Firewall,
        &wanted_firewall(&wanted.firewall),
        &found_firewall(&rules, &options),
    );
    Ok(Reply::Differences {
        differences: found.0,
    })
}

#[derive(Default)]
struct Differences(Vec<Difference>);

impl Differences {
    fn look<T: ToString + PartialEq>(&mut self, part: Part, wanted: &T, found: &T) {
        if wanted != found {
            self.0.push(Difference {
                part,
                wanted: wanted.to_string(),
                found: found.to_string(),
            });
        }
    }

    fn options(&mut self, part: Part, wanted: &str, found: &str) {
        if sorted(wanted) != sorted(found) {
            self.look(part, &wanted.to_string(), &found.to_string());
        }
    }

    fn network(&mut self, guest: &Guest, net: &Network, vlan_aware: bool) {
        let config = &guest.config;
        let nic = config["net0"].as_str().unwrap_or_default();
        let wanted = if guest.container {
            guest::container_nic(config, net, vlan_aware)
        } else {
            guest::nic(config, net, vlan_aware)
        };
        self.options(Part::Network, &wanted, nic);
        if !guest.container {
            let settings = |config: &Value| {
                let text = |key: &str| config[key].as_str().unwrap_or_default().to_string();
                format!("{} {}", text("ipconfig0"), text("nameserver"))
            };
            let wanted: serde_json::Map<String, Value> = guest::cloud_network(net)
                .into_iter()
                .map(|(key, value)| (key.to_string(), json!(value)))
                .collect();
            self.look(Part::Network, &settings(&wanted.into()), &settings(config));
        }
        let second = config["net1"].as_str().unwrap_or_default();
        match &net.private {
            Some(card) => {
                self.options(Part::Private, &guest::private_nic(config, card), second);
                let address = config["ipconfig1"].as_str().unwrap_or_default();
                self.look(
                    Part::Private,
                    &guest::cloud_private(card).1,
                    &address.to_string(),
                );
            }
            // Nothing keeps it to its addresses.
            None => self.look(Part::Private, &String::new(), &second.to_string()),
        }
    }

    fn limits(&mut self, guest: &Guest, wanted: &Wanted) {
        let config = &guest.config;
        let cpu = number(&config["cpulimit"]).unwrap_or(0.0);
        let should = wanted.limits.cpu.unwrap_or(0.0);
        if (cpu - should).abs() > 0.001 {
            self.look(
                Part::Limits,
                &format!("cpulimit={should}"),
                &format!("cpulimit={cpu}"),
            );
        }
        if guest.container {
            return;
        }
        let main = guest::main_disk(config).map(|(key, _)| key);
        let data = guest::data_disks(config).into_iter().map(|d| d.key);
        for key in main.into_iter().chain(data) {
            let drive = config[&key].as_str().unwrap_or_default();
            let limited = guest::limit_disk(drive, &wanted.limits);
            if sorted(&limited) != sorted(drive) {
                self.look(
                    Part::Limits,
                    &format!("{key}: {}", guest::limits_in(&limited)),
                    &format!("{key}: {}", guest::limits_in(drive)),
                );
            }
        }
    }
}

/// Proxmox VE puts options in an order of its own, and may write numbers in another way.
fn sorted(options: &str) -> Vec<String> {
    let same = |option: &str| match option.split_once('=') {
        Some((key, value)) => match value.parse::<f64>() {
            Ok(number) => format!("{key}={number}"),
            Err(_) => format!("{key}={}", value.to_ascii_lowercase()),
        },
        None => option.to_string(),
    };
    let mut options: Vec<String> = options.split(',').map(same).collect();
    options.sort();
    options
}

const RULE: [&str; 6] = ["type", "action", "proto", "dport", "source", "sport"];

fn wanted_firewall(firewall: &Firewall) -> String {
    let rules = firewall::wanted_rules(firewall).into_iter().map(|rule| {
        let rule: serde_json::Map<String, Value> = rule
            .into_iter()
            .map(|(key, value)| (key.to_string(), json!(value)))
            .collect();
        in_words(&rule.into())
    });
    let policy = if firewall.closed { "DROP" } else { "ACCEPT" };
    std::iter::once(format!("policy {policy}"))
        .chain(rules)
        .collect::<Vec<_>>()
        .join("; ")
}

fn found_firewall(rules: &Value, options: &Value) -> String {
    let ours = items(rules).filter(firewall::is_ours).map(|rule| {
        let off = if truthy(&rule["enable"]) { "" } else { "off: " };
        format!("{off}{}", in_words(rule))
    });
    // What Proxmox VE does if nothing is set.
    let policy = options["policy_in"].as_str().unwrap_or("DROP");
    std::iter::once(format!("policy {policy}"))
        .chain(ours)
        .collect::<Vec<_>>()
        .join("; ")
}

fn in_words(rule: &Value) -> String {
    let parts = RULE.iter().filter_map(|key| match &rule[*key] {
        Value::String(text) => Some(format!("{key}={text}")),
        Value::Number(number) => Some(format!("{key}={number}")),
        _ => None,
    });
    parts.collect::<Vec<_>>().join(" ")
}
