//! App-wide file watcher.
//!
//! Watches every covering root of every category for the whole life of the
//! app (hidden window included), writes each change into the index path by
//! path, and, when auto refresh is on, emits `files-changed` for the
//! categories whose files changed. If the platform drops events (buffer
//! overflow, FSEvents "must rescan"), the affected roots are reconciled at
//! level 2 instead.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tauri::{AppHandle, Manager};

use crate::commands::AppState;
use crate::index::{self, Change, Level, Root, Roots};

/// Under a continuous stream of events, apply them at most this long after
/// the quiet period would have ended.
const MAX_EXTRA_DELAY: Duration = Duration::from_secs(2);
/// How often roots that could not be watched (missing directory, no
/// permission) are tried again.
const RETRY_INTERVAL: Duration = Duration::from_secs(30);
const MAX_QUEUED_EVENTS: usize = 1024;
const MAX_PENDING_PATHS: usize = 4096;
/// How often the change journal position is saved (macOS).
#[cfg(target_os = "macos")]
const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(30);

pub struct FileWatch {
    watcher: RecommendedWatcher,
    /// Watched roots and since when.
    watched: HashMap<Root, Instant>,
}

enum Msg {
    Paths(Vec<PathBuf>),
    /// Events were lost below these paths (all roots when empty).
    Rescan(Vec<PathBuf>),
    Overflow,
}

fn enqueue(tx: &SyncSender<Msg>, overflow: &AtomicBool, msg: Msg) {
    let too_large = match &msg {
        Msg::Paths(paths) | Msg::Rescan(paths) => paths.len() > MAX_PENDING_PATHS,
        Msg::Overflow => false,
    };
    if too_large || matches!(tx.try_send(msg), Err(TrySendError::Full(_))) {
        if !overflow.swap(true, Ordering::SeqCst) {
            eprintln!("watch: event backlog exceeded limit; scheduling full reconciliation");
        }
        // Wake a receiver that drained the queue just before the flag was set.
        let _ = tx.try_send(Msg::Overflow);
    }
}

#[derive(Default)]
struct PendingEvents {
    paths: HashSet<PathBuf>,
    rescan: HashSet<PathBuf>,
    rescan_all: bool,
    full_scan: bool,
}

impl PendingEvents {
    fn add(&mut self, msg: Msg, overflowed: bool) {
        match msg {
            Msg::Paths(p) if !self.full_scan => self.paths.extend(p),
            Msg::Rescan(p) if p.is_empty() => self.rescan_all = true,
            Msg::Rescan(p) if !self.full_scan => self.rescan.extend(p),
            _ => {}
        }
        if overflowed || self.paths.len() + self.rescan.len() > MAX_PENDING_PATHS {
            if !self.full_scan {
                eprintln!("watch: reconciling all roots after event overflow");
            }
            self.paths.clear();
            self.rescan.clear();
            self.rescan_all = true;
            self.full_scan = true;
        }
    }
}

/// Paths of the index database itself. Writing the index changes them, so
/// reacting to them would loop whenever a root covers the config directory.
fn is_own_file(path: &Path, own_prefix: &str) -> bool {
    path.to_string_lossy().starts_with(own_prefix)
}

/// Starts the watcher and its worker thread. Called once at startup.
pub fn start(app: &AppHandle) {
    let (tx, rx) = sync_channel::<Msg>(MAX_QUEUED_EVENTS);
    let overflow = Arc::new(AtomicBool::new(false));
    let overflow_sender = Arc::clone(&overflow);
    let own_prefix = index::Index::default_path().to_string_lossy().into_owned();
    let watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        let msg = match res {
            Ok(ev) if ev.need_rescan() => Msg::Rescan(ev.paths),
            Ok(ev) if matches!(ev.kind, EventKind::Access(_)) => return,
            Ok(ev) => {
                let paths: Vec<PathBuf> = ev
                    .paths
                    .into_iter()
                    .filter(|p| !is_own_file(p, &own_prefix))
                    .collect();
                if paths.is_empty() {
                    return;
                }
                Msg::Paths(paths)
            }
            Err(e) => Msg::Rescan(e.paths),
        };
        enqueue(&tx, &overflow_sender, msg);
    });
    let watcher = match watcher {
        Ok(w) => w,
        Err(e) => {
            eprintln!("watch: cannot create watcher: {e}");
            return;
        }
    };
    *app.state::<AppState>().file_watch.lock().unwrap() = Some(FileWatch {
        watcher,
        watched: HashMap::new(),
    });
    sync_roots(app);

    let app = app.clone();
    std::thread::Builder::new()
        .name("file-watch".into())
        .spawn(move || run(app, rx, overflow))
        .expect("spawn file-watch thread");
}

