//! Background index work and the `files-changed` notifications it produces.
//!
//! The frontend already reloads the active category silently on
//! `files-changed`, so showing the stored list first and reconciling
//! afterwards needs no frontend changes.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use tauri::{AppHandle, Emitter, Manager};

use super::{normalize_dir, Change, Index, Level, Root};
use crate::commands::AppState;

fn index(app: &AppHandle) -> Option<Arc<Index>> {
    app.state::<AppState>().index.clone()
}

/// Emits `files-changed` for every category whose data lives in `roots`.
fn notify(app: &AppHandle, index: &Index, roots: &HashSet<Root>) {
    if roots.is_empty() {
        return;
    }
    let categories = app
        .state::<AppState>()
        .config
        .lock()
        .unwrap()
        .categories
        .clone();
    for c in &categories {
        if index.roots_for(c).iter().any(|r| roots.contains(r)) {
            let _ = app.emit("files-changed", &c.id);
        }
    }
}

/// Emits `files-changed` for every category with a target that `changes`
/// touch (every category when `all`).
pub fn notify_changes(app: &AppHandle, changes: &HashSet<Change>, all: bool) {
    if changes.is_empty() && !all {
        return;
    }
    let categories = app
        .state::<AppState>()
        .config
        .lock()
        .unwrap()
        .categories
        .clone();
    for c in &categories {
        let hit = all
            || c.targets.iter().any(|t| {
                let dir = normalize_dir(&t.dir);
                changes.iter().any(|ch| ch.affects(&dir, t.recursive))
            });
        if hit {
            let _ = app.emit("files-changed", &c.id);
        }
    }
}

/// Reconciles `roots` and notifies the categories that changed. Blocking.
pub fn reconcile_and_notify(
    app: &AppHandle,
    index: &Index,
    roots: &[Root],
    level: Level,
    min_interval: Duration,
) {
    let mut changed = HashSet::new();
    for root in roots {
        match index.reconcile(root, level, min_interval) {
            Ok(true) => {
                changed.insert(root.clone());
            }
            Ok(false) => {}
            Err(e) => eprintln!("index: reconcile {} failed: {e}", root.path.display()),
        }
    }
    notify(app, index, &changed);
}

fn build_cold_and_notify(app: &AppHandle, index: &Index) {
    let cold = match index.cold_roots() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("index: {e}");
            return;
        }
    };
    let mut built = HashSet::new();
    // One at a time, so a category the user opens meanwhile waits for at
    // most one other root.
    for root in cold {
        #[cfg(all(target_os = "windows", feature = "experimental-usn"))]
        let checkpoint = match super::usn::Journal::checkpoint(&root) {
            Ok(checkpoint) => Some(checkpoint),
            Err(e) => {
                eprintln!(
                    "index: USN checkpoint {} unavailable: {e}",
                    root.path.display()
                );
                None
            }
        };
        match index.ensure_indexed(std::slice::from_ref(&root)) {
            Ok(b) => {
                #[cfg(all(target_os = "windows", feature = "experimental-usn"))]
                if b.contains(&root) {
                    if let Some(checkpoint) = checkpoint {
                        if let Err(e) =
                            super::usn::Journal::save_initial_checkpoint(index, &root, checkpoint)
                        {
                            eprintln!(
                                "index: saving USN checkpoint {} failed: {e}",
                                root.path.display()
                            );
                        }
                    }
                }
                built.extend(b);
            }
            Err(e) => eprintln!("index: building {} failed: {e}", root.path.display()),
        }
    }
    notify(app, index, &built);
}

