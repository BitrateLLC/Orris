//! Hands jobs to machines: one at a time per machine and in order, several machines at once.
//! Those that copy whole disks have places of their own, so that they never keep a machine
//! from being stopped or suspended.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use thorn_idc_protocol::{Action, ErrorCode, Job, JobError, JobResult, JobState};
use tokio::sync::Semaphore;

use crate::config::Config;
use crate::jobs::{Run, check_job};
use crate::journal::Journal;
use crate::pve::{Pve, Result, fail};
use crate::usage::Ledger;

pub struct Worker {
    config: Arc<Config>,
    pub pve: Arc<Pve>,
    pub journal: Arc<Journal>,
    pub ledger: Arc<Ledger>,
    slow: Semaphore,
    quick: Semaphore,
    /// Waiting jobs by machine; an entry exists as long as somebody works on it.
    queues: Mutex<HashMap<u32, VecDeque<Job>>>,
}

impl Worker {
    pub fn new(
        pve: Arc<Pve>,
        journal: Arc<Journal>,
        ledger: Arc<Ledger>,
        config: Arc<Config>,
    ) -> Arc<Self> {
        let parallel = config.parallel_jobs;
        Arc::new(Self {
            config,
            pve,
            journal,
            ledger,
            slow: Semaphore::new(parallel),
            quick: Semaphore::new(parallel),
            queues: Mutex::default(),
        })
    }

    /// Goes on with what an earlier run of the agent left.
    pub fn resume(self: &Arc<Self>) {
        for job in self.journal.unfinished() {
            tracing::info!(job = %job.id, vmid = job.vmid, "going on with a job");
            self.enqueue(job);
        }
    }

    /// Takes a job from the panel. An error means that it was refused and nothing happened.
    pub fn submit(self: &Arc<Self>, job: Job) -> Result<()> {
        check_job(&job)?;
        let new = self.journal.accept(&job).map_err(|err| JobError {
            code: ErrorCode::Agent,
            message: format!("the agent cannot write down the job: {err}"),
        })?;
        if new {
            tracing::info!(job = %job.id, vmid = job.vmid, action = ?job.action, "new job");
            self.enqueue(job);
        }
        Ok(())
    }

    /// Gives a job up. One that waits for its turn ends at once; the others see to it
    /// themselves.
    pub fn cancel(&self, id: &str) {
        self.journal.cancel(id);
        let mut queues = self.queues.lock().unwrap_or_else(PoisonError::into_inner);
        let mut waited = false;
        for queue in queues.values_mut() {
            let all = queue.len();
            queue.retain(|job| job.id != id);
            waited |= queue.len() < all;
        }
        drop(queues);
        if waited {
            tracing::info!(job = id, "cancelled before it began");
            let error = cancelled();
            self.journal.finish(id, JobState::Failed { error });
        }
    }

    /// Returns once a job is cancelled.
    async fn until_cancelled(&self, id: &str) {
        let mut news = self.journal.watch();
        while !self.journal.is_cancelled(id) {
            if news.changed().await.is_err() {
                return std::future::pending().await;
            }
        }
    }

    fn enqueue(self: &Arc<Self>, job: Job) {
        let vmid = job.vmid;
        let mut queues = self.queues.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(queue) = queues.get_mut(&vmid) {
            queue.push_back(job);
            return;
        }
        queues.insert(vmid, VecDeque::from([job]));
        drop(queues);
        let worker = Arc::clone(self);
        tokio::spawn(async move {
            while let Some(job) = worker.next(vmid) {
                worker.run(&job).await;
            }
        });
    }

    fn next(&self, vmid: u32) -> Option<Job> {
        let mut queues = self.queues.lock().unwrap_or_else(PoisonError::into_inner);
        let job = queues.get_mut(&vmid)?.pop_front();
        if job.is_none() {
            queues.remove(&vmid);
        }
        job
    }

    async fn run(self: &Arc<Self>, job: &Job) {
        let places = if is_slow(&job.action) {
            &self.slow
        } else {
            &self.quick
        };
        let _permit = tokio::select! {
            permit = places.acquire() => permit.ok(),
            // It sees that before it does anything, so it needs no place.
            () = self.until_cancelled(&job.id) => None,
        };
        let (worker, mine) = (Arc::clone(self), job.clone());
        let work = async move {
            let run = Run {
                config: &worker.config,
                pve: &worker.pve,
                journal: &worker.journal,
                ledger: &worker.ledger,
                job: &mine,
            };
            run.go().await
        };
        let state = match whatever_happens(work).await {
            Ok(result) => {
                tracing::info!(job = %job.id, vmid = job.vmid, "job done");
                match job.action {
                    Action::ClearBackups
                    | Action::BuildTemplate { .. }
                    | Action::DeleteTemplate => {}
                    Action::Destroy => self.ledger.forget(&job.instance, job.vmid),
                    _ => self.ledger.learn(&job.instance, job.vmid),
                }
                JobState::Succeeded { result }
            }
            Err(error) => {
                tracing::warn!(job = %job.id, vmid = job.vmid, code = ?error.code, %error, "job failed");
                JobState::Failed { error }
            }
        };
        self.journal.finish(&job.id, state);
    }
}

pub fn cancelled() -> JobError {
    JobError {
        code: ErrorCode::Cancelled,
        message: "cancelled".into(),
    }
}

/// A mistake in the agent ends the job, not the queue of its machine: that one could not even
/// be suspended any more.
async fn whatever_happens(
    work: impl Future<Output = Result<JobResult>> + Send + 'static,
) -> Result<JobResult> {
    match tokio::spawn(work).await {
        Ok(result) => result,
        Err(err) => fail(ErrorCode::Agent, format!("the agent made a mistake: {err}")),
    }
}

/// Whether a job may take minutes or hours, as it copies disks or waits for one that does.
fn is_slow(action: &Action) -> bool {
    match action {
        Action::Create(_)
        | Action::Reinstall(_)
        | Action::Destroy
        | Action::CreateSnapshot { .. }
        | Action::RollbackSnapshot { .. }
        | Action::DeleteSnapshot { .. }
        | Action::CreateBackup { .. }
        | Action::RestoreBackup { .. }
        | Action::DeleteBackup { .. }
        | Action::CreateDisk(_)
        | Action::DeleteDisk { .. }
        | Action::ClearBackups
        | Action::BuildTemplate { .. }
        | Action::DeleteTemplate
        | Action::Migrate { .. } => true,
        Action::Start
        | Action::Shutdown
        | Action::Stop
        | Action::Reboot
        | Action::Reset
        | Action::Suspend
        | Action::Unsuspend
        | Action::Resize(_)
        | Action::SetNetwork(_)
        | Action::SetPassword { .. }
        | Action::ListSnapshots
        | Action::SetLimits(_)
        | Action::SetFirewall(_)
        | Action::StartRescue { .. }
        | Action::EndRescue
        | Action::SetHa { .. }
        | Action::Adopt { .. }
        | Action::GrowDisk(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_mistake_is_an_outcome() {
        let nothing: Vec<JobResult> = Vec::new();
        let result = whatever_happens(async move { Ok(nothing[0].clone()) }).await;
        assert_eq!(result.unwrap_err().code, ErrorCode::Agent);
    }
}
