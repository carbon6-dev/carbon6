//! Live state only; intentionally outside SQLite, replication and backups.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use c6_core::WorkerId;
use c6_proto::{SessionEvent, session_event::Kind};
use prost::Message;

use crate::HeadState;
use crate::store::{Ingested, SessionRow};

const HISTORY_EVENTS: usize = 512;
const HISTORY_BYTES: usize = 4 * 1024 * 1024;
const WORKER_GRACE_MS: i64 = 60_000;
pub(crate) const IDLE_ERASE_SETTING: &str = "incognito_idle_erase_minutes";
pub(crate) const DEFAULT_IDLE_ERASE_MINUTES: u32 = 120;

pub(crate) fn idle_minutes(raw: Option<String>) -> u32 {
    raw.and_then(|s| s.trim().parse::<u32>().ok()).filter(|n| *n > 0).unwrap_or(DEFAULT_IDLE_ERASE_MINUTES)
}

#[derive(Clone, Default)]
pub(crate) struct Live(Arc<Mutex<HashMap<String, Entry>>>);

struct Entry {
    starts: Vec<crate::tree_budget::Start>,
    trusted: bool,
    row: SessionRow,
    events: VecDeque<SessionEvent>,
    bytes: usize,
    missing_since: Option<i64>,
}

impl Entry {
    fn new(row: SessionRow) -> Self {
        Self { starts: Vec::new(), trusted: false, row, events: VecDeque::new(), bytes: 0, missing_since: None }
    }
}

impl Live {
    pub(crate) fn with_starts<T>(&self, id: &str, f: impl FnOnce(&mut Vec<crate::tree_budget::Start>) -> T) -> Option<T> {
        let mut entries = self.0.lock().unwrap();
        Some(f(&mut entries.get_mut(id)?.starts))
    }

    #[cfg(test)]
    pub(crate) fn insert(&self, row: SessionRow) {
        self.insert_with_trust(row, false);
    }

    pub(crate) fn insert_with_trust(&self, row: SessionRow, trusted: bool) {
        self.0.lock().unwrap().insert(row.id.clone(), Entry { trusted, ..Entry::new(row) });
    }

    pub(crate) fn trusted(&self, id: &str) -> Option<bool> {
        let rows = self.0.lock().unwrap();
        let row = &rows.get(id)?.row;
        let root = row.root_id.as_deref().unwrap_or(id);
        Some(rows.get(root).is_some_and(|e| e.row.realm == row.realm && e.row.parent_id.is_none() && e.trusted))
    }

    pub(crate) fn get(&self, id: &str) -> Option<SessionRow> {
        self.0.lock().unwrap().get(id).map(|entry| entry.row.clone())
    }

    pub(crate) fn contains(&self, id: &str) -> bool {
        self.0.lock().unwrap().contains_key(id)
    }

    pub(crate) fn rows(&self) -> Vec<SessionRow> {
        self.0.lock().unwrap().values().map(|entry| entry.row.clone()).collect()
    }

    pub(crate) fn visit(&self, id: &str, after: u64, through: u64, limit: usize, mut feed: impl FnMut(SessionEvent)) {
        if let Some(entry) = self.0.lock().unwrap().get(id) {
            for event in entry.events.iter().filter(|e| e.seq > after && e.seq <= through).take(limit) {
                feed(event.clone());
            }
        }
    }

    pub(crate) fn events(&self, id: &str, after: u64, limit: usize) -> Option<Vec<SessionEvent>> {
        let entries = self.0.lock().unwrap();
        Some(entries.get(id)?.events.iter().filter(|ev| ev.seq > after).take(limit).cloned().collect())
    }

    pub(crate) fn touch(&self, id: &str, now: i64) {
        if let Some(entry) = self.0.lock().unwrap().get_mut(id) {
            entry.row.updated_at = now;
        }
    }

    pub(crate) fn erase_tree(&self, id: &str) -> Vec<SessionRow> {
        let mut entries = self.0.lock().unwrap();
        let mut ids = vec![id.to_owned()];
        let mut removed = Vec::new();
        while let Some(id) = ids.pop() {
            if let Some(entry) = entries.remove(&id) {
                ids.extend(entries.values().filter(|e| e.row.parent_id.as_deref() == Some(id.as_str())).map(|e| e.row.id.clone()));
                removed.push(entry.row);
            }
        }
        removed
    }

