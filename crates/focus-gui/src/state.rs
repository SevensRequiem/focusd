use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;

use crate::cgroups::UnitRow;

#[derive(Debug, Clone, Default)]
pub struct ScxView {
    pub error: Option<String>,
    pub supported: Vec<String>,
    pub current: String,
    pub mode: u32,
    pub args: Vec<String>,
    pub default_sched: String,
    pub default_mode: u32,
    pub modes: HashMap<String, Vec<u32>>,
    pub mode_args: HashMap<String, Vec<(u32, Vec<String>)>>,
    pub busy: bool,
    pub result: Option<Result<String, String>>,
}

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub units: Vec<UnitRow>,
    pub focused: String,
    /// (unit, weight focusd set, reason), as returned by `Status()`.
    pub managed: Vec<(String, u32, String)>,
    pub focusd_error: Option<String>,
    pub rules_text: String,
    /// Bumped whenever `rules_text` is replaced, so the editor knows to reload its buffer.
    pub rules_gen: u64,
    /// True only while the editor buffer reflects what was last read from, or written to, disk.
    pub rules_loaded: bool,
    pub rules_busy: bool,
    pub rules_result: Option<Result<String, String>>,
    pub scx: ScxView,
}

/// Written by the background thread, read by the UI once per frame.
#[derive(Clone)]
pub struct Shared {
    snap: Arc<Mutex<Snapshot>>,
    ctx: eframe::egui::Context,
}

impl Shared {
    #[must_use]
    pub fn new(ctx: eframe::egui::Context) -> Self {
        Self {
            snap: Arc::default(),
            ctx,
        }
    }

    #[must_use]
    pub fn get(&self) -> Snapshot {
        self.snap.lock().clone()
    }

    pub fn update(&self, f: impl FnOnce(&mut Snapshot)) {
        f(&mut self.snap.lock());
        self.ctx.request_repaint();
    }
}
