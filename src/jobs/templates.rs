//! Templates made from the images the distributions publish.
//!
//! That takes root on the node: the guest agent goes into the image before it is one of
//! Proxmox VE. So, as for an upgrade, the agent only leaves a note; `orris-template.path` has
//! systemd run the installer, which knows what it may make, and that says how it went in files
//! only it can write.

use std::time::{Duration, Instant};
use thorn_idc_protocol::{ErrorCode, JobResult};
use tokio::sync::Mutex;

use super::{Run, check_name, invalid};
use crate::journal::write_file;
use crate::pve::{Result, fail};

/// What the installer knows how to make.
pub const SYSTEMS: [&str; 6] = [
    "debian-12",
    "debian-13",
    "ubuntu-22.04",
    "ubuntu-24.04",
    "almalinux-9",
    "rocky-9",
];
/// See `orris-template.path`.
const NOTE: &str = "template-request";
/// Downloads a system and installs something in it.
const LIMIT: Duration = Duration::from_secs(2 * 3600);

impl Run<'_> {
    pub(super) async fn build_template(&self, system: &str, storage: &str) -> Result<JobResult> {
        if !SYSTEMS.contains(&system) {
            return invalid("the agent does not know how to make this template");
        }
        check_name("storage", storage)?;
        self.ask_installer(&format!("build {} {system} {storage}", self.job.vmid))
            .await
    }

    pub(super) async fn delete_template(&self) -> Result<JobResult> {
        self.ask_installer(&format!("delete {}", self.job.vmid))
            .await
    }

    async fn ask_installer(&self, what: &str) -> Result<JobResult> {
        if !self.config.can_build {
            return fail(
                ErrorCode::Unsupported,
                "Orris is not installed in a way that it can make templates",
            );
        }
        // There is one note, and the installer does one thing at a time.
        static ONE: Mutex<()> = Mutex::const_new(());
        let _one = ONE.lock().await;
        let note = self.config.state_dir.join(NOTE);
        let started = Instant::now();
        let mut asked = false;
        while started.elapsed() < LIMIT {
            // One may be there from before a restart. It does not hurt to ask twice for the same.
            if !asked && self.result().is_none() && !note.exists() {
                let text = format!("{} {what}\n", self.job.id);
                write_file(&note, text.as_bytes())
                    .map_err(|err| super::agent_trouble(&format!("cannot ask for it: {err}")))?;
                asked = true;
            }
            if let Some(result) = self.result() {
                return match result.strip_prefix("done") {
                    Some(rest) => Ok(JobResult {
                        warning: Some(rest.trim().to_string()).filter(|w| !w.is_empty()),
                        ..JobResult::default()
                    }),
                    None => fail(ErrorCode::Pve, result),
                };
            }
            tokio::time::sleep(self.config.poll_every).await;
        }
        fail(ErrorCode::Timeout, "making the template does not finish")
    }

    /// How this job went, once it is over.
    fn result(&self) -> Option<String> {
        let file = self.config.template_results.join(&self.job.id);
        let text = std::fs::read_to_string(file).ok()?;
        Some(text.trim().to_string())
    }
}
