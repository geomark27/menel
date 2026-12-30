//! One task can be attached to at most one parent, including during asynchronous Git checks.

use super::*;
use crate::git::verify::Input;
use crate::recovery::{Records, Store};
use menel_ipc::msg::{RecoveryAction, RecoveryRecord, ResourcePlan};

pub(super) type Receipt = Receiver<io::Result<()>>;

struct Removal {
    client: ClientId,
    parent: Option<SessionId>,
    record: Arc<RecoveryRecord>,
    receipt: Receipt,
}

pub(super) struct History {
    removals: Vec<Removal>,
    store: Option<Store>,
    records: Records,
    next: u64,
    pub(super) pending: BTreeMap<u64, SessionId>,
}

impl History {
    pub(super) fn open(dir: &Path, next_session: &mut u64) -> Self {
        let (store, records, next) = match Store::open(dir) {
            Ok((s, r, n)) => (Some(s), r, n),
            Err(e) => {
                hlog!("worktree queue recovery unavailable: {e}");
                (None, Records::new(), 1)
            }
        };
        // An intent can reach disk before state.json records the session allocator.
        for record in records.values() {
            for id in std::iter::once(record.parent).chain(
                record
                    .tracks
                    .iter()
                    .flat_map(|t| [t.worker, t.check])
                    .flatten(),
            ) {
                *next_session = (*next_session).max(id.0.saturating_add(1));
            }
        }
        Self {
            removals: Vec::new(),
            store,
            records,
            next,
            pending: BTreeMap::new(),
        }
    }

    pub(super) fn available(&self) -> Result<(), String> {
        if self.store.is_none() {
            return Err("recovery unavailable. Inspect recovery.json and the host log".into());
        }
        if self.records.len() + self.removals.len() >= crate::recovery::MAX_TASKS
            || self.next == u64::MAX
        {
            return Err(
                "task history full. Inspect queue history and discard an inactive task".into(),
            );
        }
        Ok(())
    }

    fn save(&self) -> io::Result<Receipt> {
        self.store
            .as_ref()
            .ok_or_else(|| io::Error::other("recovery unavailable"))?
            .save(&self.records, self.next)
    }

    pub(super) fn record(&mut self, queue: &TaskQueue) -> io::Result<Option<Receipt>> {
        let Some(record) = queue.checkpoint() else {
            return Ok(None);
        };
        if self.records.get(&record.id).map(|r| r.as_ref()) == Some(&record) {
            return Ok(None);
        }
        let id = record.id;
        let previous = self.records.insert(id, record.into());
        self.save().map(Some).inspect_err(|_| {
            self.records.remove(&id);
            if let Some(old) = previous {
                self.records.insert(id, old);
            }
        })
    }

