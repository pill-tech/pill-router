//! Renders the router knows of, in memory only: a restart forgets them.
//!
//! A task's id and its file's id are separate 192-bit random values. Each is
//! bound to the API key that asked; looked up with any other caller it reads
//! as unknown.

use chrono::{DateTime, Duration, Utc};
use parking_lot::Mutex;
use pill_router_core::config::SoundConfig;
use rand::RngCore;
use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::watch;
use tokio::time::Instant;

use super::ErrorCode;

/// Where a render stands. Holds upstream ids, so it has no `Debug`.
#[derive(Clone)]
pub(super) enum TaskState {
    /// The router's own background call is still at it.
    Running,
    /// The router stopped waiting; upstream may still finish it.
    Unresolved(UpstreamTask),
    Done {
        at: UpstreamTask,
        size: Option<u64>,
    },
    Failed(ErrorCode),
}

/// An upstream render and the account it is on, the only one that can read
/// it.
#[derive(Clone)]
pub(super) struct UpstreamTask {
    pub account: String,
    pub id: String,
}

pub(super) struct Task {
    pub id: String,
    pub file_id: String,
    owner: Option<String>,
    pub seconds: f64,
    pub created: DateTime<Utc>,
    state: watch::Sender<TaskState>,
}

impl Task {
    pub fn state(&self) -> TaskState {
        self.state.borrow().clone()
    }

    /// Move to `next` unless the task already ended. Returns whether it
    /// moved, so exactly one caller sees a render finish.
    pub fn settle(&self, next: TaskState) -> bool {
        self.state.send_if_modified(|s| {
            let open = matches!(s, TaskState::Running | TaskState::Unresolved(_));
            if open {
                *s = next;
            }
            open
        })
    }

    /// The state once the background call is over, or at `deadline`.
    pub async fn wait(&self, deadline: Instant) -> TaskState {
        let mut rx = self.state.subscribe();
        let over = rx.wait_for(|s| !matches!(s, TaskState::Running));
        let _ = tokio::time::timeout_at(deadline, over).await;
        self.state()
    }

    fn running(&self) -> bool {
        matches!(*self.state.borrow(), TaskState::Running)
    }
}

/// Ends a task whose background call went away (a panic) as unknown, so it
/// never reads `pending` forever.
pub(super) struct EndOnDrop(pub Arc<Task>);

impl Drop for EndOnDrop {
    fn drop(&mut self) {
        if self.0.running() {
            self.0.settle(TaskState::Failed(ErrorCode::UnknownOutcome));
        }
    }
}

#[derive(Default)]
struct Entries {
    by_id: HashMap<String, Arc<Task>>,
    /// File id to task id.
    files: HashMap<String, String>,
}

impl Entries {
    fn remove(&mut self, id: &str) {
        if let Some(t) = self.by_id.remove(id) {
            self.files.remove(&t.file_id);
        }
    }

    /// Drop finished tasks past their time.
    fn expire(&mut self, cfg: &SoundConfig, now: DateTime<Utc>) {
        let ttl = Duration::seconds(cfg.task_ttl_secs as i64);
        let old: Vec<String> = self
            .by_id
            .values()
            .filter(|t| now - t.created >= ttl && !t.running())
            .map(|t| t.id.clone())
            .collect();
        for id in old {
            self.remove(&id);
        }
    }

    /// Drop one task to make room for one of `owner`'s: the oldest failed
    /// one, which has no clip to lose, else the oldest one that has ended of
    /// the key that then holds the most. Returns whether there was one.
    fn make_room(&mut self, owner: Option<&str>) -> bool {
        let tasks = || self.by_id.values();
        let failed = tasks()
            .filter(|t| matches!(*t.state.borrow(), TaskState::Failed(_)))
            .min_by_key(|t| t.created);
        let victim = failed.or_else(|| {
            let mut held: HashMap<Option<&str>, usize> = HashMap::from([(owner, 1)]);
            for t in tasks() {
                *held.entry(t.owner.as_deref()).or_default() += 1;
            }
            tasks()
                .filter(|t| !t.running())
                .max_by_key(|t| (held[&t.owner.as_deref()], Reverse(t.created)))
        });
        let Some(id) = victim.map(|t| t.id.clone()) else {
            return false;
        };
        self.remove(&id);
        true
    }
}

