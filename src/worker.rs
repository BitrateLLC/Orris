//! Hands jobs to machines: one at a time per machine and in order, several machines at once.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use thorn_idc_protocol::{Action, ErrorCode, Job, JobError, JobState};
use tokio::sync::Semaphore;

use crate::jobs::{Run, check_job};
use crate::journal::Journal;
use crate::pve::Pve;
use crate::usage::Ledger;

pub struct Worker {
    pub pve: Arc<Pve>,
    pub journal: Arc<Journal>,
    pub ledger: Arc<Ledger>,
    permits: Semaphore,
    /// Waiting jobs by machine; an entry exists as long as somebody works on it.
    queues: Mutex<HashMap<u32, VecDeque<Job>>>,
}

impl Worker {
    pub fn new(
        pve: Arc<Pve>,
        journal: Arc<Journal>,
        ledger: Arc<Ledger>,
        parallel: usize,
    ) -> Arc<Self> {
        Arc::new(Self {
            pve,
            journal,
            ledger,
            permits: Semaphore::new(parallel),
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
    pub fn submit(self: &Arc<Self>, job: Job) -> Result<(), JobError> {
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

    async fn run(&self, job: &Job) {
        let _permit = self.permits.acquire().await;
        let run = Run {
            pve: &self.pve,
            journal: &self.journal,
            job,
        };
        let state = match run.go().await {
            Ok(result) => {
                tracing::info!(job = %job.id, vmid = job.vmid, "job done");
                match job.action {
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
