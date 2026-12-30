//! Recovery checkpoints (ADR-0026, C3): `recovery.json` in the state directory, written in order
//! by one background thread.
//!
//! Unlike `state.json`, an unreadable file is an error and stays untouched: starting empty would
//! let the host repeat work that may already have run.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, SyncSender, TrySendError, channel, sync_channel};
use std::thread::{self, JoinHandle};

use menel_ipc::msg::RecoveryRecord;
use serde::{Deserialize, Serialize};

const FILE: &str = "recovery.json";
const TMP_FILE: &str = "recovery.json.tmp";
const VERSION: u32 = 1;
const MAX_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_TASKS: usize = 32;
/// Absorb concurrent launches. Unchanged tasks share storage across snapshots.
const QUEUE: usize = 64;

pub(crate) type Records = BTreeMap<u64, Arc<RecoveryRecord>>;

/// Read before the rest so a newer format is reported as such, whatever its shape.
#[derive(Deserialize)]
struct Header {
    version: u32,
}

/// Tasks are a list, not a map, so that duplicate ids are detected instead of merged.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document<T> {
    version: u32,
    next: u64,
    tasks: Vec<T>,
}

struct Job {
    records: Records,
    next: u64,
    done: Sender<io::Result<()>>,
}

pub(crate) struct Store {
    jobs: Option<SyncSender<Job>>,
    worker: Option<JoinHandle<()>>,
}

impl Store {
    /// Loads the checkpoint of `dir` and starts the writer. The returned id is the next free task
    /// id. A missing file gives no records; a malformed, oversized or unknown-version file is an
    /// error. Blocks on file I/O.
    pub(crate) fn open(dir: &Path) -> io::Result<(Self, Records, u64)> {
        let (records, next) = load(&dir.join(FILE))?;
        let (jobs, queue) = sync_channel(QUEUE);
        let dir = dir.to_path_buf();
        let worker = thread::Builder::new()
            .name("menel-recovery".into())
            .spawn(move || write_loop(dir, queue))?;
        let store = Self {
            jobs: Some(jobs),
            worker: Some(worker),
        };
        Ok((store, records, next))
    }

    /// Queues a snapshot without blocking. The receiver yields the result once the snapshot is on
    /// disk. `Err` means nothing was queued: `WouldBlock` when the writer is behind,
    /// `InvalidInput` when the snapshot breaks a limit or an id invariant.
    pub(crate) fn save(
        &self,
        records: &Records,
        next: u64,
    ) -> io::Result<Receiver<io::Result<()>>> {
        self.enqueue(records, next)
            .inspect_err(|e| hlog!("recovery checkpoint not queued: {e}"))
    }

    fn enqueue(&self, records: &Records, next: u64) -> io::Result<Receiver<io::Result<()>>> {
        let invalid = |what: &str| io::Error::new(io::ErrorKind::InvalidInput, what);
        if records.len() > MAX_TASKS {
            return Err(invalid("too many tasks"));
        }
        if records.iter().any(|(id, record)| *id != record.id) {
            return Err(invalid("record stored under another task id"));
        }
        if next == 0 || records.last_key_value().is_some_and(|(id, _)| *id >= next) {
            return Err(invalid("next task id is not ahead of every record"));
        }
        let stopped = || io::Error::new(io::ErrorKind::BrokenPipe, "recovery writer stopped");
        let (done, result) = channel();
        let job = Job {
            records: records.clone(),
            next,
            done,
        };
        self.jobs
            .as_ref()
            .ok_or_else(stopped)?
            .try_send(job)
            .map_err(|e| match e {
                TrySendError::Full(_) => {
                    io::Error::new(io::ErrorKind::WouldBlock, "recovery writer is behind")
                }
                TrySendError::Disconnected(_) => stopped(),
            })?;
        Ok(result)
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        // Closing the channel lets the writer finish what is queued and exit.
        drop(self.jobs.take());
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            hlog!("recovery writer panicked; queued checkpoints may be lost");
        }
    }
}

fn write_loop(dir: PathBuf, queue: Receiver<Job>) {
    for job in queue {
        let result = write(&dir, &job.records, job.next);
        if let Err(e) = &result {
            hlog!("cannot write recovery checkpoint in {}: {e}", dir.display());
        }
        // The caller may not be waiting for the result.
        let _ = job.done.send(result);
    }
}