#[derive(Default)]
pub(super) struct TaskStore {
    entries: Mutex<Entries>,
    renders: Arc<Mutex<usize>>,
}

/// One running render's place under the concurrency cap.
pub(super) struct Slot(Arc<Mutex<usize>>);

impl Drop for Slot {
    fn drop(&mut self) {
        *self.0.lock() -= 1;
    }
}

impl TaskStore {
    /// A place for one more render, while fewer than `max` run.
    pub fn slot(&self, max: usize) -> Option<Slot> {
        let mut running = self.renders.lock();
        if *running >= max {
            return None;
        }
        *running += 1;
        Some(Slot(self.renders.clone()))
    }

    /// Remember a new running task, making room if need be
    /// ([`Entries::make_room`]). `None` when every place is held by a running
    /// one.
    pub fn insert(
        &self,
        owner: Option<String>,
        seconds: f64,
        cfg: &SoundConfig,
        now: DateTime<Utc>,
    ) -> Option<Arc<Task>> {
        let mut g = self.entries.lock();
        g.expire(cfg, now);
        while g.by_id.len() >= cfg.max_tasks {
            if !g.make_room(owner.as_deref()) {
                return None;
            }
        }
        let task = Arc::new(Task {
            id: random_id("snd_"),
            file_id: random_id("sndf_"),
            owner,
            seconds,
            created: now,
            state: watch::Sender::new(TaskState::Running),
        });
        g.files.insert(task.file_id.clone(), task.id.clone());
        g.by_id.insert(task.id.clone(), task.clone());
        Some(task)
    }

    /// `owner`'s task `id`.
    pub fn get(
        &self,
        id: &str,
        owner: Option<&str>,
        cfg: &SoundConfig,
        now: DateTime<Utc>,
    ) -> Option<Arc<Task>> {
        let mut g = self.entries.lock();
        g.expire(cfg, now);
        g.by_id
            .get(id)
            .filter(|t| t.owner.as_deref() == owner)
            .cloned()
    }

    /// `owner`'s task whose file is `file_id`.
    pub fn by_file(
        &self,
        file_id: &str,
        owner: Option<&str>,
        cfg: &SoundConfig,
        now: DateTime<Utc>,
    ) -> Option<Arc<Task>> {
        let id = self.entries.lock().files.get(file_id).cloned()?;
        self.get(&id, owner, cfg, now)
    }
}

