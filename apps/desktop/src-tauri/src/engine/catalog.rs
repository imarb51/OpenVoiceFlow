//! Cached installed-application catalog.
//!
//! Discovering applications runs a PowerShell inventory that takes seconds
//! and can fail on locked-down machines. Previously it ran at the start of
//! every engine task. Now it runs once at startup in the background, the
//! result is kept in memory and on disk (`app-catalog.json`), and it is
//! refreshed in the background when it gets old. A task only waits for a
//! scan when there is no catalog at all yet (first launch, still scanning).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

use serde::Serialize;

use super::types::Application;

/// Refresh in the background when the catalog is older than this.
const STALE_AFTER: Duration = Duration::from_secs(10 * 60);
/// How long a task waits for a first scan that is already running.
const FIRST_SCAN_WAIT: Duration = Duration::from_secs(45);

#[derive(Default)]
struct State {
    installed: Option<Vec<Application>>,
    refreshed_at: Option<Instant>,
    last_error: Option<String>,
    last_scan: Option<SystemTime>,
}

/// Summary for health checks and diagnostics.
#[derive(Serialize, Clone, Debug)]
pub struct CatalogStatus {
    /// `None` while no scan has finished and nothing was cached.
    pub installed_count: Option<usize>,
    pub scanning: bool,
    pub last_error: Option<String>,
}

pub struct AppCatalog {
    state: Mutex<State>,
    scanned: Condvar,
    scanning: AtomicBool,
    cache_path: PathBuf,
    scan: Box<dyn Fn() -> Result<Vec<Application>, String> + Send + Sync>,
}

pub type AppCatalogHandle = Arc<AppCatalog>;

impl AppCatalog {
    /// Loads the on-disk cache (if any). Call `refresh_in_background` to scan.
    pub fn new(cache_path: PathBuf) -> AppCatalogHandle {
        Self::with_scanner(cache_path, Box::new(super::desktop::discover_installed))
    }

    fn with_scanner(
        cache_path: PathBuf,
        scan: Box<dyn Fn() -> Result<Vec<Application>, String> + Send + Sync>,
    ) -> AppCatalogHandle {
        let cached = std::fs::read(&cache_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Vec<Application>>(&bytes).ok())
            .filter(|apps| !apps.is_empty());
        if let Some(apps) = &cached {
            log::info!("loaded {} cached applications", apps.len());
        }
        Arc::new(Self {
            state: Mutex::new(State {
                installed: cached,
                ..State::default()
            }),
            scanned: Condvar::new(),
            scanning: AtomicBool::new(false),
            cache_path,
            scan,
        })
    }

    /// Starts a scan on a background thread unless one is already running.
    pub fn refresh_in_background(self: &Arc<Self>) {
        if self.scanning.swap(true, Ordering::SeqCst) {
            return;
        }
        let catalog = Arc::clone(self);
        std::thread::spawn(move || catalog.run_scan());
    }

    /// Runs a scan on this thread. `scanning` must already be set.
    fn run_scan(&self) {
        let started = Instant::now();
        let result = (self.scan)();
        let mut state = self.state.lock().unwrap();
        state.last_scan = Some(SystemTime::now());
        match result {
            Ok(apps) if !apps.is_empty() => {
                log::info!(
                    "application scan found {} apps in {} ms",
                    apps.len(),
                    started.elapsed().as_millis()
                );
                if let Ok(json) = serde_json::to_vec(&apps) {
                    if let Err(e) = std::fs::write(&self.cache_path, json) {
                        log::warn!("could not save application cache: {e}");
                    }
                }
                state.installed = Some(apps);
                state.refreshed_at = Some(Instant::now());
                state.last_error = None;
            }
            Ok(_) => {
                log::warn!("application scan returned no applications");
                state.last_error = Some("The application scan found no applications".into());
            }
            Err(e) => {
                log::error!("application scan failed: {e}");
                state.last_error = Some(e);
            }
        }
        self.scanning.store(false, Ordering::SeqCst);
        self.scanned.notify_all();
    }

    /// The installed applications plus `custom` registrations. Uses the cache
    /// when present (refreshing it in the background when stale); otherwise
    /// waits for, or runs, a first scan.
    pub fn apps(self: &Arc<Self>, custom: &[Application]) -> Vec<Application> {
        let mut state = self.state.lock().unwrap();
        if state.installed.is_none() {
            if self.scanning.swap(true, Ordering::SeqCst) {
                // A scan is running (normally the startup scan): wait for it.
                let deadline = Instant::now() + FIRST_SCAN_WAIT;
                while self.scanning.load(Ordering::SeqCst) {
                    let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                        break;
                    };
                    state = self.scanned.wait_timeout(state, left).unwrap().0;
                }
            } else {
                drop(state);
                self.run_scan();
                state = self.state.lock().unwrap();
            }
        } else if state
            .refreshed_at
            .is_none_or(|at| at.elapsed() >= STALE_AFTER)
        {
            drop(state);
            self.refresh_in_background();
            state = self.state.lock().unwrap();
        }
        let installed = state.installed.clone().unwrap_or_default();
        drop(state);
        super::desktop::merge_custom(installed, custom)
    }

    pub fn status(&self) -> CatalogStatus {
        let state = self.state.lock().unwrap();
        CatalogStatus {
            installed_count: state.installed.as_ref().map(Vec::len),
            scanning: self.scanning.load(Ordering::SeqCst),
            last_error: state.last_error.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn app(name: &str) -> Application {
        Application {
            id: format!("installed-{name}"),
            name: name.into(),
            executable: format!(r"C:\{name}.exe"),
            arguments: vec![],
        }
    }

    fn temp_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("ovf-catalog-{tag}-{}.json", std::process::id()))
    }

    #[test]
    fn first_use_scans_once_and_caches_to_disk() {
        let path = temp_path("first");
        let _ = std::fs::remove_file(&path);
        let scans = Arc::new(AtomicUsize::new(0));
        let counter = scans.clone();
        let catalog = AppCatalog::with_scanner(
            path.clone(),
            Box::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(vec![app("Notepad")])
            }),
        );
        assert_eq!(catalog.apps(&[]).len(), 1);
        assert_eq!(catalog.apps(&[app("Custom")]).len(), 2);
        assert_eq!(scans.load(Ordering::SeqCst), 1);

        // A new instance starts from the disk cache without scanning.
        let reloaded = AppCatalog::with_scanner(path.clone(), Box::new(|| Err("offline".into())));
        assert_eq!(reloaded.status().installed_count, Some(1));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn failed_scan_is_reported_not_hidden() {
        let path = temp_path("failed");
        let _ = std::fs::remove_file(&path);
        let catalog =
            AppCatalog::with_scanner(path, Box::new(|| Err("PowerShell is blocked".into())));
        assert!(catalog.apps(&[]).is_empty());
        let status = catalog.status();
        assert_eq!(status.installed_count, None);
        assert_eq!(status.last_error.as_deref(), Some("PowerShell is blocked"));
    }
}