    pub(super) fn register(&mut self, queue: &mut TaskQueue) -> Result<(), String> {
        self.available()?;
        queue.set_task_id(self.next);
        self.next += 1;
        self.record(queue).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub(super) fn clearing(&self, parent: SessionId) -> bool {
        self.removals.iter().any(|r| r.parent == Some(parent))
    }

    pub(super) fn forget(
        &mut self,
        id: u64,
        client: ClientId,
        parent: Option<SessionId>,
    ) -> Result<(), String> {
        let record = self.records.remove(&id).ok_or("unknown recovery task")?;
        match self.save() {
            Ok(receipt) => self.removals.push(Removal {
                client,
                parent,
                record,
                receipt,
            }),
            Err(e) => {
                self.records.insert(id, record);
                return Err(e.to_string());
            }
        }
        Ok(())
    }
}

fn inside(cwd: &str, tree: &str) -> bool {
    let cwd = cwd.replace('\\', "/").to_lowercase();
    let tree = tree.trim_end_matches('/').to_lowercase();
    cwd.strip_prefix(&tree)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn bad(message: impl Into<String>) -> HostMsg {
    err(ErrorCode::BadRequest, message)
}

impl Core {
    /// Confirm a destructive request only after the writer has acknowledged it.
    pub(super) fn finish_removals(&mut self) {
        use std::sync::mpsc::TryRecvError;
        let mut i = 0;
        while i < self.history.removals.len() {
            let result = match self.history.removals[i].receipt.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => {
                    i += 1;
                    continue;
                }
                Err(TryRecvError::Disconnected) => Err(io::Error::other("writer stopped")),
            };
            let Removal {
                client,
                parent,
                record,
                ..
            } = self.history.removals.swap_remove(i);
            let reply = if let Err(e) = result {
                self.history.records.insert(record.id, record);
                bad(format!("could not discard checkpoint: {e}"))
            } else if let Some(parent) = parent {
                self.queues.remove(&parent);
                HostMsg::QueueStatus {
                    parent,
                    jobs: 0,
                    paused: false,
                    tracks: Vec::new(),
                }
            } else {
                HostMsg::Recovery { tasks: Vec::new() }
            };
            self.deliver(client, reply);
        }
    }

    fn in_use(&self, record: &RecoveryRecord) -> bool {
        self.queues.values().any(|q| q.task_id() == Some(record.id))
            || self.sessions.values().any(|s| {
                s.is_active()
                    && record
                        .tracks
                        .iter()
                        .zip(&record.plan.tracks)
                        .any(|(t, tree)| {
                            t.worker == Some(s.info.id)
                                || t.check == Some(s.info.id)
                                || (s.info.kind == record.kind
                                    && (s
                                        .info
                                        .cwd
                                        .as_ref()
                                        .is_some_and(|cwd| inside(cwd, &tree.path))
                                        || s.launch
                                            .as_ref()
                                            .and_then(|l| l.cwd.as_ref())
                                            .is_some_and(|cwd| inside(cwd, &tree.path))))
                        })
            })
    }

    fn send_history(&mut self, client: ClientId, only: Option<u64>) {
        let tasks = self
            .history
            .records
            .values()
            .filter(|r| only.is_none_or(|id| id == r.id))
            .map(|r| {
                let mut row = r.as_ref().clone();
                row.fingerprint.clear();
                (
                    self.history.pending.contains_key(&r.id) || self.in_use(r),
                    row,
                )
            })
            .collect();
        self.deliver(client, HostMsg::Recovery { tasks });
    }

    /// `resources` only applies to `Recover`.
    pub(super) fn recovery_request(
        &mut self,
        client: ClientId,
        action: RecoveryAction,
        resources: Option<ResourcePlan>,
    ) {
        if self.history.store.is_none() {
            return self.deliver(
                client,
                bad("recovery unavailable. Inspect recovery.json and the host log"),
            );
        }
        let id = match &action {
            RecoveryAction::History => return self.send_history(client, None),
            RecoveryAction::Discard { id } | RecoveryAction::Recover { id, .. } => *id,
        };
        let Some(record) = self.history.records.get(&id) else {
            return self.deliver(client, bad("unknown recovery task"));
        };
        if self.history.pending.contains_key(&id) || self.in_use(record) {
            return self.deliver(
                client,
                bad("task or worktree already active. Inspect the live queue and sessions"),
            );
        }
        let RecoveryAction::Recover {
            parent,
            tracks,
            rules,
            ack_interrupted,
            ..
        } = action
        else {
            return match self.history.forget(id, client, None) {
                Ok(()) => (),
                Err(e) => self.deliver(client, bad(e)),
            };
        };
        if self.shutdown_deadline.is_some()
            || !self.session_running(parent)
            || self.queues.contains_key(&parent)
        {
            return self.deliver(client, bad("select a running parent without a queue"));
        }
        let Some(folder) = self.git_folder(parent) else {
            return self.deliver(client, bad("parent has no working directory"));
        };
        let Some(s) = self.sessions.get_mut(&parent) else {
            return;
        };
        if s.preparing.is_some()
            || s.info.kind != record.kind
            || tracks.iter().any(|t| t.kind != record.kind)
        {
            return self.deliver(client, bad("parent busy or execution environment changed"));
        }
        if !ack_interrupted && record.tracks.iter().any(|t| t.interrupted()) {
            return self.deliver(client,bad("inspect interrupted attempts and confirm no process is still working with --ack-interrupted"));
        }
        let restored = TaskQueue::restore(parent, record, tracks, rules, resources)
            .and_then(|q| check_supported(&q).map(|()| q));
        let queue = match restored {
            Ok(q) => q,
            Err(e) => return self.deliver(client, bad(e)),
        };
        let plan = &record.plan;
        let mut inputs = vec![Input {
            path: plan.root.clone(),
            branch: plan.branch.clone(),
            revision: plan.base.clone(),
        }];
        for (tree, t) in plan.tracks.iter().zip(&record.tracks) {
            if crate::git::worktree_path(&plan.root, &tree.branch) != tree.path {
                return self.deliver(client, bad("invalid recorded worktree path"));
            }
            inputs.push(Input {
                path: tree.path.clone(),
                branch: tree.branch.clone(),
                revision: t.revision.clone(),
            });
        }
        self.history.pending.insert(id, parent);
        s.preview = None;
        s.preparing = Some(Preparation {
            queue,
            applying: false,
        });
        s.git.push_change(Job::Recover {
            client,
            task: id,
            folder,
            inputs,
        });
        self.git_pump(parent);
    }

    pub(super) fn recovered(
        &mut self,
        parent: SessionId,
        client: ClientId,
        task: u64,
        folder: String,
        result: Result<(), String>,
    ) {
        if self.history.pending.get(&task) != Some(&parent) {
            return self.deliver(client, bad("recovery parent no longer available"));
        }
        self.history.pending.remove(&task);
        let Some(mut prep) = self
            .sessions
            .get_mut(&parent)
            .and_then(|s| s.preparing.take())
        else {
            return;
        };
        if let Err(e) = result {
            return self.deliver(client, bad(e));
        }
        if self.shutdown_deadline.is_some()
            || !self.session_running(parent)
            || self.git_folder(parent) != Some(folder)
            || self
                .history
                .records
                .get(&task)
                .is_none_or(|r| self.in_use(r))
            || !self.clients.contains_key(&client)
        {
            return self.deliver(client, bad("ownership changed while verifying recovery"));
        }
        prep.queue.pause();
        if let Err(e) = self.history.record(&prep.queue) {
            return self.deliver(client, bad(e.to_string()));
        }
        self.queues.insert(parent, prep.queue);
        self.send_history(client, Some(task));
    }

    pub(super) fn checkpoint(&mut self, parent: SessionId) {
        if let Some(q) = self.queues.get_mut(&parent)
            && self.history.record(q).is_err()
        {
            q.pause();
        }
    }
}
