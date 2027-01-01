//! What a machine may take from its node and who may talk to it.

use reqwest::Method;
use serde_json::{Value, json};
use thorn_idc_protocol::{Firewall, Limits, Proto, Rule};

use super::{Guest, Run, invalid, items};
use crate::guest;
use crate::pve::{Params, Result, number, segment, truthy};

/// Tells our rules from those somebody made by hand.
const OURS: &str = "thorn";

impl Run<'_> {
    pub(super) async fn set_limits(&self, limits: &Limits) -> Result<()> {
        check_limits(limits)?;
        let guest = self.owned_or_new().await?;
        let mut params = Params::new();
        let now = number(&guest.config["cpulimit"]).filter(|n| *n > 0.0);
        if now != limits.cpu {
            // An empty value deletes the setting.
            params.push((
                "cpulimit",
                limits.cpu.map(|c| c.to_string()).unwrap_or_default(),
            ));
        }
        let mut disks = Vec::new();
        if !guest.container {
            disks.extend(guest::main_disk(&guest.config).map(|(key, _)| key));
            disks.extend(guest::data_disks(&guest.config).into_iter().map(|d| d.key));
        }
        for key in &disks {
            let drive = guest.config[key].as_str().unwrap_or_default();
            let limited = guest::limit_disk(drive, limits);
            if limited != drive {
                params.push((key, limited));
            }
        }
        if params.is_empty() {
            return Ok(());
        }
        self.configure(&guest, params).await
    }

    /// Brings in the new rules above the old ones and then drops those, so that the machine
    /// is never without. Those made by hand come first: a customer must not get around them.
    pub(super) async fn set_firewall(&self, guest: &Guest, firewall: &Firewall) -> Result<()> {
        firewall.rules.iter().try_for_each(check_rule)?;
        let path = format!("{}/firewall/rules", guest.path);
        let mut wanted = wanted_rules(firewall);
        let now = self.pve.get(&path).await?;
        let (ours, by_hand): (Vec<&Value>, Vec<&Value>) = items(&now).partition(is_ours);
        // Without effect until they are where they belong.
        let enable = if by_hand.is_empty() { "1" } else { "0" };
        for params in &mut wanted {
            params.extend([("enable", enable.into()), ("comment", OURS.into())]);
        }
        self.replace_rules(guest, &ours, &by_hand, wanted).await?;
        let policy = if firewall.closed { "DROP" } else { "ACCEPT" };
        let options = vec![
            ("enable", "1".into()),
            ("policy_in", policy.into()),
            ("policy_out", "ACCEPT".into()),
        ];
        let path = format!("{}/firewall/options", guest.path);
        self.change(Method::PUT, &path, options).await
    }

    /// The rules are then those to `keep`, in their order, and the wanted ones. With any to
    /// keep, the wanted ones have to come disabled.
    async fn replace_rules(
        &self,
        guest: &Guest,
        old: &[&Value],
        keep: &[&Value],
        wanted: Vec<Params<'_>>,
    ) -> Result<()> {
        let path = format!("{}/firewall/rules", guest.path);
        // Each new rule goes to the top.
        let new = wanted.len();
        for params in wanted.into_iter().rev() {
            self.change(Method::POST, &path, params).await?;
        }
        let mut keep: Vec<usize> = keep
            .iter()
            .filter_map(|r| Some(number(&r["pos"])? as usize))
            .collect();
        keep.sort_unstable();
        // From the last one on, each to the top, which moves the others down by one.
        for (moved, pos) in keep.iter().rev().enumerate() {
            let path = format!("{path}/{}", new + pos + moved);
            if new > 0 {
                self.change(Method::PUT, &path, vec![("moveto", "0".into())])
                    .await?;
            }
        }
        if !keep.is_empty() {
            for pos in keep.len()..keep.len() + new {
                let path = format!("{path}/{pos}");
                self.change(Method::PUT, &path, vec![("enable", "1".into())])
                    .await?;
            }
        }
        let mut old: Vec<usize> = old
            .iter()
            .filter_map(|r| Some(number(&r["pos"])? as usize))
            .collect();
        old.sort_unstable();
        for (n, pos) in old.iter().enumerate().rev() {
            // Unless something was moved, they are still among those to keep.
            let pos = if new > 0 { keep.len() + new + n } else { *pos };
            self.change(Method::DELETE, &format!("{path}/{pos}"), vec![])
                .await?;
        }
        Ok(())
    }

    /// All of the firewall of a machine, for [`Self::put_back_firewall`].
    pub(super) async fn whole_firewall(&self, guest: &Guest) -> Result<Value> {
        let base = format!("{}/firewall", guest.path);
        let mut sets = self.pve.get(&format!("{base}/ipset")).await?;
        for set in sets.as_array_mut().into_iter().flatten() {
            let name = segment(set["name"].as_str().unwrap_or_default());
            set["entries"] = self.pve.get(&format!("{base}/ipset/{name}")).await?;
        }
        Ok(json!({
            "aliases": self.pve.get(&format!("{base}/aliases")).await?,
            "sets": sets,
            "rules": self.pve.get(&format!("{base}/rules")).await?,
            "options": self.pve.get(&format!("{base}/options")).await?,
        }))
    }

    /// Makes the firewall what it was `before`: with a backup comes that of its time, which may
    /// allow addresses that are somebody else's by now. For a machine that is off.
    pub(super) async fn put_back_firewall(&self, guest: &Guest, before: &Value) -> Result<()> {
        let base = format!("{}/firewall", guest.path);
        let now = self.whole_firewall(guest).await?;
        let named = |list: &Value, name: &Value| items(list).find(|i| i["name"] == *name).cloned();

        // First what the others refer to.
        for alias in items(&before["aliases"]) {
            let path = format!("{base}/aliases");
            match named(&now["aliases"], &alias["name"]) {
                None => self.change(Method::POST, &path, settings(alias)).await?,
                Some(is) if is["cidr"] != alias["cidr"] => {
                    let name = segment(alias["name"].as_str().unwrap_or_default());
                    let mut params = settings(alias);
                    params.retain(|(key, _)| *key != "name");
                    self.change(Method::PUT, &format!("{path}/{name}"), params)
                        .await?;
                }
                Some(_) => {}
            }
        }
        // A set only the backup knows does no harm: no rule is left that names it.
        for set in items(&before["sets"]) {
            let path = format!("{base}/ipset");
            let is = named(&now["sets"], &set["name"]);
            if is.is_none() {
                let mut params = settings(set);
                params.retain(|(key, _)| ["name", "comment"].contains(key));
                self.change(Method::POST, &path, params).await?;
            }
            let is = is.unwrap_or_default();
            let path = format!(
                "{path}/{}",
                segment(set["name"].as_str().unwrap_or_default())
            );
            let same = |a: &Value, b: &Value| {
                a["cidr"] == b["cidr"] && truthy(&a["nomatch"]) == truthy(&b["nomatch"])
            };
            for entry in items(&is["entries"]) {
                if !items(&set["entries"]).any(|e| same(e, entry)) {
                    let cidr = segment(entry["cidr"].as_str().unwrap_or_default());
                    self.change(Method::DELETE, &format!("{path}/{cidr}"), vec![])
                        .await?;
                }
            }
            for entry in items(&set["entries"]) {
                if !items(&is["entries"]).any(|e| same(e, entry)) {
                    self.change(Method::POST, &path, settings(entry)).await?;
                }
            }
        }
        // One with errors never had an effect, and Proxmox VE does not take it again.
        let rules = |all: &Value| -> Vec<Params<'static>> {
            let good = items(all).filter(|r| r["errors"].is_null());
            good.map(settings).collect()
        };
        let wanted = rules(&before["rules"]);
        if wanted != rules(&now["rules"]) {
            let old: Vec<&Value> = items(&now["rules"]).collect();
            self.replace_rules(guest, &old, &[], wanted).await?;
        }
        let mut options = settings(&before["options"]);
        let gone: Vec<&str> = settings(&now["options"])
            .into_iter()
            .map(|(key, _)| key)
            .filter(|key| before["options"][*key].is_null())
            .collect();
        if !gone.is_empty() {
            options.push(("delete", gone.join(",")));
        }
        if options.is_empty() {
            return Ok(());
        }
        self.change(Method::PUT, &format!("{base}/options"), options)
            .await
    }
}

