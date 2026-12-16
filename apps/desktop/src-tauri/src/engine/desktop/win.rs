use super::{application_matches_process, screen_point};
use crate::engine::types::*;
use crate::injection::{ClipboardPasteInjector, TextInjector};
use enigo::{Axis, Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use windows::{
    core::{Interface, BOOL, PWSTR},
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::{Com::*, Threading::*},
        UI::{Accessibility::*, HiDpi::*, WindowsAndMessaging::*},
    },
};

fn hwnd(w: &WindowTarget) -> HWND {
    HWND(w.handle as *mut _)
}
pub fn foreground() -> Option<WindowTarget> {
    unsafe { target(GetForegroundWindow()).ok() }
}
unsafe fn target(h: HWND) -> Result<WindowTarget, String> {
    if !IsWindow(Some(h)).as_bool() {
        return Err("Target window no longer exists".into());
    }
    let mut pid = 0;
    GetWindowThreadProcessId(h, Some(&mut pid));
    let mut title = [0u16; 1024];
    let n = GetWindowTextW(h, &mut title);
    Ok(WindowTarget {
        handle: h.0 as i64,
        pid,
        title: String::from_utf16_lossy(&title[..n as usize]),
    })
}
fn valid(w: &WindowTarget) -> Result<(), String> {
    if unsafe { target(hwnd(w))? }.pid != w.pid {
        return Err("Window identity changed; observe again".into());
    }
    Ok(())
}
fn bounds(w: &WindowTarget) -> Result<Bounds, String> {
    valid(w)?;
    let mut r = RECT::default();
    unsafe { GetWindowRect(hwnd(w), &mut r) }.map_err(|e| e.to_string())?;
    Ok(rect(r))
}
fn rect(r: RECT) -> Bounds {
    Bounds {
        x: r.left,
        y: r.top,
        width: r.right - r.left,
        height: r.bottom - r.top,
    }
}
unsafe extern "system" fn collect_windows(h: HWND, data: LPARAM) -> BOOL {
    if IsWindowVisible(h).as_bool() {
        if let Ok(w) = target(h) {
            if !w.title.is_empty() {
                (*(data.0 as *mut Vec<WindowTarget>)).push(w);
            }
        }
    }
    BOOL(1)
}
pub fn windows() -> Vec<WindowTarget> {
    let mut v = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(collect_windows), LPARAM(&mut v as *mut _ as isize));
    }
    v
}
pub(crate) fn process_path(pid: u32) -> String {
    unsafe {
        let Ok(p) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let mut b = [0u16; 32768];
        let mut n = b.len() as u32;
        let ok = QueryFullProcessImageNameW(p, PROCESS_NAME_WIN32, PWSTR(b.as_mut_ptr()), &mut n)
            .is_ok();
        let _ = CloseHandle(p);
        if ok {
            String::from_utf16_lossy(&b[..n as usize])
        } else {
            String::new()
        }
    }
}

/// Scans Start Menu shortcuts, App Paths registrations and packaged apps.
pub fn discover_installed() -> Result<Vec<Application>, String> {
    use std::os::windows::process::CommandExt;
    // Fixed inventory script only. Model arguments never become shell code.
    let script = r#"[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); $ErrorActionPreference='SilentlyContinue'; $shell=New-Object -ComObject WScript.Shell; $items=@(); foreach($root in @([Environment]::GetFolderPath('StartMenu'),[Environment]::GetFolderPath('CommonStartMenu'))) { Get-ChildItem -LiteralPath $root -Filter *.lnk -Recurse | ForEach-Object { $l=$shell.CreateShortcut($_.FullName); if($l.TargetPath -like '*.exe' -and -not $l.Arguments) { $items+=@{id=$_.FullName;name=$_.BaseName;executable=$l.TargetPath;arguments=@()} } } }; foreach($root in @('HKCU:\Software\Microsoft\Windows\CurrentVersion\App Paths','HKLM:\Software\Microsoft\Windows\CurrentVersion\App Paths')) { Get-ChildItem $root | ForEach-Object { $p=$_.GetValue(''); if($p) {$items+=@{id=$_.Name;name=$_.PSChildName;executable=$p.Trim('"');arguments=@()}} } }; Get-StartApps | ForEach-Object {if($_.AppID -match '!') {$items+=@{id=$_.AppID;name=$_.Name;executable='explorer.exe';arguments=@(('shell:AppsFolder\'+$_.AppID))}}}; ConvertTo-Json -InputObject @($items) -Compress"#;
    let output = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .creation_flags(0x08000000)
        .output()
        .map_err(|e| format!("could not start PowerShell: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "PowerShell exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).chars().take(300).collect::<String>()
        ));
    }
    let mut apps: Vec<Application> = serde_json::from_slice(&output.stdout).map_err(|e| {
        format!(
            "unexpected application inventory output ({e}): {}",
            String::from_utf8_lossy(&output.stderr).chars().take(300).collect::<String>()
        )
    })?;
    let mut seen = std::collections::HashSet::new();
    apps.retain(|a| seen.insert((a.executable.to_lowercase(), a.arguments.clone())));
    for (i, a) in apps.iter_mut().enumerate() {
        a.id = format!("installed-{i}");
    }
    Ok(apps)
}

