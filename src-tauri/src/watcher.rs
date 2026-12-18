use crate::config;
use crate::error::{DanbiError, DanbiResult};
use notify::RecursiveMode;
use notify_debouncer_full::{new_debouncer, DebounceEventResult, Debouncer, RecommendedCache};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};

pub const VAULT_CHANGED_EVENT: &str = "vault:changed";

/// True for paths we want to show up in the tray badge counter. We only
/// care about user-facing `.md` files inside the vault — not git
/// internals, not `.danbi/` metadata, not `_assets/` binary churn.
fn is_tracked_markdown(vault: &Path, path: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(vault) else {
        return false;
    };
    if rel.as_os_str().is_empty() {
        return false;
    }
    for seg in rel.iter() {
        let Some(s) = seg.to_str() else {
            return false;
        };
        // Hidden folders (.git / .danbi) and the asset sideload directory
        // should not bump the badge.
        if s.starts_with('.') || s == "_assets" {
            return false;
        }
    }
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some(ext) if ext.eq_ignore_ascii_case("md")
    )
}

/// Should this filesystem change cause the frontend to refresh its tree
/// + link index? We answer "no" for noisy paths the user never sees:
///  - `.git/`, `.danbi/` internals
///  - `_assets/` (binary churn)
///  - `config.json` / `history.jsonl` / `log.md` at the vault root —
///    these mutate on every click (project_mark_seen, etc.) and cause a
///    cascade of refreshes that visibly stalls the sidebar.
///
/// Tree-relevant changes are: new/renamed/deleted folders, new/renamed/
/// deleted/edited `.md` files, and the rare `.gitkeep` placeholder.
fn is_tree_relevant(vault: &Path, path: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(vault) else {
        return false;
    };
    if rel.as_os_str().is_empty() {
        return false;
    }
    for seg in rel.iter() {
        let Some(s) = seg.to_str() else {
            return false;
        };
        if s.starts_with('.') || s == "_assets" {
            return false;
        }
    }
    // Vault root metadata files — config saves itself on every click.
    if let Some(top) = rel.iter().next().and_then(|s| s.to_str()) {
        if rel.iter().count() == 1
            && (top == "config.json" || top == "history.jsonl" || top == "log.md")
        {
            return false;
        }
    }
    // Either a directory event (rename/create/delete shows up as a path
    // with no extension) or a markdown file edit. Anything else (binary
    // attachments, lockfiles) we ignore.
    let is_md = matches!(
        path.extension().and_then(|e| e.to_str()),
        Some(ext) if ext.eq_ignore_ascii_case("md")
    );
    is_md || path.extension().is_none()
}

/// Should this change push the backup deadline forward?
///
/// 백업 워커는 한 바퀴 돌 때마다 결과(`last_run_at`)를 루트 `config.json`
/// 에 저장한다. 그 저장이 다시 백업을 예약하면 5초마다 vault 전체 + 백업
/// 폴더(Dropbox 등)를 끝없이 훑는 루프가 된다. 그래서 루트 `config.json`
/// (과 `write_atomic` 의 임시 파일), 백업이 어차피 건너뛰는 폴더(`exclude`
/// — `.git`, `.danbi` 등), 백업 자신의 `.danbi-tmp` 는 예약하지 않는다.
/// `config.json` 은 다른 파일이 바뀔 때 함께 복사된다.
fn is_backup_relevant(vault: &Path, path: &Path, exclude: &[String]) -> bool {
    let Ok(rel) = path.strip_prefix(vault) else {
        return false;
    };
    if rel.as_os_str().is_empty() {
        return false;
    }
    let segs: Vec<&str> = match rel.iter().map(|s| s.to_str()).collect() {
        Some(v) => v,
        None => return false,
    };
    if segs.iter().any(|s| exclude.iter().any(|e| e == s)) {
        return false;
    }
    let name = segs.last().copied().unwrap_or("");
    if name.ends_with(".danbi-tmp") {
        return false;
    }
    if segs.len() == 1 && (name == "config.json" || name.starts_with(".config.json.tmp-")) {
        return false;
    }
    true
}

