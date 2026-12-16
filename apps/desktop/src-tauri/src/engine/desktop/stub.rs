//! Non-Windows stand-in. OpenVoiceFlow only controls Windows desktops; this
//! keeps the crate building on Linux/macOS for development and CI.
use crate::engine::types::*;
use std::sync::{atomic::AtomicBool, Arc};

pub fn foreground() -> Option<WindowTarget> {
    None
}
pub fn windows() -> Vec<WindowTarget> {
    Vec::new()
}
pub(crate) fn process_path(_pid: u32) -> String {
    String::new()
}
pub fn discover_installed() -> Result<Vec<Application>, String> {
    Err("Application discovery is only available on Windows".into())
}

const UNSUPPORTED: &str = "Desktop control is only available on Windows";

pub struct NativeDesktop {
    apps: Vec<Application>,
}
impl NativeDesktop {
    pub fn new(apps: Vec<Application>, _cancelled: Arc<AtomicBool>) -> Result<Self, String> {
        let _ = apps;
        Err(UNSUPPORTED.into())
    }
    pub fn set_cancel(&mut self, _cancelled: Arc<AtomicBool>) {}
    pub fn set_apps(&mut self, apps: Vec<Application>) {
        self.apps = apps;
    }
    pub fn prefetch(&mut self, _target: &WindowTarget) -> Result<usize, String> {
        Err(UNSUPPORTED.into())
    }
}
impl Desktop for NativeDesktop {
    fn catalog(&self) -> Vec<Application> {
        self.apps.clone()
    }
    fn observe(&mut self, _target: &WindowTarget, _screenshot: bool) -> Result<Observation, String> {
        Err(UNSUPPORTED.into())
    }
    fn execute(&mut self, _action: &Action, _o: &Observation) -> Result<WindowTarget, String> {
        Err(UNSUPPORTED.into())
    }
    fn release_keys(&mut self) {}
}