/// `prefix` and 192 bits from the OS random source, in hex.
fn random_id(prefix: &str) -> String {
    let mut b = [0u8; 24];
    rand::rngs::OsRng.fill_bytes(&mut b);
    format!("{prefix}{}", hex::encode(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(max_tasks: usize) -> SoundConfig {
        SoundConfig {
            max_tasks,
            task_ttl_secs: 60,
            ..Default::default()
        }
    }

    fn done() -> TaskState {
        TaskState::Failed(ErrorCode::Blocked)
    }

    #[test]
    fn ids_are_long_random_and_distinct() {
        let s = TaskStore::default();
        let c = cfg(10);
        let a = s.insert(None, 1.0, &c, Utc::now()).unwrap();
        let b = s.insert(None, 1.0, &c, Utc::now()).unwrap();
        for (id, prefix) in [(&a.id, "snd_"), (&a.file_id, "sndf_")] {
            let hex = id.strip_prefix(prefix).unwrap();
            assert_eq!(hex.len(), 48);
            assert!(hex.bytes().all(|b| b.is_ascii_hexdigit()));
        }
        assert_ne!(a.id, b.id);
        assert_ne!(a.id[4..], a.file_id[5..]);
    }

    #[test]
    fn a_task_is_only_its_owners() {
        let s = TaskStore::default();
        let (c, now) = (cfg(10), Utc::now());
        let t = s.insert(Some("k1".into()), 1.0, &c, now).unwrap();
        assert!(s.get(&t.id, Some("k1"), &c, now).is_some());
        assert!(s.by_file(&t.file_id, Some("k1"), &c, now).is_some());
        for other in [Some("k2"), None] {
            assert!(s.get(&t.id, other, &c, now).is_none());
            assert!(s.by_file(&t.file_id, other, &c, now).is_none());
        }
        // The two ids are not interchangeable.
        assert!(s.get(&t.file_id, Some("k1"), &c, now).is_none());
        assert!(s.by_file(&t.id, Some("k1"), &c, now).is_none());
    }

    #[test]
    fn the_store_is_bounded_and_never_drops_a_running_task() {
        let s = TaskStore::default();
        let (c, t0) = (cfg(2), Utc::now());
        let at = |n: i64| t0 + Duration::seconds(n);
        let running = s.insert(None, 1.0, &c, t0).unwrap();
        let ended = s.insert(None, 1.0, &c, at(1)).unwrap();
        assert!(s.insert(None, 1.0, &c, at(2)).is_none(), "all running");
        assert!(ended.settle(done()));
        let third = s.insert(None, 1.0, &c, at(3)).unwrap();
        assert!(s.get(&ended.id, None, &c, at(3)).is_none(), "made room");
        assert!(s.by_file(&ended.file_id, None, &c, at(3)).is_none());
        // Past the TTL a finished task goes; a running one stays.
        assert!(third.settle(done()));
        assert!(s.get(&third.id, None, &c, at(62)).is_some());
        assert!(s.get(&third.id, None, &c, at(63)).is_none());
        assert!(s.get(&running.id, None, &c, at(1000)).is_some());
        assert_eq!(s.entries.lock().files.len(), 1);
    }

    fn clip() -> TaskState {
        TaskState::Done {
            at: UpstreamTask {
                account: "a".into(),
                id: "audiogen_1".into(),
            },
            size: None,
        }
    }

    #[test]
    fn failed_tasks_make_room_before_any_clip() {
        let s = TaskStore::default();
        let (c, t0) = (cfg(3), Utc::now());
        let mut at = (0..).map(|n| t0 + Duration::milliseconds(n));
        let kept = s.insert(None, 1.0, &c, t0).unwrap();
        kept.settle(clip());
        for _ in 0..10 {
            let t = s.insert(None, 1.0, &c, at.next().unwrap()).unwrap();
            t.settle(done());
        }
        assert!(s.get(&kept.id, None, &c, t0).is_some());
    }

    #[test]
    fn a_busy_key_drops_its_own_clips() {
        let s = TaskStore::default();
        let (c, t0) = (cfg(3), Utc::now());
        let quiet = s.insert(Some("quiet".into()), 1.0, &c, t0).unwrap();
        quiet.settle(clip());
        let mut last = None;
        for n in 1..10 {
            let now = t0 + Duration::milliseconds(n);
            let t = s.insert(Some("busy".into()), 1.0, &c, now).unwrap();
            t.settle(clip());
            last = Some(t);
        }
        assert!(s.get(&quiet.id, Some("quiet"), &c, t0).is_some());
        assert!(s.get(&last.unwrap().id, Some("busy"), &c, t0).is_some());
        // Even two against one place: the newcomer's own clip goes.
        let c = cfg(2);
        let s = TaskStore::default();
        let quiet = s.insert(Some("quiet".into()), 1.0, &c, t0).unwrap();
        quiet.settle(clip());
        for n in 1..4 {
            let now = t0 + Duration::milliseconds(n);
            let t = s.insert(Some("busy".into()), 1.0, &c, now).unwrap();
            t.settle(clip());
        }
        assert!(s.get(&quiet.id, Some("quiet"), &c, t0).is_some());
    }

    #[test]
    fn a_task_ends_once() {
        let s = TaskStore::default();
        let t = s.insert(None, 1.0, &cfg(1), Utc::now()).unwrap();
        drop(EndOnDrop(t.clone()));
        assert!(matches!(
            t.state(),
            TaskState::Failed(ErrorCode::UnknownOutcome)
        ));
        assert!(!t.settle(done()));
    }

    #[test]
    fn slots_cap_and_free() {
        let s = TaskStore::default();
        let a = s.slot(1).unwrap();
        assert!(s.slot(1).is_none());
        drop(a);
        assert!(s.slot(1).is_some());
    }
}