/// Upper bound on the paths carried in one `vault:changed` payload. A
/// bulk operation (git checkout, template apply) can touch thousands of
/// files; past this the frontend should just refresh everything, so we
/// flag `truncated` instead of shipping the whole list over IPC.
const MAX_CHANGED_PATHS: usize = 200;

/// Build the `vault:changed` payload for one debounce batch, or `None`
/// when nothing tree-relevant changed. `paths` are vault-relative with
/// `/` separators; `projects` are the project folders those paths live in
/// (empty for a path outside `Projects/`, e.g. a new top-level folder).
/// The frontend refreshes only those projects when `truncated` is false
/// and every path mapped to a project.
fn changed_payload<'a>(
    vault: &Path,
    paths: impl Iterator<Item = &'a Path>,
) -> Option<serde_json::Value> {
    let mut rel_paths: std::collections::BTreeSet<String> = Default::default();
    let mut projects: std::collections::BTreeSet<String> = Default::default();
    // Paths that are tree-relevant but not under Projects/<name>/ —
    // the sidebar can't scope those, so the whole tree is refreshed.
    let mut unscoped = false;
    let mut total = 0usize;
    for p in paths {
        if !is_tree_relevant(vault, p) {
            continue;
        }
        let Ok(rel) = p.strip_prefix(vault) else {
            continue;
        };
        total += 1;
        let segs: Vec<&str> = rel.iter().filter_map(|s| s.to_str()).collect();
        match segs.as_slice() {
            [root, project, _rest @ ..]
                if *root == crate::vault::PROJECTS_DIRNAME && !_rest.is_empty() =>
            {
                projects.insert((*project).to_string());
            }
            _ => unscoped = true,
        }
        if rel_paths.len() < MAX_CHANGED_PATHS {
            rel_paths.insert(segs.join("/"));
        }
    }
    if total == 0 {
        return None;
    }
    let truncated = total > MAX_CHANGED_PATHS || unscoped;
    Some(serde_json::json!({
        "vault": vault.to_string_lossy().to_string(),
        "count": total,
        "paths": rel_paths.into_iter().collect::<Vec<_>>(),
        "projects": projects.into_iter().collect::<Vec<_>>(),
        "truncated": truncated,
    }))
}

/// Shared "next scheduled backup" timestamp. Every vault-change event
/// pushes this forward by `debounce_ms`; a tiny worker thread polls it
/// and runs the backup when the deadline has passed with no further
/// movement. This gives us rsync-style collapse of bursty edits.
#[derive(Clone)]
struct BackupScheduler {
    inner: Arc<Mutex<Option<Instant>>>,
}

impl BackupScheduler {
    fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(None)),
        }
    }
    fn schedule(&self, debounce: Duration) {
        if let Ok(mut slot) = self.inner.lock() {
            *slot = Some(Instant::now() + debounce);
        }
    }
    /// Returns `Some` only when the deadline has arrived and we should
    /// actually fire. Consumes the slot so overlapping wakeups don't
    /// trigger duplicate runs.
    fn take_due(&self) -> bool {
        if let Ok(mut slot) = self.inner.lock() {
            if let Some(deadline) = *slot {
                if Instant::now() >= deadline {
                    *slot = None;
                    return true;
                }
            }
        }
        false
    }
}

pub struct WatcherState {
    inner: Mutex<Option<WatcherHandle>>,
}

impl WatcherState {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(None),
        }
    }
}

struct WatcherHandle {
    path: PathBuf,
    _debouncer: Debouncer<notify::RecommendedWatcher, RecommendedCache>,
    /// Shutdown flag for the backup worker thread. Set on drop so a
    /// stop/restart doesn't orphan the previous worker.
    stop: Arc<AtomicBool>,
}