pub(super) fn is_ours(rule: &&Value) -> bool {
    rule["comment"].as_str().is_some_and(|c| c.trim() == OURS)
}

/// What the panel wants, in the words of Proxmox VE.
pub(super) fn wanted_rules(firewall: &Firewall) -> Vec<Params<'static>> {
    let mut wanted: Vec<Params<'static>> = firewall.rules.iter().flat_map(rule).collect();
    if firewall.block_smtp {
        wanted.push(vec![
            ("type", "out".into()),
            ("action", "REJECT".into()),
            ("proto", "tcp".into()),
            ("dport", "25".into()),
        ]);
    }
    wanted
}

/// What can be set of an alias, a set, an entry of one, a rule or the options.
const SETTINGS: [&str; 25] = [
    "name",
    "cidr",
    "nomatch",
    "comment",
    "type",
    "action",
    "enable",
    "macro",
    "iface",
    "source",
    "dest",
    "proto",
    "sport",
    "dport",
    "icmp-type",
    "log",
    "dhcp",
    "ndp",
    "radv",
    "ipfilter",
    "macfilter",
    "policy_in",
    "policy_out",
    "log_level_in",
    "log_level_out",
];

/// Something Proxmox VE listed, as it takes it back.
fn settings(listed: &Value) -> Params<'static> {
    let text = |value: &Value| match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(u8::from(*b).to_string()),
        _ => None,
    };
    SETTINGS
        .iter()
        .filter_map(|key| Some((*key, text(&listed[*key])?)))
        .collect()
}