/// Watches the roots of the current categories and stops watching the
/// others. Called after categories change and periodically, to pick up
/// directories that appeared.
pub fn sync_roots(app: &AppHandle) {
    let state = app.state::<AppState>();
    let wanted: HashSet<Root> = {
        let cfg = state.config.lock().unwrap();
        Roots::from_categories(&cfg.categories)
            .0
            .into_iter()
            .collect()
    };
    let mut guard = state.file_watch.lock().unwrap();
    let Some(fw) = guard.as_mut() else { return };
    let gone: Vec<Root> = fw
        .watched
        .keys()
        .filter(|r| !wanted.contains(*r))
        .cloned()
        .collect();
    for root in gone {
        let _ = fw.watcher.unwatch(&root.path);
        fw.watched.remove(&root);
    }
    for root in wanted {
        if fw.watched.contains_key(&root) || !root.path.is_dir() {
            continue;
        }
        let mode = if root.recursive {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        };
        if fw.watcher.watch(&root.path, mode).is_ok() {
            fw.watched.insert(root, Instant::now());
        }
    }
}

/// When a pending batch is due: after the quiet period, but no later than
/// `MAX_EXTRA_DELAY` past the quiet period of its first event.
fn due(first: Instant, last: Instant, debounce: Duration) -> Instant {
    (last + debounce).min(first + debounce + MAX_EXTRA_DELAY)
}