impl Drop for WatcherHandle {
    fn drop(&mut self) {
        // Signal the backup worker to exit its loop. It polls this once
        // per second, so it winds down within ~1s of the watcher stopping.
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn build_debouncer(
    path: &Path,
    app: AppHandle,
    scheduler: BackupScheduler,
    dream_scheduler: BackupScheduler,
) -> DanbiResult<Debouncer<notify::RecommendedWatcher, RecommendedCache>> {
    let watch_path = path.to_path_buf();
    let sched_for_events = scheduler.clone();
    let mut debouncer = new_debouncer(
        Duration::from_millis(250),
        None,
        move |res: DebounceEventResult| {
            if let Ok(events) = res {
                // Collapse events to a single signal with the vault path.
                // Front-end responds by re-fetching list_tree and the open doc.
                if !events.is_empty() {
                    // Only emit when at least one path is *tree-relevant*.
                    // This prevents the sidebar from re-rendering on every
                    // click (project_mark_seen rewrites config.json, which
                    // would otherwise fire vault:changed and trigger a full
                    // tree+linkIndex+groups refresh — the source of the
                    // perceived "lag" when expanding folders or selecting
                    // files in big vaults). The payload names the changed
                    // paths/projects so the frontend can refresh only those.
                    let payload = changed_payload(
                        &watch_path,
                        events.iter().flat_map(|ev| ev.event.paths.iter().map(|p| p.as_path())),
                    );
                    if let Some(payload) = payload {
                        let _ = app.emit(VAULT_CHANGED_EVENT, payload);
                    }

                    // Count *distinct markdown paths* that showed up in
                    // this debounce batch. Each path counts once even if
                    // it fired multiple notify events. Paths inside
                    // `.git`, `.danbi`, or `_assets` are ignored — those
                    // are internal churn the user doesn't care about.
                    let mut md_paths: std::collections::HashSet<PathBuf> =
                        std::collections::HashSet::new();
                    for ev in &events {
                        for p in &ev.event.paths {
                            if is_tracked_markdown(&watch_path, p) {
                                md_paths.insert(p.clone());
                            }
                        }
                    }
                    if !md_paths.is_empty() {
                        // Skip bumps while the main window is focused —
                        // the user is clearly active, the badge would
                        // just be noise.
                        let main_focused = app
                            .get_webview_window("main")
                            .and_then(|w| w.is_focused().ok())
                            .unwrap_or(false);
                        if !main_focused {
                            let state =
                                app.state::<crate::tray_badge::TrayBadgeState>();
                            state.bump(md_paths.len());
                            crate::tray_badge::sync_tray_title(&app);
                        }
                    }

                    // Also push the backup deadline forward so the mirror
                    // stays eventually consistent with the vault. The
                    // worker thread (spawned in `start`) reads this.
                    if let Ok(Some(cfg)) = config::load_config(&watch_path) {
                        let backup_relevant = events.iter().any(|ev| {
                            ev.event.paths.iter().any(|p| {
                                is_backup_relevant(&watch_path, p, &cfg.backup.exclude)
                            })
                        });
                        if cfg.backup.enabled && cfg.backup.path.is_some() && backup_relevant {
                            sched_for_events
                                .schedule(Duration::from_millis(cfg.backup.debounce_ms));
                        }
                        // 쉬는 시간 정리: 마크다운이 바뀔 때마다 "조용해진
                        // 뒤 N분" 마감을 뒤로 민다. 워커가 마감이 지나면
                        // 한 바퀴 돈다 (spawn_backup_worker).
                        if cfg.dreaming.enabled && !md_paths.is_empty() {
                            dream_scheduler.schedule(Duration::from_secs(
                                cfg.dreaming.idle_minutes.max(1) * 60,
                            ));
                        }
                    }
                }
            }
        },
    )
    .map_err(|e| DanbiError::Other(format!("watcher: {e}")))?;

    debouncer
        .watch(path, RecursiveMode::Recursive)
        .map_err(|e| DanbiError::Other(format!("watch: {e}")))?;
    Ok(debouncer)
}

/// Runs forever in a dedicated thread. Polls the scheduler every second
/// and, when due, re-loads config and fires a backup pass. We re-load
/// config on every run so toggling the enabled flag in Settings takes
/// effect on the very next tick without restarting the watcher.
fn spawn_backup_worker(
    vault_path: PathBuf,
    scheduler: BackupScheduler,
    dream_scheduler: BackupScheduler,
    app: AppHandle,
    stop: Arc<AtomicBool>,
) {
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(Duration::from_secs(1));
            // Exit cleanly once the owning WatcherHandle is dropped —
            // prevents thread accumulation across stop/restart cycles.
            if stop.load(Ordering::Relaxed) {
                return;
            }
            if dream_scheduler.take_due() {
                run_dreaming_pass(&vault_path, &app);
            }
            if !scheduler.take_due() {
                continue;
            }
            let Ok(Some(mut cfg)) = config::load_config(&vault_path) else {
                continue;
            };
            if !cfg.backup.enabled {
                continue;
            }
            let Some(dest) = cfg.backup.path.clone() else {
                continue;
            };
            match crate::backup::run(
                &vault_path,
                &PathBuf::from(&dest),
                &cfg.backup.exclude,
            ) {
                Ok(report) => {
                    cfg.backup.last_run_at = Some(chrono::Local::now().timestamp());
                    cfg.backup.last_message = Some(format!(
                        "{} copied · {} skipped · {} removed",
                        report.copied, report.skipped, report.removed
                    ));
                }
                Err(e) => {
                    cfg.backup.last_run_at = Some(chrono::Local::now().timestamp());
                    cfg.backup.last_message = Some(format!("실패: {e}"));
                }
            }
            let _ = config::save_config(&vault_path, &cfg);
        }
    });
}