/// A rule in the words of Proxmox VE, which counts ICMP of IPv6 as something else.
fn rule(rule: &Rule) -> Vec<Params<'static>> {
    let v6 = rule.source.as_ref().map(|s| s.addr.is_ipv6());
    let protos: &[Option<&str>] = match (rule.proto, v6) {
        (Proto::Any, _) => &[None],
        (Proto::Tcp, _) => &[Some("tcp")],
        (Proto::Udp, _) => &[Some("udp")],
        (Proto::Icmp, Some(false)) => &[Some("icmp")],
        (Proto::Icmp, Some(true)) => &[Some("ipv6-icmp")],
        (Proto::Icmp, None) => &[Some("icmp"), Some("ipv6-icmp")],
    };
    let of = |proto: &Option<&str>| {
        let action = if rule.accept { "ACCEPT" } else { "DROP" };
        let mut params: Params<'static> = vec![("type", "in".into()), ("action", action.into())];
        params.extend(proto.map(|p| ("proto", p.to_string())));
        params.extend(rule.ports.clone().map(|p| ("dport", p)));
        params.extend(rule.source.as_ref().map(|s| ("source", s.to_string())));
        params
    };
    protos.iter().map(of).collect()
}

pub(super) fn check_limits(limits: &Limits) -> Result<()> {
    if limits.cpu.is_some_and(|c| !(0.01..=128.0).contains(&c)) {
        return invalid("the CPU limit goes from 0.01 to 128 cores");
    }
    if limits.disk_iops.is_some_and(|n| n < 10) || limits.disk_mbps == Some(0) {
        return invalid("a disk this slow would never start a system");
    }
    Ok(())
}

pub(super) fn check_rule(rule: &Rule) -> Result<()> {
    let Some(ports) = &rule.ports else {
        return Ok(());
    };
    if !matches!(rule.proto, Proto::Tcp | Proto::Udp) {
        return invalid("only TCP and UDP have ports");
    }
    let port = |p: &str| {
        let digits = !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
        digits.then(|| p.parse::<u16>().ok()).flatten()
    };
    let fine = |part: &str| match part.split_once(':') {
        Some((from, to)) => matches!((port(from), port(to)), (Some(a), Some(b)) if a < b),
        None => port(part).is_some(),
    };
    if ports.split(',').all(fine) {
        Ok(())
    } else {
        invalid(&format!("'{ports}' are no ports"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_ports_are_ports() {
        let with = |proto, ports: &str| {
            check_rule(&Rule {
                accept: true,
                proto,
                ports: Some(ports.into()),
                source: None,
            })
        };
        for good in ["22", "80,443", "8000:8100,22"] {
            assert!(with(Proto::Tcp, good).is_ok(), "{good}");
        }
        for bad in ["", "ssh", "9:8", "70000", "1,", "+1", "1:2:3", "22 -j x"] {
            assert!(with(Proto::Udp, bad).is_err(), "{bad}");
        }
        assert!(with(Proto::Icmp, "22").is_err());
    }
}