fn write(dir: &Path, records: &Records, next: u64) -> io::Result<()> {
    let json = serde_json::to_vec(&Document {
        version: VERSION,
        next,
        tasks: records.values().map(Arc::as_ref).collect(),
    })
    .map_err(io::Error::other)?;
    if json.len() > MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("checkpoint of {} bytes exceeds {MAX_BYTES}", json.len()),
        ));
    }
    let tmp = dir.join(TMP_FILE);
    let mut file = File::create(&tmp)?;
    file.write_all(&json)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, dir.join(FILE))?;
    // The rename is durable only once the directory is synced. Some platforms cannot open a
    // directory as a file; there the rename is left to the filesystem.
    if let Ok(dir) = File::open(dir) {
        dir.sync_all()?;
    }
    Ok(())
}

fn load(path: &Path) -> io::Result<(Records, u64)> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((Records::new(), 1)),
        Err(e) => return Err(e),
    };
    let mut json = Vec::new();
    file.take(MAX_BYTES as u64 + 1).read_to_end(&mut json)?;
    parse(&json).map_err(|why| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unusable {}: {why}", path.display()),
        )
    })
}

fn parse(json: &[u8]) -> Result<(Records, u64), String> {
    if json.len() > MAX_BYTES {
        return Err(format!("larger than {MAX_BYTES} bytes"));
    }
    let header: Header = serde_json::from_slice(json).map_err(|e| e.to_string())?;
    if header.version != VERSION {
        return Err(format!("unknown version {}", header.version));
    }
    let document: Document<RecoveryRecord> =
        serde_json::from_slice(json).map_err(|e| e.to_string())?;
    if document.tasks.len() > MAX_TASKS {
        return Err(format!("more than {MAX_TASKS} tasks"));
    }
    let mut records = Records::new();
    let mut next = document.next.max(1);
    for record in document.tasks {
        let id = record.id;
        let after = id.checked_add(1).ok_or("task id out of range")?;
        next = next.max(after);
        if id == 0
            || std::iter::once(record.parent)
                .chain(
                    record
                        .tracks
                        .iter()
                        .flat_map(|t| [t.worker, t.check])
                        .flatten(),
                )
                .any(|s| s.0 == 0 || s.0 >= u64::MAX - 1)
        {
            return Err("invalid task or session id".into());
        }
        if records.insert(id, Arc::new(record)).is_some() {
            return Err(format!("duplicate task id {id}"));
        }
    }
    Ok((records, next))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("mh-recovery-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn empty_records_round_trip() {
        let dir = temp_dir("empty");
        let (store, records, next) = Store::open(&dir).unwrap();
        assert!(records.is_empty());
        assert_eq!(next, 1);
        store.save(&records, 7).unwrap().recv().unwrap().unwrap();
        drop(store);
        let (_store, records, next) = Store::open(&dir).unwrap();
        assert!(records.is_empty());
        assert_eq!(next, 7);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unusable_files_are_refused_and_kept() {
        let dir = temp_dir("corrupt");
        let oversized = vec![b' '; MAX_BYTES + 1];
        let inputs: [&[u8]; 5] = [
            b"",
            b"not json",
            br#"{"version":2,"shape":"new"}"#,
            br#"{"version":1,"next":1,"tasks":[],"extra":0}"#,
            &oversized,
        ];
        for input in inputs {
            fs::write(dir.join(FILE), input).unwrap();
            let error = Store::open(&dir).err().expect("must be refused");
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert!(fs::read(dir.join(FILE)).unwrap() == input);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn queued_writes_apply_in_order_before_drop_returns() {
        let dir = temp_dir("order");
        let (store, records, _) = Store::open(&dir).unwrap();
        let results: Vec<_> = (1..=QUEUE as u64)
            .map(|next| store.save(&records, next).unwrap())
            .collect();
        drop(store);
        for result in results {
            result.try_recv().unwrap().unwrap();
        }
        let (_store, _, next) = Store::open(&dir).unwrap();
        assert_eq!(next, QUEUE as u64);
        let _ = fs::remove_dir_all(&dir);
    }
}