/// 유휴 정리 한 바퀴 — 이 워커 스레드에서 돈다 (메인 스레드 아님). 설정을
/// 매번 다시 읽어 Settings 에서 끈 게 바로 반영된다. 올라간 게 있으면
/// 검토함 배지가 듣는 이벤트를 쏜다.
fn run_dreaming_pass(vault_path: &Path, app: &AppHandle) {
    let Ok(Some(cfg)) = config::load_config(vault_path) else {
        return;
    };
    if !cfg.dreaming.enabled {
        return;
    }
    match crate::commands::run_dreaming(vault_path, &cfg, false) {
        Ok(report) => {
            if report.enqueued > 0 {
                let _ = app.emit(crate::reviews::REVIEWS_CHANGED_EVENT, ());
            }
        }
        Err(e) => eprintln!("[dreaming] pass failed: {e}"),
    }
}

/// 앱 시작 뒤 첫 정리까지 기다리는 시간. 바로 돌면 시작 직후의 색인·
/// 워밍업과 겹친다.
const DREAM_INITIAL_DELAY_SECS: u64 = 180;

/// Start (or restart) watching the given vault directory. Only one watcher runs at a time.
pub fn start(app: &AppHandle, path: &Path) -> DanbiResult<()> {
    let state = app.state::<WatcherState>();
    let mut slot = state.inner.lock().map_err(|_| DanbiError::Other("watcher lock".into()))?;

    if let Some(existing) = slot.as_ref() {
        if existing.path == path {
            return Ok(());
        }
    }
    // drop old watcher before starting a new one
    slot.take();

    let scheduler = BackupScheduler::new();
    let dream_scheduler = BackupScheduler::new();
    let debouncer = build_debouncer(path, app.clone(), scheduler.clone(), dream_scheduler.clone())?;
    let stop = Arc::new(AtomicBool::new(false));
    // 시작 뒤 한 번 — 지난 세션에서 바뀐 채 정리되지 않은 프로젝트를 본다.
    // 바뀐 게 없으면 지문만 비교하고 끝나 가볍다.
    if let Ok(Some(cfg)) = config::load_config(path) {
        if cfg.dreaming.enabled {
            dream_scheduler.schedule(Duration::from_secs(DREAM_INITIAL_DELAY_SECS));
        }
    }
    spawn_backup_worker(path.to_path_buf(), scheduler, dream_scheduler, app.clone(), stop.clone());
    *slot = Some(WatcherHandle {
        path: path.to_path_buf(),
        _debouncer: debouncer,
        stop,
    });
    Ok(())
}

pub fn stop(app: &AppHandle) -> DanbiResult<()> {
    let state = app.state::<WatcherState>();
    let mut slot = state.inner.lock().map_err(|_| DanbiError::Other("watcher lock".into()))?;
    slot.take();
    Ok(())
}

