//! Every job is written down before it starts and keeps its outcome, so none runs twice and
//! none is lost, whatever happens to the agent, the panel or the connection between them.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};
use thorn_idc_protocol::{ErrorCode, Job, JobError, JobState, Step};
use tokio::sync::watch;

/// How long an outcome the panel has stored is kept, should it send the job again.
const KEEP_SECS: u64 = 30 * 24 * 3600;

#[derive(Clone, Serialize, Deserialize)]
struct Record {
    id: String,
    /// Order of arrival.
    seq: u64,
    /// Gone once the job is finished: it may hold a password.
    job: Option<Job>,
    state: JobState,
    /// The last task it started in Proxmox VE.
    task: Option<String>,
    /// What the job needs to know if it has to go on after a restart.
    memo: Option<Value>,
    /// Nobody wants it any more.
    #[serde(default)]
    cancelled: bool,
    acknowledged: bool,
    updated_at: u64,
    /// Counts up over all records; tells a connection what it has not sent yet.
    #[serde(skip)]
    version: u64,
}

impl Record {
    /// For one that a newer version wrote, or that the disk lost. Nobody can tell how far the
    /// job came, so it must not run again: it may delete something.
    fn unreadable(id: &str) -> Self {
        let error = JobError {
            code: ErrorCode::Agent,
            message: "the agent cannot read its record of this job; see how the machine is \
                      before you try again"
                .into(),
        };
        Self {
            id: id.to_string(),
            seq: 0,
            job: None,
            state: JobState::Failed { error },
            task: None,
            memo: None,
            cancelled: false,
            acknowledged: false,
            updated_at: now(),
            version: 1,
        }
    }
}

struct Records {
    by_id: HashMap<String, Record>,
    next_seq: u64,
}

pub struct Journal {
    dir: PathBuf,
    records: Mutex<Records>,
    version: watch::Sender<u64>,
}

