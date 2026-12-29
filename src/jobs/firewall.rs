//! What a machine may take from its node and who may talk to it.

use reqwest::Method;
use thorn_idc_protocol::{Firewall, Limits, Proto, Rule};

use super::{Guest, Run, invalid, items};
use crate::guest;
use crate::pve::{Params, Result, number};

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
        let disk = (!guest.container)
            .then(|| guest::main_disk(&guest.config))
            .flatten();
        if let Some((key, _)) = &disk {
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
    /// is never without.
    pub(super) async fn set_firewall(&self, guest: &Guest, firewall: &Firewall) -> Result<()> {
        firewall.rules.iter().try_for_each(check_rule)?;
        let path = format!("{}/firewall/rules", guest.path);
        let mut wanted: Vec<Params<'static>> = firewall.rules.iter().flat_map(rule).collect();
        if firewall.block_smtp {
            wanted.push(vec![
                ("type", "out".into()),
                ("action", "REJECT".into()),
                ("proto", "tcp".into()),
                ("dport", "25".into()),
            ]);
        }
        let old = self.pve.get(&path).await?;
        let mut old: Vec<usize> = items(&old)
            .filter(|r| r["comment"].as_str().is_some_and(|c| c.trim() == OURS))
            .filter_map(|r| Some(number(&r["pos"])? as usize))
            .collect();
        // Each new rule goes to the top.
        let new = wanted.len();
        for mut params in wanted.into_iter().rev() {
            params.extend([("enable", "1".into()), ("comment", OURS.into())]);
            self.change(Method::POST, &path, params).await?;
        }
        old.sort_unstable();
        for pos in old.into_iter().rev() {
            let path = format!("{path}/{}", pos + new);
            self.change(Method::DELETE, &path, vec![]).await?;
        }
        let policy = if firewall.closed { "DROP" } else { "ACCEPT" };
        let options = vec![
            ("enable", "1".into()),
            ("policy_in", policy.into()),
            ("policy_out", "ACCEPT".into()),
        ];
        let path = format!("{}/firewall/options", guest.path);
        self.change(Method::PUT, &path, options).await
    }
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