    pub(crate) fn ingest(&self, worker: WorkerId, id: &str, epoch: u64, events: &[SessionEvent], now: i64) -> Option<Ingested> {
        let mut entries = self.0.lock().unwrap();
        if !entries.contains_key(id)
            && epoch == 0
            && let Some(Kind::Started(start)) = events.first().filter(|event| event.seq == 1).and_then(|event| event.kind.as_ref())
            && let Some(parent) = entries.get(&start.parent_session_id)
            && parent.row.worker_id == worker.to_string()
        {
            let mut row = parent.row.clone();
            row.root_id = Some(row.root_id.take().unwrap_or_else(|| row.id.clone()));
            row.id = id.to_owned();
            row.parent_id = Some(start.parent_session_id.clone());
            row.parent_call_id = Some(start.parent_call_id.clone());
            row.status = "starting".into();
            row.created_at = now;
            row.updated_at = now;
            row.last_seq = 0;
            row.awaiting = 0;
            row.error = None;
            row.remote_template.clear();
            row.agent = start.agent.clone();
            row.cwd = start.cwd.clone();
            entries.insert(id.to_owned(), Entry::new(row));
        }
        let entry = entries.get_mut(id)?;
        let row = &mut entry.row;
        if row.worker_id != worker.to_string() || row.ownership_epoch as u64 != epoch {
            return None;
        }
        let mut ing = Ingested {
            incognito: true,
            last_seq: row.last_seq as u64,
            events: Vec::new(),
            done_commands: Vec::new(),
            delivered_commands: Vec::new(),
            pending_notices_changed: false,
        };
        for ev in events {
            if ev.seq <= ing.last_seq {
                continue;
            }
            if ev.seq != ing.last_seq + 1 {
                break;
            }
            match &ev.kind {
                Some(Kind::Started(s)) => {
                    row.status = "idle".into();
                    row.repo.clone_from(&s.repo);
                    row.folder.clone_from(&s.cwd);
                    row.home.clone_from(&s.home);
                    if row.cwd.is_empty() {
                        row.cwd.clone_from(&s.cwd);
                    }
                    if let Some(model) = &s.model {
                        row.connection_id.clone_from(&model.connection_id);
                        row.model.clone_from(&model.model);
                        row.effort = Some(model.effort.clone()).filter(|s| !s.is_empty());
                    }
                }
                Some(Kind::TurnStarted(_)) => row.status = "running".into(),
                Some(Kind::TurnEnded(_)) => {
                    row.status = "idle".into();
                    row.awaiting = 0;
                }
                Some(Kind::Approval(a)) if a.state == "requested" => row.awaiting += 1,
                Some(Kind::Approval(_)) => row.awaiting = (row.awaiting - 1).max(0),
                Some(Kind::ModelSwitched(m)) if let Some(model) = &m.model => {
                    row.connection_id.clone_from(&model.connection_id);
                    row.model.clone_from(&model.model);
                    row.effort = Some(model.effort.clone()).filter(|s| !s.is_empty());
                }
                _ => {}
            }
            ing.last_seq = ev.seq;
            row.last_seq = ev.seq as i64;
            row.updated_at = now;
            ing.events.push(ev.clone());
            entry.bytes += ev.encoded_len();
            entry.events.push_back(ev.clone());
            while entry.bytes > HISTORY_BYTES || entry.events.len() > HISTORY_EVENTS {
                entry.bytes -= entry.events.pop_front().expect("history exceeded limit").encoded_len();
            }
        }
        Some(ing)
    }

    fn disconnected(&self, row: &SessionRow, connected: bool, now: i64) -> bool {
        let mut entries = self.0.lock().unwrap();
        let Some(entry) = entries.get_mut(&row.id) else { return false };
        if connected {
            entry.missing_since = None;
            return false;
        }
        now.saturating_sub(*entry.missing_since.get_or_insert(now)) >= WORKER_GRACE_MS
    }
}

fn idle(row: &SessionRow, minutes: i64, now: i64) -> bool {
    row.status != "running" && now.saturating_sub(row.updated_at) >= minutes.saturating_mul(60_000)
}

pub(crate) async fn sweep(st: &HeadState, now: i64) {
    for row in st.store.incognito.rows() {
        let connected = row.worker_id.parse().ok().is_some_and(|worker| st.registry.get(worker).is_some());
        if st.store.incognito.disconnected(&row, connected, now) {
            let _ = crate::sessions::erase_incognito(st, &row.id).await;
            continue;
        }
        let minutes = idle_minutes(st.store.setting_for(IDLE_ERASE_SETTING, &row.realm).await.ok().flatten());
        if st.store.incognito.get(&row.id).is_some_and(|current| idle(&current, i64::from(minutes), now)) {
            let _ = crate::sessions::erase_incognito(st, &row.id).await;
        }
    }
}

pub(crate) async fn run(st: Arc<HeadState>) -> anyhow::Result<()> {
    let mut tick = tokio::time::interval(Duration::from_secs(15));
    loop {
        tokio::select! {
            _ = st.shutdown.cancelled() => return Ok(()),
            _ = tick.tick() => sweep(&st, c6_core::now_ms()).await,
        }
    }
}

/// The new link carries only the private actors still in the worker process.
#[cfg(test)]
pub(crate) async fn reconcile_worker(st: &HeadState, worker: WorkerId, advertised: &[String]) {
    let known = st.store.incognito.rows();
    reconcile_worker_from(st, worker, advertised, known).await;
}

pub(crate) async fn reconcile_worker_from(st: &HeadState, worker: WorkerId, advertised: &[String], known: Vec<SessionRow>) {
    let mut lost_root = false;
    for row in known.into_iter().filter(|row| row.worker_id == worker.to_string()) {
        if !advertised.contains(&row.id) && crate::sessions::erase_incognito(st, &row.id).await.unwrap_or(false) && row.parent_id.is_none()
        {
            lost_root = true;
        }
    }
    if lost_root {
        st.notifier.send(crate::notify::Note {
            event: "failed",
            title: "Incognito session closed".into(),
            message: "The worker reconnected without the session. Incognito sessions cannot be resumed after a worker restart.".into(),
            priority: "normal",
            ..Default::default()
        });
    }
    for id in advertised {
        if !st.store.incognito.get(id).is_some_and(|row| row.worker_id == worker.to_string()) {
            crate::sessions::stop_incognito_worker(st, worker, id, 0);
        }
    }
}