/// After launch: drop data of removed rules, bring the stored roots up to
/// date (journal replay where available, else level 2), then index roots that
/// have none yet.
pub fn spawn_startup(app: AppHandle) {
    let Some(index) = index(&app) else { return };
    tauri::async_runtime::spawn_blocking(move || {
        if let Err(e) = index.collect_garbage() {
            eprintln!("index: garbage collection failed: {e}");
        }
        let cold: HashSet<Root> = match index.cold_roots() {
            Ok(roots) => roots.into_iter().collect(),
            Err(error) => {
                eprintln!("index: loading cold roots failed: {error}");
                return;
            }
        };
        let warm: Vec<Root> = index
            .roots()
            .0
            .into_iter()
            .filter(|r| !cold.contains(r))
            .collect();
        #[cfg(any(
            target_os = "macos",
            all(target_os = "windows", feature = "experimental-usn")
        ))]
        let mut warm = warm;
        // Level 1 where the change journal covers a root, level 2 otherwise.
        #[cfg(target_os = "macos")]
        match index.replay_journal(&warm) {
            Ok((changes, rest)) => {
                notify_changes(&app, &changes, false);
                warm = rest;
            }
            Err(e) => eprintln!("index: FSEvents replay failed: {e}"),
        }
        #[cfg(all(target_os = "windows", feature = "experimental-usn"))]
        {
            let mut rest = Vec::new();
            for root in warm {
                match super::usn::Journal::catch_up(&index, &root) {
                    Ok(changes) => notify_changes(&app, &changes, false),
                    Err(e) => {
                        eprintln!("index: USN catch-up {} failed: {e}", root.path.display());
                        rest.push(root);
                    }
                }
            }
            warm = rest;
        }
        reconcile_and_notify(&app, &index, &warm, Level::Dirs, Duration::ZERO);
        build_cold_and_notify(&app, &index);
        index.set_caught_up();
        #[cfg(all(target_os = "windows", feature = "experimental-usn"))]
        spawn_usn_refresh(app, index);
    });
}

#[cfg(all(target_os = "windows", feature = "experimental-usn"))]
fn spawn_usn_refresh(app: AppHandle, index: Arc<Index>) {
    tauri::async_runtime::spawn(async move {
        let mut pending = std::collections::HashMap::<Root, std::time::Instant>::new();
        loop {
            tokio::time::sleep(Duration::from_secs(300)).await;
            let app = app.clone();
            let index = index.clone();
            let result = tauri::async_runtime::spawn_blocking(move || {
                match refresh_usn_roots(&index, &mut pending) {
                    Ok(changes) => notify_changes(&app, &changes, false),
                    Err(error) => {
                        eprintln!("index: USN refresh failed: {error}");
                    }
                }
                pending
            })
            .await;
            pending = match result {
                Ok(pending) => pending,
                Err(error) => {
                    eprintln!("index: USN refresh task failed: {error}");
                    std::collections::HashMap::new()
                }
            };
        }
    });
}

#[cfg(all(target_os = "windows", feature = "experimental-usn"))]
pub(super) fn refresh_usn_roots(
    index: &Index,
    pending: &mut std::collections::HashMap<Root, std::time::Instant>,
) -> super::IResult<HashSet<Change>> {
    let roots = index.roots().0;
    pending.retain(|root, _| roots.contains(root));
    let saved = index.checkpoints()?;
    let cold: HashSet<_> = index.cold_roots()?.into_iter().collect();
    let mut changes = HashSet::new();
    for root in roots {
        if cold.contains(&root) {
            continue;
        }
        let has_checkpoint = saved
            .get(&root)
            .is_some_and(|(id, _)| super::usn::Journal::owns_checkpoint(id));
        if !has_checkpoint
            && pending
                .get(&root)
                .is_some_and(|last| last.elapsed() < Duration::from_secs(3600))
        {
            continue;
        }
        if !has_checkpoint {
            pending.insert(root.clone(), std::time::Instant::now());
        }
        match super::usn::Journal::catch_up(index, &root) {
            Ok(root_changes) => {
                pending.remove(&root);
                changes.extend(root_changes);
            }
            Err(error) => {
                eprintln!("index: USN refresh {} failed: {error}", root.path.display());
            }
        }
    }
    Ok(changes)
}

/// After categories were saved or deleted: watch the new roots, drop data
/// of removed ones and index new ones.
pub fn spawn_config_changed(app: AppHandle) {
    {
        let app = app.clone();
        tauri::async_runtime::spawn_blocking(move || crate::watch::sync_roots(&app));
    }
    let Some(index) = index(&app) else { return };
    #[cfg(not(all(target_os = "windows", feature = "experimental-usn")))]
    let categories = app
        .state::<AppState>()
        .config
        .lock()
        .unwrap()
        .categories
        .clone();
    #[cfg(not(all(target_os = "windows", feature = "experimental-usn")))]
    index.set_categories(&categories);
    tauri::async_runtime::spawn_blocking(move || {
        #[cfg(all(target_os = "windows", feature = "experimental-usn"))]
        {
            let _guard = super::lock(&index.usn_lock);
            let categories = app
                .state::<AppState>()
                .config
                .lock()
                .unwrap()
                .categories
                .clone();
            index.set_categories_locked(&categories);
        }
        if let Err(e) = index.collect_garbage() {
            eprintln!("index: garbage collection failed: {e}");
        }
        build_cold_and_notify(&app, &index);
    });
}