pub struct NativeDesktop {
    automation: IUIAutomation,
    /// Batched property reads for a whole subtree in one cross-process call.
    cache_request: IUIAutomationCacheRequest,
    controls: HashMap<String, IUIAutomationElement>,
    apps: Vec<Application>,
    sequence: u64,
    input: Enigo,
    cancelled: Arc<AtomicBool>,
    observed_at: Instant,
    /// Latest full observation, reusable while the window has not changed.
    last: Option<Observation>,
    /// Structure-change subscription for the observed window.
    watch: Option<Watch>,
    _com: ComApartment,
}
/// Set by UI Automation when the watched window's element tree changes.
struct Watch {
    handle: i64,
    root: IUIAutomationElement,
    handler: IUIAutomationStructureChangedEventHandler,
    changed: Arc<AtomicBool>,
}
#[windows::core::implement(IUIAutomationStructureChangedEventHandler)]
struct ChangeFlag(Arc<AtomicBool>);
impl IUIAutomationStructureChangedEventHandler_Impl for ChangeFlag_Impl {
    fn HandleStructureChangedEvent(
        &self,
        _sender: windows::core::Ref<'_, IUIAutomationElement>,
        _change: StructureChangeType,
        _runtime_id: *const SAFEARRAY,
    ) -> windows::core::Result<()> {
        self.0.store(true, Ordering::SeqCst);
        Ok(())
    }
}
/// How long a reused observation (for example the one read while the user
/// was still speaking) stays valid when nothing changed.
const REUSE_WINDOW: Duration = Duration::from_secs(20);
/// Upper bound on elements read per observation.
const MAX_ELEMENTS: i32 = 1500;
struct ComApartment;
impl Drop for ComApartment {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}
impl NativeDesktop {
    pub fn new(apps: Vec<Application>, cancelled: Arc<AtomicBool>) -> Result<Self, String> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED)
                .ok()
                .map_err(|e| e.to_string())?;
            let apartment = ComApartment;
            let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let automation: IUIAutomation =
                CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                    .map_err(|e| e.to_string())?;
            if let Ok(v2) = automation.cast::<IUIAutomation2>() {
                let _ = v2.SetConnectionTimeout(2000);
                let _ = v2.SetTransactionTimeout(3000);
            }
            let cache_request = automation.CreateCacheRequest().map_err(|e| e.to_string())?;
            for property in [
                UIA_NamePropertyId,
                UIA_ControlTypePropertyId,
                UIA_BoundingRectanglePropertyId,
                UIA_IsOffscreenPropertyId,
                UIA_IsPasswordPropertyId,
                UIA_IsEnabledPropertyId,
                UIA_ValueValuePropertyId,
                UIA_ValueIsReadOnlyPropertyId,
                UIA_IsValuePatternAvailablePropertyId,
            ] {
                cache_request.AddProperty(property).map_err(|e| e.to_string())?;
            }
            cache_request
                .AddPattern(UIA_ValuePatternId)
                .map_err(|e| e.to_string())?;
            cache_request
                .SetTreeFilter(&automation.ControlViewCondition().map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
            Ok(Self {
                automation,
                cache_request,
                controls: HashMap::new(),
                apps,
                sequence: 0,
                input: Enigo::new(&Settings::default()).map_err(|e| e.to_string())?,
                cancelled,
                observed_at: Instant::now(),
                last: None,
                watch: None,
                _com: apartment,
            })
        }
    }
    /// Uses this task's cancel flag for focus waits and input.
    pub fn set_cancel(&mut self, cancelled: Arc<AtomicBool>) {
        self.cancelled = cancelled;
    }
    pub fn set_apps(&mut self, apps: Vec<Application>) {
        self.apps = apps;
    }
    /// Reads the target window ahead of the task (on hotkey press). The next
    /// `observe` of the same window reuses it if the window did not change.
    /// Returns the number of elements read.
    pub fn prefetch(&mut self, w: &WindowTarget) -> Result<usize, String> {
        if w.pid == std::process::id() {
            return Err("own window".into());
        }
        let observation = self.read(w, false)?;
        Ok(observation.controls.len())
    }
    /// True when the window may differ from the last observation: no change
    /// subscription, a structure-change event since, or a different window.
    fn changed_since(&self, o: &Observation) -> bool {
        match &self.watch {
            Some(watch) => watch.handle != o.window.handle || watch.changed.load(Ordering::SeqCst),
            None => true,
        }
    }
    /// Subscribes to element-tree changes of `w`, replacing an earlier window's
    /// subscription. Without one every observation is a fresh read.
    unsafe fn watch(&mut self, w: &WindowTarget, root: &IUIAutomationElement) {
        if self.watch.as_ref().is_some_and(|watch| watch.handle == w.handle) {
            if let Some(watch) = &self.watch {
                watch.changed.store(false, Ordering::SeqCst);
            }
            return;
        }
        if let Some(old) = self.watch.take() {
            let _ = self
                .automation
                .RemoveStructureChangedEventHandler(&old.root, &old.handler);
        }
        let changed = Arc::new(AtomicBool::new(false));
        let handler: IUIAutomationStructureChangedEventHandler = ChangeFlag(changed.clone()).into();
        match self.automation.AddStructureChangedEventHandler(
            root,
            TreeScope_Subtree,
            None,
            &handler,
        ) {
            Ok(()) => {
                self.watch = Some(Watch {
                    handle: w.handle,
                    root: root.clone(),
                    handler,
                    changed,
                })
            }
            Err(e) => log::debug!("UI change events unavailable for '{}': {e}", w.title),
        }
    }
    /// Full accessibility read of `w` in one batched call (cache request).
    fn read(&mut self, w: &WindowTarget, screenshot: bool) -> Result<Observation, String> {
        self.focus(w)?;
        self.sequence += 1;
        self.controls.clear();
        self.last = None;
        let b = bounds(w)?;
        if w.pid == std::process::id() {
            return Ok(Observation{id:self.sequence,window:w.clone(),bounds:b,scale:1.0,controls:vec![],accessibility_error:Some("OpenVoiceFlow's own settings are excluded to protect stored credentials. Open or focus the requested external application.".into()),screenshot:None});
        }
        let mut controls = Vec::new();
        let mut error = None;
        unsafe {
            let result = (|| -> windows::core::Result<()> {
                let root = self.automation.ElementFromHandle(hwnd(w))?;
                // Subscribe before reading so a change during the read is not missed.
                self.watch(w, &root);
                // Control view skips purely structural elements.
                let elements = root.FindAllBuildCache(
                    TreeScope_Subtree,
                    &self.automation.ControlViewCondition()?,
                    &self.cache_request,
                )?;
                let mut text_reads = 0;
                for i in 0..elements.Length()?.min(MAX_ELEMENTS) {
                    let c = elements.GetElement(i)?;
                    if c.CachedIsPassword().unwrap_or(BOOL(1)).as_bool()
                        || c.CachedIsOffscreen().unwrap_or(BOOL(1)).as_bool()
                    {
                        continue;
                    }
                    let r = rect(c.CachedBoundingRectangle().unwrap_or_default());
                    if r.width <= 0 || r.height <= 0 {
                        continue;
                    }
                    let id = format!("{}:{}", self.sequence, i);
                    let value = c
                        .GetCachedPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                        .ok();
                    let name = c.CachedName().unwrap_or_default().to_string();
                    let role = c.CachedControlType().unwrap_or_default().0;
                    let mut text = value
                        .as_ref()
                        .and_then(|p| p.CachedValue().ok())
                        .map(|s| s.to_string())
                        .filter(|s| !s.is_empty());
                    // Document text is not cacheable; read it live for the
                    // first few documents/edits only.
                    if text.is_none() && (role == 50030 || role == 50004) && text_reads < 3 {
                        text_reads += 1;
                        text = c
                            .GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
                            .ok()
                            .and_then(|p| p.DocumentRange().ok())
                            .and_then(|r| r.GetText(4000).ok())
                            .map(|s| s.to_string());
                    }
                    controls.push(Control {
                        id: id.clone(),
                        name: name.chars().take(400).collect(),
                        role: format!("{role}"),
                        bounds: r,
                        editable: role == 50004
                            || role == 50030
                            || value
                                .as_ref()
                                .is_some_and(|v| v.CachedIsReadOnly().is_ok_and(|b| !b.as_bool())),
                        value: text.map(|s| s.chars().take(4000).collect()),
                    });
                    self.controls.insert(id, c);
                }
                Ok(())
            })();
            if let Err(e) = result {
                error = Some(e.to_string());
            }
        }
        self.observed_at = Instant::now();
        let observation = Observation {
            id: self.sequence,
            window: unsafe { target(hwnd(w))? },
            bounds: b.clone(),
            scale: unsafe { GetDpiForWindow(hwnd(w)) as f64 / 96.0 },
            controls,
            accessibility_error: error,
            screenshot: if screenshot { Some(capture(&b)?) } else { None },
        };
        if observation.accessibility_error.is_none() {
            self.last = Some(observation.clone());
        }
        Ok(observation)
    }
    /// After opening something: the window that came to the front, if one
    /// did within a moment, else the previous target.
    fn wait_for_new_foreground(
        &self,
        before: Option<WindowTarget>,
        fallback: &WindowTarget,
    ) -> WindowTarget {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && !self.cancelled.load(Ordering::SeqCst) {
            if let Some(now) = foreground() {
                if before.as_ref().is_none_or(|b| b.handle != now.handle) && !now.title.is_empty() {
                    return now;
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        fallback.clone()
    }
    fn focus(&self, w: &WindowTarget) -> Result<(), String> {
        if self.cancelled.load(Ordering::SeqCst) {
            return Err("Cancelled".into());
        }
        valid(w)?;
        unsafe {
            if IsIconic(hwnd(w)).as_bool() {
                let _ = ShowWindow(hwnd(w), SW_RESTORE);
            }
            let _ = SetForegroundWindow(hwnd(w));
            if GetForegroundWindow() != hwnd(w) {
                let current = GetCurrentThreadId();
                let foreground_thread = GetWindowThreadProcessId(GetForegroundWindow(), None);
                let attached = foreground_thread != 0
                    && foreground_thread != current
                    && AttachThreadInput(current, foreground_thread, true).as_bool();
                let _ = BringWindowToTop(hwnd(w));
                let _ = SetForegroundWindow(hwnd(w));
                if attached {
                    let _ = AttachThreadInput(current, foreground_thread, false);
                }
            }
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if self.cancelled.load(Ordering::SeqCst) {
                return Err("Cancelled".into());
            }
            if foreground().is_some_and(|f| f.handle == w.handle && f.pid == w.pid) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        Err("Windows refused foreground focus; select the application and resume".into())
    }
    fn check(&self, id: u64, o: &Observation) -> Result<(), String> {
        if self.cancelled.load(Ordering::SeqCst) {
            return Err("Cancelled".into());
        }
        if id != o.id || id != self.sequence || self.observed_at.elapsed() > Duration::from_secs(60)
        {
            return Err("Stale observation; observe again".into());
        }
        if bounds(&o.window)? != o.bounds {
            return Err("Window moved or resized; observe again".into());
        }
        self.focus(&o.window)
    }
    fn control(&self, id: &str, o: &Observation) -> Result<&IUIAutomationElement, String> {
        let c = self
            .controls
            .get(id)
            .ok_or("Control is not in current observation")?;
        let old = o
            .controls
            .iter()
            .find(|c| c.id == id)
            .ok_or("Unknown control")?;
        if unsafe { rect(c.CurrentBoundingRectangle().map_err(|e| e.to_string())?) } != old.bounds {
            return Err("Control moved; observe again".into());
        }
        // Same place, different element (for example a re-rendered list).
        let name = unsafe { c.CurrentName() }.map(|n| n.to_string()).unwrap_or_default();
        if name.chars().take(400).collect::<String>() != old.name {
            return Err("Control changed; observe again".into());
        }
        if unsafe { c.CurrentIsPassword().unwrap_or(BOOL(1)).as_bool() } {
            return Err("Password fields require manual input".into());
        }
        Ok(c)
    }
}
impl Desktop for NativeDesktop {
    fn catalog(&self) -> Vec<Application> {
        self.apps.clone()
    }
    fn observe(&mut self, w: &WindowTarget, screenshot: bool) -> Result<Observation, String> {
        // Reuse the previous read (often the one taken while the user was
        // speaking) when it is recent, for the same window, nothing has been
        // executed since, and UI Automation reported no change.
        if !screenshot {
            if let Some(last) = self.last.clone() {
                if last.window.handle == w.handle
                    && last.window.pid == w.pid
                    && last.id == self.sequence
                    && self.observed_at.elapsed() < REUSE_WINDOW
                    && !self.changed_since(&last)
                    && bounds(w).is_ok_and(|b| b == last.bounds)
                {
                    self.focus(w)?;
                    self.observed_at = Instant::now();
                    return Ok(last);
                }
            }
        }
        self.read(w, screenshot)
    }
    fn observe_window(&mut self, w: &WindowTarget) -> Result<Observation, String> {
        self.focus(w)?;
        self.sequence += 1;
        self.controls.clear();
        self.last = None;
        let b = bounds(w)?;
        self.observed_at = Instant::now();
        Ok(Observation {
            id: self.sequence,
            window: unsafe { target(hwnd(w))? },
            bounds: b,
            scale: unsafe { GetDpiForWindow(hwnd(w)) as f64 / 96.0 },
            controls: vec![],
            accessibility_error: None,
            screenshot: None,
        })
    }
    fn ui_changed_since(&self, o: &Observation) -> bool {
        o.id != self.sequence || self.changed_since(o)
    }
    fn execute(&mut self, a: &Action, o: &Observation) -> Result<WindowTarget, String> {
        if self.cancelled.load(Ordering::SeqCst) {
            return Err("Cancelled".into());
        }
        // Whatever runs next may change the window: never reuse a read across it.
        self.last = None;
        let map = |e: enigo::InputError| e.to_string();
        match a {
            Action::OpenApp { app_id } => {
                let app = self
                    .apps
                    .iter()
                    .find(|a| &a.id == app_id)
                    .ok_or("Application ID not in catalog")?
                    .clone();
                let matches = |w: &WindowTarget| {
                    let p = process_path(w.pid);
                    application_matches_process(&app, &p)
                };
                if let Some(w) = windows().into_iter().find(&matches) {
                    self.focus(&w)?;
                    return Ok(w);
                }
                std::process::Command::new(&app.executable)
                    .args(&app.arguments)
                    .spawn()
                    .map_err(|e| e.to_string())?;
                let end = Instant::now() + Duration::from_secs(15);
                while Instant::now() < end {
                    if self.cancelled.load(Ordering::SeqCst) {
                        return Err("Cancelled".into());
                    }
                    if let Some(w) = windows().into_iter().find(&matches) {
                        self.focus(&w)?;
                        return Ok(w);
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                return Err(
                    "Application launched but no matching window appeared; observe or ask user"
                        .into(),
                );
            }
            Action::FocusWindow { window } => {
                self.focus(window)?;
                return Ok(window.clone());
            }
            Action::FindApps { query } => {
                if !query.is_empty()
                    && query
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || ['.', '-', '_'].contains(&c))
                {
                    let name = if query.to_lowercase().ends_with(".exe") {
                        query.clone()
                    } else {
                        format!("{query}.exe")
                    };
                    let mut directories =
                        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                            .collect::<Vec<_>>();
                    if let Some(root) = std::env::var_os("WINDIR") {
                        directories.push(std::path::PathBuf::from(root).join("System32"));
                    }
                    if let Some(path) = directories
                        .into_iter()
                        .map(|d| d.join(&name))
                        .find(|p| p.is_file())
                    {
                        let executable = path.to_string_lossy().to_string();
                        if !self
                            .apps
                            .iter()
                            .any(|a| a.executable.eq_ignore_ascii_case(&executable))
                        {
                            self.apps.push(Application {
                                id: format!("path-{}", self.apps.len()),
                                name: query.clone(),
                                executable,
                                arguments: vec![],
                            });
                        }
                    }
                }
            }
            Action::Observe { .. } | Action::FindControls { .. } => {}
            Action::OpenUrl { url } => {
                if crate::engine::instant::looks_like_url(url).as_deref() != Some(url.as_str()) {
                    return Err("Only plain http(s) web addresses can be opened".into());
                }
                let before = foreground();
                tauri_plugin_opener::open_url(url, None::<&str>).map_err(|e| e.to_string())?;
                return Ok(self.wait_for_new_foreground(before, &o.window));
            }
            Action::OpenFolder { folder } => {
                let path = known_folder(folder)?;
                let before = foreground();
                std::process::Command::new("explorer.exe")
                    .arg(&path)
                    .spawn()
                    .map_err(|e| format!("Could not open {folder}: {e}"))?;
                return Ok(self.wait_for_new_foreground(before, &o.window));
            }
            Action::Scroll {
                observation_id,
                dx,
                dy,
            } => {
                self.check(*observation_id, o)?;
                let (dx, dy) = ((*dx).clamp(-30, 30), (*dy).clamp(-30, 30));
                // Wheel input goes to the window under the cursor: move it
                // over the window only when it is elsewhere, then put it back.
                let mut cursor = POINT::default();
                let have_cursor = unsafe { GetCursorPos(&mut cursor) }.is_ok();
                let b = &o.bounds;
                let inside = have_cursor
                    && cursor.x >= b.x
                    && cursor.y >= b.y
                    && cursor.x < b.x + b.width
                    && cursor.y < b.y + b.height;
                if !inside {
                    self.input
                        .move_mouse(b.x + b.width / 2, b.y + b.height / 2, Coordinate::Abs)
                        .map_err(map)?;
                }
                if dy != 0 {
                    self.input.scroll(dy, Axis::Vertical).map_err(map)?;
                }
                if dx != 0 {
                    self.input.scroll(dx, Axis::Horizontal).map_err(map)?;
                }
                if !inside && have_cursor {
                    let _ = self.input.move_mouse(cursor.x, cursor.y, Coordinate::Abs);
                }
            }
            Action::WindowCommand {
                observation_id,
                command,
            } => {
                self.check(*observation_id, o)?;
                let show = match command.as_str() {
                    "minimize" => SW_MINIMIZE,
                    "maximize" => SW_MAXIMIZE,
                    "restore" => SW_RESTORE,
                    _ => return Err("Unsupported window command".into()),
                };
                unsafe {
                    let _ = ShowWindow(hwnd(&o.window), show);
                }
            }
            Action::TypeText {
                observation_id,
                control_id,
                text,
            } => {
                self.check(*observation_id, o)?;
                if text.len() > 32768 {
                    return Err("Text exceeds 32 KiB limit".into());
                }
                if let Some(id) = control_id {
                    if !o.controls.iter().any(|c| c.id == *id && c.editable) {
                        return Err("Target is not an editable field".into());
                    }
                    unsafe {
                        self.control(id, o)?.SetFocus().map_err(|e| e.to_string())?;
                    }
                }
                let focused = unsafe {
                    self.automation
                        .GetFocusedElement()
                        .map_err(|e| e.to_string())?
                };
                if unsafe { focused.CurrentIsPassword().unwrap_or(BOOL(1)).as_bool() } {
                    return Err("Password fields require manual input".into());
                }
                if unsafe { focused.CurrentProcessId().unwrap_or_default() } as u32 != o.window.pid
                {
                    return Err("Focused field belongs to another application".into());
                }
                ClipboardPasteInjector
                    .insert_text_checked(text, &|| {
                        use crate::injection::InjectionError;
                        if self.cancelled.load(Ordering::SeqCst)
                            || !foreground().is_some_and(|w| {
                                w.handle == o.window.handle && w.pid == o.window.pid
                            })
                        {
                            return Err(InjectionError::Input(
                                "Focus changed or task cancelled before paste".into(),
                            ));
                        }
                        let same = unsafe {
                            self.automation.GetFocusedElement().and_then(|current| {
                                self.automation.CompareElements(&focused, &current)
                            })
                        }
                        .is_ok_and(|v| v.as_bool());
                        if !same {
                            return Err(InjectionError::Input(
                                "Focused field changed before paste".into(),
                            ));
                        }
                        Ok(())
                    })
                    .map_err(|e| e.to_string())?;
                if let Ok(p) = unsafe {
                    focused.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                } {
                    let end = Instant::now() + Duration::from_secs(2);
                    let mut matched = false;
                    while Instant::now() < end {
                        if unsafe { p.CurrentValue() }.is_ok_and(|v| v.to_string().contains(text)) {
                            matched = true;
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    if !matched {
                        return Err("Text input result uncertain; inspect before retrying to avoid duplication".into());
                    }
                }
            }
            Action::Search {
                observation_id,
                control_id,
                query,
            } => {
                self.check(*observation_id, o)?;
                let query = query.trim();
                if query.is_empty() || query.len() > 2048 {
                    return Err("Search query must contain 1–2048 characters".into());
                }
                let info = o
                    .controls
                    .iter()
                    .find(|control| control.id == *control_id)
                    .ok_or("Search field is not in the current observation")?;
                if !info.editable {
                    return Err("Search target is not an editable field".into());
                }
                let label = format!("{} {}", info.name, info.value.as_deref().unwrap_or(""))
                    .to_lowercase();
                if !["search", "find", "query"]
                    .iter()
                    .any(|word| label.contains(word))
                {
                    return Err("Choose an observed field labeled Search, Find, or Query".into());
                }
                unsafe {
                    self.control(control_id, o)?.SetFocus().map_err(|e| e.to_string())?;
                }
                let focused = unsafe {
                    self.automation
                        .GetFocusedElement()
                        .map_err(|e| e.to_string())?
                };
                if unsafe { focused.CurrentIsPassword().unwrap_or(BOOL(1)).as_bool() }
                    || unsafe { focused.CurrentProcessId().unwrap_or_default() } as u32 != o.window.pid
                {
                    return Err("Search target is unsafe or belongs to another application".into());
                }
                let chord = [Key::Control, Key::Unicode('a')];
                for key in chord {
                    self.input.key(key, Direction::Press).map_err(map)?;
                }
                for key in chord.iter().rev() {
                    let _ = self.input.key(*key, Direction::Release);
                }
                ClipboardPasteInjector
                    .insert_text_checked(query, &|| {
                        use crate::injection::InjectionError;
                        if self.cancelled.load(Ordering::SeqCst)
                            || !foreground().is_some_and(|w| {
                                w.handle == o.window.handle && w.pid == o.window.pid
                            })
                        {
                            return Err(InjectionError::Input(
                                "Focus changed or task cancelled before search input".into(),
                            ));
                        }
                        let same = unsafe {
                            self.automation.GetFocusedElement().and_then(|current| {
                                self.automation.CompareElements(&focused, &current)
                            })
                        }
                        .is_ok_and(|v| v.as_bool());
                        if !same {
                            return Err(InjectionError::Input(
                                "Search field lost focus before input".into(),
                            ));
                        }
                        Ok(())
                    })
                    .map_err(|e| e.to_string())?;
                if let Ok(pattern) = unsafe {
                    focused.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                } {
                    let deadline = Instant::now() + Duration::from_secs(2);
                    let mut matched = false;
                    while Instant::now() < deadline {
                        if unsafe { pattern.CurrentValue() }
                            .is_ok_and(|value| value.to_string().contains(query))
                        {
                            matched = true;
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(40));
                    }
                    if !matched {
                        return Err("Search text was not confirmed in the selected field; not submitting".into());
                    }
                }
                self.input.key(Key::Return, Direction::Press).map_err(map)?;
                let _ = self.input.key(Key::Return, Direction::Release);
            }
            Action::Key {
                observation_id,
                keys,
            } => {
                self.check(*observation_id, o)?;
                if unsafe {
                    self.automation
                        .GetFocusedElement()
                        .and_then(|e| e.CurrentIsPassword())
                        .is_ok_and(|v| v.as_bool())
                } && !keys
                    .iter()
                    .all(|k| ["tab", "escape"].contains(&k.to_lowercase().as_str()))
                {
                    return Err("Password fields require manual input".into());
                }
                let parsed: Result<Vec<Key>, String> = keys.iter().map(|s| key(s)).collect();
                let parsed = parsed?;
                if parsed.is_empty() || parsed.len() > 5 {
                    return Err("Use one key or a shortcut with up to five keys".into());
                }
                let result: Result<(), String> = (|| {
                    for k in &parsed {
                        self.input.key(*k, Direction::Press).map_err(map)?;
                    }
                    Ok(())
                })();
                for k in parsed.iter().rev() {
                    let _ = self.input.key(*k, Direction::Release);
                }
                result?;
            }
            Action::Pointer {
                observation_id,
                control_id,
                x,
                y,
                operation,
                amount,
            } => {
                self.check(*observation_id, o)?;
                let (px, py) = if let Some(id) = control_id {
                    let r = unsafe {
                        rect(
                            self.control(id, o)?
                                .CurrentBoundingRectangle()
                                .map_err(|e| e.to_string())?,
                        )
                    };
                    (r.x + r.width / 2, r.y + r.height / 2)
                } else {
                    if o.screenshot.is_none() {
                        return Err("Coordinates require a screenshot observation".into());
                    }
                    let (x, y) = (x.ok_or("Missing x")?, y.ok_or("Missing y")?);
                    screen_point(&o.bounds, x, y)?
                };
                if !["move", "click", "double_click", "right_click", "scroll"]
                    .contains(&operation.as_str())
                {
                    return Err("Unsupported pointer operation".into());
                }
                self.input
                    .move_mouse(px, py, Coordinate::Abs)
                    .map_err(map)?;
                match operation.as_str() {
                    "move" => {}
                    "scroll" => self
                        .input
                        .scroll(amount.unwrap_or(3).clamp(-20, 20), Axis::Vertical)
                        .map_err(map)?,
                    "right_click" => self
                        .input
                        .button(Button::Right, Direction::Click)
                        .map_err(map)?,
                    _ => {
                        self.input
                            .button(Button::Left, Direction::Click)
                            .map_err(map)?;
                        if operation == "double_click" {
                            self.input
                                .button(Button::Left, Direction::Click)
                                .map_err(map)?;
                        }
                    }
                }
            }
        }
        Ok(o.window.clone())
    }
    fn release_keys(&mut self) {
        for k in [Key::Control, Key::Shift, Key::Alt, Key::Meta] {
            let _ = self.input.key(k, Direction::Release);
        }
    }
}
impl Drop for NativeDesktop {
    fn drop(&mut self) {
        self.release_keys();
        if let Some(watch) = self.watch.take() {
            unsafe {
                let _ = self
                    .automation
                    .RemoveStructureChangedEventHandler(&watch.root, &watch.handler);
            }
        }
    }
}
fn key(s: &str) -> Result<Key, String> {
    Ok(match s.to_lowercase().as_str() {
        "enter" => Key::Return,
        "tab" => Key::Tab,
        "escape" => Key::Escape,
        "backspace" => Key::Backspace,
        "delete" => Key::Delete,
        "control" | "ctrl" => Key::Control,
        "alt" => Key::Alt,
        "shift" => Key::Shift,
        "meta" | "win" => Key::Meta,
        "space" => Key::Space,
        "up" => Key::UpArrow,
        "down" => Key::DownArrow,
        "left" => Key::LeftArrow,
        "right" => Key::RightArrow,
        "home" => Key::Home,
        "end" => Key::End,
        "pageup" => Key::PageUp,
        "pagedown" => Key::PageDown,
        "insert" => Key::Insert,
        "capslock" => Key::CapsLock,
        "printscreen" => Key::PrintScr,
        "menu" => Key::Apps,
        "plus" => Key::Unicode('+'),
        "minus" => Key::Unicode('-'),
        "comma" => Key::Unicode(','),
        "f1" => Key::F1,
        "f2" => Key::F2,
        "f3" => Key::F3,
        "f4" => Key::F4,
        "f5" => Key::F5,
        "f6" => Key::F6,
        "f7" => Key::F7,
        "f8" => Key::F8,
        "f9" => Key::F9,
        "f10" => Key::F10,
        "f11" => Key::F11,
        "f12" => Key::F12,
        _ => {
            let mut c = s.chars();
            let first = c.next().ok_or("Empty key")?;
            if c.next().is_some() {
                return Err("Unsupported key".into());
            }
            Key::Unicode(first)
        }
    })
}

/// Path of a well-known user folder (follows OneDrive/folder redirection).
fn known_folder(name: &str) -> Result<std::path::PathBuf, String> {
    use windows::Win32::UI::Shell::*;
    let id = match name {
        "downloads" => FOLDERID_Downloads,
        "documents" => FOLDERID_Documents,
        "desktop" => FOLDERID_Desktop,
        "pictures" => FOLDERID_Pictures,
        "music" => FOLDERID_Music,
        "videos" => FOLDERID_Videos,
        "home" => FOLDERID_Profile,
        _ => return Err("Unknown folder".into()),
    };
    unsafe {
        let path = SHGetKnownFolderPath(&id, KNOWN_FOLDER_FLAG(0), None).map_err(|e| e.to_string())?;
        let result = path.to_string().map_err(|e| e.to_string());
        CoTaskMemFree(Some(path.0 as *const _));
        Ok(std::path::PathBuf::from(result?))
    }
}

fn capture(b: &Bounds) -> Result<String, String> {
    use base64::Engine;
    use std::io::Cursor;
    if b.width <= 0 || b.height <= 0 || b.width > 10000 || b.height > 10000 {
        return Err("Invalid screenshot bounds".into());
    }
    unsafe {
        let dc = GetDC(None);
        let mem = CreateCompatibleDC(Some(dc));
        let bmp = CreateCompatibleBitmap(dc, b.width, b.height);
        let old = SelectObject(mem, HGDIOBJ(bmp.0));
        let copied = BitBlt(mem, 0, 0, b.width, b.height, Some(dc), b.x, b.y, SRCCOPY);
        SelectObject(mem, old);
        let mut info = BITMAPINFO::default();
        info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = b.width;
        info.bmiHeader.biHeight = -b.height;
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        let mut pixels = vec![0u8; (b.width * b.height * 4) as usize];
        let lines = GetDIBits(
            mem,
            bmp,
            0,
            b.height as u32,
            Some(pixels.as_mut_ptr() as *mut _),
            &mut info,
            DIB_RGB_COLORS,
        );
        let _ = DeleteObject(HGDIOBJ(bmp.0));
        let _ = DeleteDC(mem);
        ReleaseDC(None, dc);
        copied.map_err(|e| e.to_string())?;
        if lines == 0 {
            return Err("Screenshot capture failed".into());
        }
        for p in pixels.chunks_exact_mut(4) {
            p.swap(0, 2);
            p[3] = 255;
        }
        let image = image::RgbaImage::from_raw(b.width as u32, b.height as u32, pixels)
            .ok_or("Screenshot conversion failed")?;
        let mut encoded = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut encoded, image::ImageFormat::Png)
            .map_err(|e| e.to_string())?;
        Ok(base64::engine::general_purpose::STANDARD.encode(encoded.into_inner()))
    }
}
