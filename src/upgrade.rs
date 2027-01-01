//! Replacing the agent on the word of the panel.
//!
//! The agent has no right to change programs. It leaves a note for `orris-upgrade.path`,
//! which has systemd run the installer as root; that one only takes releases of this
//! project that are newer.

use std::path::Path;
use thorn_idc_protocol as protocol;

use crate::config::Config;
use crate::journal::write_file;

/// Where the installer looks; see `orris-upgrade.path`.
const NOTE: &str = "upgrade-request";

pub fn features(config: &Config) -> Vec<String> {
    use protocol::{
        ADOPT, BACKUPS, COMPARE, CONTAINERS, DISKS, FIREWALL, FULL_BACKUPS, HA, LIMITS, MIGRATE,
        PRIVATE, RESCUE, TASKS, TEMPLATES, UPGRADE,
    };
    let mut names = vec![
        LIMITS,
        FIREWALL,
        BACKUPS,
        RESCUE,
        MIGRATE,
        CONTAINERS,
        DISKS,
        PRIVATE,
        TASKS,
        COMPARE,
        ADOPT,
        FULL_BACKUPS,
    ];
    names.extend(config.can_upgrade.then_some(UPGRADE));
    names.extend(config.can_build.then_some(TEMPLATES));
    names.extend(config.pve_ha.then_some(HA));
    names.into_iter().map(str::to_string).collect()
}

pub fn request(config: &Config, version: &str) {
    if !config.can_upgrade || !is_release(version) {
        tracing::warn!(version, "cannot upgrade to this");
        return;
    }
    tracing::info!(version, "the panel asks for an upgrade");
    if let Err(err) = write_file(&config.state_dir.join(NOTE), version.as_bytes()) {
        tracing::error!(%err, "cannot ask for the upgrade");
    }
}

/// `v1.2.3`, or with something like `-rc.1` after it.
fn is_release(tag: &str) -> bool {
    let Some(rest) = tag.strip_prefix('v') else {
        return false;
    };
    let (number, pre) = rest.split_once('-').unwrap_or((rest, "x"));
    let digits = |p: &str| (1..=9).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit());
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'.';
    number.split('.').count() == 3
        && number.split('.').all(digits)
        && (1..=20).contains(&pre.len())
        && pre.bytes().all(word)
}

/// Whether the installer set up what is needed.
pub fn is_set_up() -> bool {
    Path::new("/etc/systemd/system/orris-upgrade.path").exists()
}

/// The same for making templates. The images are for this kind of machine only.
pub fn builds_templates() -> bool {
    cfg!(target_arch = "x86_64") && Path::new("/etc/systemd/system/orris-template.path").exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_releases_are_asked_for() {
        for good in ["v0.2.0", "v10.0.1-rc.1"] {
            assert!(is_release(good), "{good}");
        }
        for bad in [
            "0.2.0",
            "v0.2",
            "v0.2.0-",
            "v0.2.0/..",
            "v0.2.0 x",
            "v1.2.3.4",
            "v1..3",
        ] {
            assert!(!is_release(bad), "{bad}");
        }
    }
}