#[cfg(test)]
mod payload_tests {
    use super::{changed_payload, MAX_CHANGED_PATHS};
    use std::path::{Path, PathBuf};

    fn vault() -> PathBuf {
        PathBuf::from("/tmp/danbi-vault")
    }

    fn strs(v: &serde_json::Value, key: &str) -> Vec<String> {
        v[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn ignores_noise_and_returns_none() {
        let v = vault();
        let paths = [
            v.join(".git/index"),
            v.join(".danbi/vectors.json"),
            v.join("config.json"),
            v.join("Projects/A/_assets/x.png"),
        ];
        assert!(changed_payload(&v, paths.iter().map(|p| p.as_path())).is_none());
    }

    #[test]
    fn scopes_to_projects_and_dedups() {
        let v = vault();
        let paths = [
            v.join("Projects/보니/ui.md"),
            v.join("Projects/보니/ui.md"),
            v.join("Projects/단비/daily/2026-10-15.md"),
            v.join(".git/HEAD"),
        ];
        let p = changed_payload(&v, paths.iter().map(|p| p.as_path())).unwrap();
        assert_eq!(p["count"], 3);
        assert_eq!(
            strs(&p, "paths"),
            vec!["Projects/단비/daily/2026-10-15.md", "Projects/보니/ui.md"]
        );
        assert_eq!(strs(&p, "projects"), vec!["단비", "보니"]);
        assert_eq!(p["truncated"], false);
        assert_eq!(p["vault"], v.to_string_lossy().to_string());
    }

    #[test]
    fn project_folder_itself_is_unscoped() {
        // A new/renamed/deleted project folder shows up as `Projects/<name>`
        // with no further segment — the sidebar must rescan everything.
        let v = vault();
        let paths = [v.join("Projects/새프로젝트")];
        let p = changed_payload(&v, paths.iter().map(|p| p.as_path())).unwrap();
        assert!(strs(&p, "projects").is_empty());
        assert_eq!(p["truncated"], true);
    }

    #[test]
    fn caps_path_list_and_flags_truncation() {
        let v = vault();
        let paths: Vec<PathBuf> = (0..(MAX_CHANGED_PATHS + 5))
            .map(|i| v.join(format!("Projects/A/n{i}.md")))
            .collect();
        let p = changed_payload(&v, paths.iter().map(|p| p.as_path())).unwrap();
        assert_eq!(p["count"], MAX_CHANGED_PATHS + 5);
        assert_eq!(strs(&p, "paths").len(), MAX_CHANGED_PATHS);
        assert_eq!(strs(&p, "projects"), vec!["A"]);
        assert_eq!(p["truncated"], true);
    }

    /// 백업이 끝나며 config.json 에 결과를 저장하는 것이 다시 백업을
    /// 예약하면 무한 루프 — 그 경로들은 백업을 예약하지 않아야 한다.
    #[test]
    fn backup_ignores_its_own_config_save_and_excluded_dirs() {
        use super::is_backup_relevant;
        let v = vault();
        let ex: Vec<String> = [".git", ".danbi", ".DS_Store"].iter().map(|s| s.to_string()).collect();
        for noise in [
            v.join("config.json"),
            v.join(".config.json.tmp-123-4"),
            v.join(".git/index"),
            v.join(".git/objects/ab/cdef"),
            v.join(".danbi/reviews.json"),
            v.join("Projects/A/.DS_Store"),
            v.join("Projects/A/x.md.danbi-tmp"),
            PathBuf::from("/tmp/elsewhere/x.md"),
        ] {
            assert!(!is_backup_relevant(&v, &noise, &ex), "{}", noise.display());
        }
        for real in [
            v.join("Projects/A/x.md"),
            v.join("Projects/A/config.json"),
            v.join("Projects/A/_assets/a.png"),
            v.join("history.jsonl"),
            v.join("log.md"),
        ] {
            assert!(is_backup_relevant(&v, &real, &ex), "{}", real.display());
        }
    }

    #[test]
    fn path_outside_vault_is_skipped() {
        let v = vault();
        let other = Path::new("/tmp/elsewhere/Projects/A/x.md");
        assert!(changed_payload(&v, std::iter::once(other)).is_none());
    }
}
