//! Desktop access. The Windows implementation (UI Automation, SendInput,
//! window enumeration) lives in `win.rs`; other platforms get a stub so the
//! engine, its tests and the speed benchmark build and run anywhere.
use super::types::*;

#[cfg(windows)]
mod win;
#[cfg(windows)]
pub use win::*;
#[cfg(not(windows))]
mod stub;
#[cfg(not(windows))]
pub use stub::*;

/// Installed applications plus the user's registered executables. Runs the
/// (slow) PowerShell inventory; the engine uses `catalog::AppCatalog`, which
/// caches this, instead of calling it per task.
#[allow(dead_code)] // used by the opt-in live tests
pub fn discover(custom: &[Application]) -> Vec<Application> {
    let installed = discover_installed().unwrap_or_else(|e| {
        log::error!("application discovery failed: {e}");
        Vec::new()
    });
    merge_custom(installed, custom)
}

/// Adds user-registered executables to an installed-application list.
pub fn merge_custom(mut apps: Vec<Application>, custom: &[Application]) -> Vec<Application> {
    apps.extend_from_slice(custom);
    apps.sort_by(|a, b| a.name.cmp(&b.name));
    apps.dedup_by(|a, b| a.id == b.id);
    apps
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn screen_point(bounds: &Bounds, x: i32, y: i32) -> Result<(i32, i32), String> {
    if x < 0 || y < 0 || x >= bounds.width || y >= bounds.height {
        return Err("Coordinates outside observed window".into());
    }
    Ok((bounds.x + x, bounds.y + y))
}
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn application_matches_process(app: &Application, process: &str) -> bool {
    if process.is_empty() {
        return false;
    }
    if app.executable.eq_ignore_ascii_case("explorer.exe") {
        return app
            .arguments
            .first()
            .and_then(|a| a.strip_prefix("shell:AppsFolder\\"))
            .and_then(|id| id.split('_').next())
            .is_some_and(|package| {
                package.len() > 3
                    && process
                        .to_lowercase()
                        .contains(&format!("\\{}", package.to_lowercase()))
            });
    }
    process.eq_ignore_ascii_case(&app.executable)
}