fn run(app: AppHandle, rx: Receiver<Msg>, overflow: Arc<AtomicBool>) {
    let mut events = PendingEvents::default();
    // First and latest event of the pending batch.
    let mut pending: Option<(Instant, Instant)> = None;
    let mut last_retry = Instant::now();
    #[cfg(target_os = "macos")]
    let mut checkpoint = Checkpoint::default();

    loop {
        let debounce = Duration::from_millis(
            app.state::<AppState>()
                .settings
                .lock()
                .unwrap()
                .watch_debounce_ms
                .max(100),
        );
        let timeout = match pending {
            Some((first, last)) => {
                due(first, last, debounce).saturating_duration_since(Instant::now())
            }
            None => RETRY_INTERVAL.saturating_sub(last_retry.elapsed()),
        };
        match rx.recv_timeout(timeout) {
            Ok(msg) => {
                events.add(msg, overflow.swap(false, Ordering::SeqCst));
                let now = Instant::now();
                pending = Some(pending.map_or((now, now), |(first, _)| (first, now)));
            }
            Err(RecvTimeoutError::Timeout) => {
                if overflow.swap(false, Ordering::SeqCst) {
                    events.add(Msg::Overflow, true);
                    let now = Instant::now();
                    pending = Some(pending.map_or((now, now), |(first, _)| (first, now)));
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }

        // Checked after every message too, so a steady stream of events
        // cannot postpone the batch forever.
        match pending {
            Some((first, last)) if Instant::now() >= due(first, last, debounce) => {
                flush(&app, std::mem::take(&mut events));
                pending = None;
            }
            Some(_) => {}
            None if last_retry.elapsed() >= RETRY_INTERVAL => {
                sync_roots(&app);
                last_retry = Instant::now();
            }
            None => {}
        }

        #[cfg(target_os = "macos")]
        checkpoint.tick(&app);
    }
}

/// Saves FSEvents positions for the next start's replay.
///
/// A position is saved one interval after it was read: by then every event
/// before it has been delivered and applied (batches wait at most the
/// debounce plus `MAX_EXTRA_DELAY`, far less than the interval). Only roots
/// watched since before the position was read get it. Replaying a little
/// too much is harmless, since applying a path is idempotent.
#[cfg(target_os = "macos")]
#[derive(Default)]
struct Checkpoint {
    /// When the pending position was read, and the position.
    pending: Option<(Instant, u64)>,
    last: Option<Instant>,
}

#[cfg(target_os = "macos")]
impl Checkpoint {
    fn tick(&mut self, app: &AppHandle) {
        if self.last.is_some_and(|t| t.elapsed() < CHECKPOINT_INTERVAL) {
            return;
        }
        self.last = Some(Instant::now());
        let state = app.state::<AppState>();
        let Some(index) = state.index.clone() else {
            return;
        };
        if !index.caught_up() {
            self.pending = None;
            return;
        }
        let read = (Instant::now(), index::fsevents::current_event_id());
        if let Some((read_at, id)) = self.pending.replace(read) {
            let roots: Vec<Root> = match state.file_watch.lock().unwrap().as_ref() {
                Some(fw) => fw
                    .watched
                    .iter()
                    .filter(|(_, since)| **since <= read_at)
                    .map(|(r, _)| r.clone())
                    .collect(),
                None => return,
            };
            for root in roots {
                let Some(journal) = index::fsevents::journal_id(&root.path) else {
                    continue;
                };
                if let Err(e) = index.set_checkpoint(&root, &journal, id) {
                    eprintln!("watch: saving checkpoint failed: {e}");
                }
            }
        }
    }
}

fn flush(app: &AppHandle, events: PendingEvents) {
    let PendingEvents {
        paths,
        rescan,
        rescan_all,
        full_scan,
    } = events;
    let state = app.state::<AppState>();
    let notify = state.settings.lock().unwrap().auto_refresh_enabled;
    let mut changes: HashSet<Change> = HashSet::new();

    let Some(index) = state.index.clone() else {
        // No index: tell the categories that may list these paths.
        if notify {
            for p in paths.iter().chain(&rescan) {
                changes.insert(Change::Tree(p.clone()));
                if let Some(parent) = p.parent() {
                    changes.insert(Change::Files(parent.to_path_buf()));
                }
            }
            index::tasks::notify_changes(app, &changes, rescan_all);
        }
        return;
    };

    let paths = index.to_root_paths(paths);
    let mut rescan = index.to_root_paths(rescan);
    match index.apply_paths(&paths) {
        Ok(c) => changes.extend(c),
        Err(e) => {
            eprintln!("watch: applying events failed, rescanning: {e}");
            rescan.extend(paths);
        }
    }
    let roots: Vec<Root> = index
        .roots()
        .0
        .into_iter()
        .filter(|r| {
            rescan_all
                || rescan
                    .iter()
                    .any(|p| p.starts_with(&r.path) || r.path.starts_with(p))
        })
        .collect();
    for root in roots {
        let level = if full_scan { Level::Full } else { Level::Dirs };
        match index.reconcile(&root, level, Duration::ZERO) {
            Ok(true) => {
                changes.insert(Change::Tree(root.path.clone()));
            }
            Ok(false) => {}
            Err(e) => eprintln!("watch: reconcile {} failed: {e}", root.path.display()),
        }
    }
    if notify {
        index::tasks::notify_changes(app, &changes, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_queue_marks_overflow_without_blocking() {
        let (tx, rx) = sync_channel(1);
        let overflow = AtomicBool::new(false);
        enqueue(&tx, &overflow, Msg::Paths(vec![PathBuf::from("first")]));
        enqueue(&tx, &overflow, Msg::Paths(vec![PathBuf::from("second")]));

        assert!(overflow.load(Ordering::SeqCst));
        assert!(
            matches!(rx.try_recv(), Ok(Msg::Paths(paths)) if paths == [PathBuf::from("first")])
        );
    }

    #[test]
    fn oversized_event_wakes_worker_and_requires_full_scan() {
        let (tx, rx) = sync_channel(1);
        let overflow = AtomicBool::new(false);
        enqueue(
            &tx,
            &overflow,
            Msg::Paths(vec![PathBuf::from("file"); MAX_PENDING_PATHS + 1]),
        );

        let mut pending = PendingEvents::default();
        pending.add(
            rx.try_recv().unwrap(),
            overflow.swap(false, Ordering::SeqCst),
        );
        assert!(pending.full_scan && pending.rescan_all);
        assert!(pending.paths.is_empty() && pending.rescan.is_empty());
    }

    #[test]
    fn pending_paths_are_bounded_and_collapsed_to_full_scan() {
        let mut pending = PendingEvents::default();
        pending.add(
            Msg::Paths(
                (0..MAX_PENDING_PATHS)
                    .map(|i| PathBuf::from(i.to_string()))
                    .collect(),
            ),
            false,
        );
        assert!(!pending.full_scan);
        pending.add(Msg::Rescan(vec![PathBuf::from("extra")]), false);
        pending.add(Msg::Paths(vec![PathBuf::from("later")]), false);

        assert!(pending.full_scan && pending.rescan_all);
        assert!(pending.paths.is_empty() && pending.rescan.is_empty());
    }
}