impl Journal {
    pub fn open(state_dir: &Path) -> io::Result<Self> {
        let dir = state_dir.join("jobs");
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        let mut by_id = HashMap::new();
        let mut next_seq = 0;
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.extension().is_none_or(|e| e != "json") {
                continue;
            }
            let record = match serde_json::from_slice(&std::fs::read(&path)?) {
                Ok(record) => record,
                Err(err) => {
                    let id = path.file_stem().unwrap_or_default().to_string_lossy();
                    let record = Record::unreadable(&id);
                    set_aside(&path, &err)?;
                    write_file(&path, &serde_json::to_vec(&record)?)?;
                    record
                }
            };
            next_seq = next_seq.max(record.seq + 1);
            by_id.insert(
                record.id.clone(),
                Record {
                    version: 1,
                    ..record
                },
            );
        }
        let journal = Self {
            dir,
            records: Mutex::new(Records { by_id, next_seq }),
            version: watch::Sender::new(1),
        };
        journal.forget_old();
        Ok(journal)
    }

    /// Takes a job on. False if it is known already, whether finished or not.
    pub fn accept(&self, job: &Job) -> io::Result<bool> {
        let mut records = self.lock();
        if let Some(known) = records.by_id.get_mut(&job.id) {
            // The panel asks again, so it does not have the outcome.
            known.acknowledged = false;
            known.version = self.next_version();
            return Ok(false);
        }
        let record = Record {
            id: job.id.clone(),
            seq: records.next_seq,
            job: Some(job.clone()),
            state: JobState::Running {
                step: Step::Accepted,
                percent: None,
            },
            task: None,
            memo: None,
            cancelled: false,
            acknowledged: false,
            updated_at: now(),
            version: self.next_version(),
        };
        self.write(&record)?;
        records.next_seq += 1;
        records.by_id.insert(job.id.clone(), record);
        drop(records);
        self.forget_old();
        Ok(true)
    }

    /// Jobs to go on with after a start, oldest first.
    pub fn unfinished(&self) -> Vec<Job> {
        let records = self.lock();
        let mut open: Vec<&Record> = records.by_id.values().filter(|r| r.job.is_some()).collect();
        open.sort_by_key(|r| r.seq);
        open.iter().filter_map(|r| r.job.clone()).collect()
    }

    pub fn step(&self, id: &str, step: Step) {
        // Not worth writing down.
        if let Some(record) = self.lock().by_id.get_mut(id) {
            let percent = None;
            record.state = JobState::Running { step, percent };
            record.version = self.next_version();
        }
    }

    /// How far the step is that runs.
    pub fn percent(&self, id: &str, now: u8) {
        if let Some(record) = self.lock().by_id.get_mut(id)
            && let JobState::Running { percent, .. } = &mut record.state
            && *percent != Some(now)
        {
            *percent = Some(now);
            record.version = self.next_version();
        }
    }

    /// Notes that nobody wants a job any more. What is done by now stays done.
    pub fn cancel(&self, id: &str) {
        let open = |r: &Record| r.job.is_some() && !r.cancelled;
        if self.lock().by_id.get(id).is_some_and(open) {
            self.update(id, |r| r.cancelled = true);
        }
    }

    pub fn is_cancelled(&self, id: &str) -> bool {
        self.lock().by_id.get(id).is_some_and(|r| r.cancelled)
    }

    pub fn note_task(&self, id: &str, task: &str) {
        self.update(id, |r| r.task = Some(task.to_string()));
    }

    pub fn set_memo(&self, id: &str, memo: Value) {
        self.update(id, |r| r.memo = Some(memo));
    }

    /// The last task and the memo of an earlier run.
    pub fn earlier(&self, id: &str) -> (Option<String>, Option<Value>) {
        let records = self.lock();
        let record = records.by_id.get(id);
        record.map_or((None, None), |r| (r.task.clone(), r.memo.clone()))
    }

    pub fn finish(&self, id: &str, state: JobState) {
        self.update(id, |r| {
            r.state = state;
            r.job = None;
            r.task = None;
            r.memo = None;
        });
    }

    pub fn acknowledge(&self, id: &str) {
        // Not while it runs: that would be about an earlier outcome.
        if self.lock().by_id.get(id).is_some_and(|r| r.job.is_none()) {
            self.update(id, |r| r.acknowledged = true);
        }
    }

    /// News for a connection that has sent everything up to `seen`, in order.
    pub fn since(&self, seen: u64) -> (Vec<(String, JobState)>, u64) {
        let records = self.lock();
        let mut news: Vec<&Record> = records
            .by_id
            .values()
            .filter(|r| r.version > seen && !r.acknowledged)
            .collect();
        news.sort_by_key(|r| (r.version, r.seq));
        let news = news.iter().map(|r| (r.id.clone(), r.state.clone()));
        (news.collect(), *self.version.borrow())
    }

    /// Changes whenever `since` has something new.
    pub fn watch(&self) -> watch::Receiver<u64> {
        self.version.subscribe()
    }

    fn update(&self, id: &str, change: impl FnOnce(&mut Record)) {
        let mut records = self.lock();
        let Some(record) = records.by_id.get_mut(id) else {
            return;
        };
        change(record);
        record.updated_at = now();
        record.version = self.next_version();
        if let Err(err) = self.write(record) {
            tracing::error!(job = id, %err, "cannot write the state of a job");
        }
    }

    /// Call with the records locked, so that versions and records match.
    fn next_version(&self) -> u64 {
        self.version.send_modify(|v| *v += 1);
        *self.version.borrow()
    }

    fn write(&self, record: &Record) -> io::Result<()> {
        write_file(&self.path(&record.id), &serde_json::to_vec(record)?)
    }

    fn path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn forget_old(&self) {
        let limit = now().saturating_sub(KEEP_SECS);
        let mut records = self.lock();
        records.by_id.retain(|id, r| {
            let old = r.acknowledged && r.updated_at < limit;
            if old && let Err(err) = std::fs::remove_file(self.path(id)) {
                tracing::warn!(job = %id, %err, "cannot delete an old job");
            }
            !old
        });
    }

    fn lock(&self) -> MutexGuard<'_, Records> {
        self.records.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Keeps a file that makes no sense for whoever wants to look, out of the way of the agent: it
/// has to run, or nobody is suspended and no traffic counts.
pub fn set_aside(path: &Path, why: &dyn std::fmt::Display) -> io::Result<()> {
    let to = path.with_extension("bad");
    tracing::error!(file = %path.display(), %why, "cannot read this; it is now {}", to.display());
    std::fs::rename(path, to)
}

/// Replaces a file so that a crash leaves either the old or the new content.
pub fn write_file(path: &Path, content: &[u8]) -> io::Result<()> {
    let next = path.with_extension("tmp");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&next)?;
    file.write_all(content)?;
    file.sync_all()?;
    std::fs::rename(&next, path)?;
    if let Some(dir) = path.parent() {
        std::fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_that_makes_no_sense_stops_nothing_and_runs_nothing() {
        let dir = std::env::temp_dir().join(format!("orris-journal-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("jobs")).unwrap();
        let file = dir.join("jobs/j1.json");
        std::fs::write(
            &file,
            r#"{"id":"j1","job":{"action":{"kind":"from_later"}}}"#,
        )
        .unwrap();
        // The second time it finds what it made of it.
        for _ in 0..2 {
            let journal = Journal::open(&dir).unwrap();
            assert!(journal.unfinished().is_empty());
            let job = serde_json::json!({ "id": "j1", "instance": "i1", "vmid": 1001,
                "action": { "kind": "destroy" } });
            assert!(
                !journal
                    .accept(&serde_json::from_value(job).unwrap())
                    .unwrap()
            );
            let (news, _) = journal.since(0);
            assert!(matches!(&news[..], [(id, JobState::Failed { .. })] if id == "j1"));
        }
        assert!(dir.join("jobs/j1.bad").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
