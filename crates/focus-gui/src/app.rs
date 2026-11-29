use eframe::egui::{self, Color32, RichText};

use crate::backend::{self, Tx};
use crate::editor;
use crate::sched::{self, Apply};
use crate::scx;
use crate::state::{ScxView, Shared, Snapshot};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Live,
    Rules,
    Scheduler,
}

#[derive(Default)]
struct RulesUi {
    text: String,
    seen_gen: u64,
    error: Option<String>,
}

#[derive(Default)]
struct SchedUi {
    selected: Option<String>,
    mode: Option<u32>,
    advanced: bool,
    args_text: String,
}

pub struct App {
    shared: Shared,
    tx: Tx,
    ncpus: u32,
    tab: Tab,
    rules: RulesUi,
    sched: SchedUi,
}

impl App {
    pub fn new(shared: Shared, tx: Tx) -> Self {
        Self {
            shared,
            tx,
            ncpus: backend::ncpus(),
            tab: Tab::Live,
            rules: RulesUi::default(),
            sched: SchedUi::default(),
        }
    }

    fn live(ui: &mut egui::Ui, snap: &Snapshot) {
        if let Some(e) = &snap.focusd_error {
            ui.colored_label(Color32::LIGHT_RED, e);
        }
        let focused = if snap.focused.is_empty() {
            "none"
        } else {
            &snap.focused
        };
        ui.label(RichText::new(format!("Focused: {focused}")).strong());
        ui.add_space(6.0);
        egui::ScrollArea::vertical().show(ui, |ui| {
            egui::Grid::new("units").striped(true).show(ui, |ui| {
                for h in ["Unit", "App", "CPU %", "Weight set", "Reason"] {
                    ui.strong(h);
                }
                ui.end_row();
                for u in &snap.units {
                    let managed = snap.managed.iter().find(|m| m.0 == u.name);
                    let name = RichText::new(&u.name);
                    ui.label(if u.name == snap.focused {
                        name.strong()
                    } else {
                        name
                    });
                    ui.label(&u.app_id);
                    ui.label(u.cpu.map_or_else(|| "-".into(), |c| format!("{c:.1}")));
                    ui.label(managed.map_or_else(String::new, |m| match m.1 {
                        0 => "quota only".into(),
                        w => w.to_string(),
                    }));
                    ui.label(managed.map_or("", |m| m.2.as_str()));
                    ui.end_row();
                }
            });
        });
    }

    fn rules(&mut self, ui: &mut egui::Ui, snap: &Snapshot) {
        let r = &mut self.rules;
        if r.seen_gen != snap.rules_gen {
            r.seen_gen = snap.rules_gen;
            r.text.clone_from(&snap.rules_text);
            r.error = editor::validate(&r.text, self.ncpus).err();
        }
        let mut changed = false;
        ui.horizontal(|ui| {
            let save = ui.add_enabled(
                r.error.is_none() && !snap.rules_busy && snap.rules_loaded,
                egui::Button::new("Save and reload"),
            );
            if save.clicked() {
                let _ = self.tx.focusd.send(backend::Cmd::SaveRules(r.text.clone()));
            }
            if ui
                .add_enabled(!snap.rules_busy, egui::Button::new("Reload from disk"))
                .clicked()
            {
                let _ = self.tx.focusd.send(backend::Cmd::LoadRules);
            }
            if ui
                .add_enabled(!snap.rules_busy, egui::Button::new("Ask focusd to reload"))
                .clicked()
            {
                let _ = self.tx.focusd.send(backend::Cmd::Reload);
            }
        });
        match (&r.error, &snap.rules_result) {
            (Some(e), _) => {
                ui.colored_label(Color32::LIGHT_RED, format!("Invalid, not saved: {e}"))
            }
            (None, Some(Ok(m))) => ui.colored_label(Color32::LIGHT_GREEN, m),
            (None, Some(Err(e))) => ui.colored_label(Color32::LIGHT_RED, e),
            (None, None) => ui.label("Valid"),
        };
        egui::ScrollArea::vertical().show(ui, |ui| {
            let edit = egui::TextEdit::multiline(&mut r.text)
                .code_editor()
                .desired_width(f32::INFINITY)
                .desired_rows(24);
            changed = ui.add(edit).changed();
        });
        if changed {
            r.error = editor::validate(&r.text, self.ncpus).err();
        }
    }

    fn scheduler(&mut self, ui: &mut egui::Ui, snap: &Snapshot) {
        let v = &snap.scx;
        let s = &mut self.sched;
        ensure_selection(s, v);
        let connected = v.error.is_none();
        ui.horizontal(|ui| {
            if ui.button("Refresh").clicked() {
                let _ = self.tx.scx.send(scx::Cmd::Refresh);
            }
            if let Some(e) = &v.error {
                ui.colored_label(Color32::LIGHT_RED, e);
            }
        });
        if connected {
            let running = sched::is_running(&v.current);
            ui.label(if running {
                format!(
                    "Running: {} (mode {}) {}",
                    v.current,
                    v.mode,
                    v.args.join(" ")
                )
            } else {
                "No scheduler running".to_owned()
            });
            ui.label(format!(
                "Default: {} (mode {})",
                v.default_sched, v.default_mode
            ));
        }
        ui.separator();
        let mut picked = s.selected.clone();
        egui::ComboBox::from_label("Scheduler")
            .selected_text(picked.as_deref().unwrap_or("-"))
            .show_ui(ui, |ui| {
                for name in &v.supported {
                    ui.selectable_value(&mut picked, Some(name.clone()), name);
                }
            });
        if picked != s.selected {
            s.selected = picked;
            s.mode = None;
            ensure_selection(s, v);
        }
        if let Some(name) = &s.selected {
            let modes = v.modes.get(name).map_or(&[][..], Vec::as_slice);
            let passes = v.mode_args.get(name);
            for m in modes {
                let args = passes
                    .and_then(|p| p.iter().find(|(id, _)| id == m))
                    .map_or_else(String::new, |(_, a)| a.join(" "));
                ui.radio_value(&mut s.mode, Some(*m), format!("mode {m}: {args}"));
            }
        }
        let b = sched::buttons(
            connected,
            v.busy,
            &v.current,
            v.mode,
            s.selected.as_deref().zip(s.mode),
        );
        let pick = s.selected.clone().zip(s.mode);
        self.controls(ui, v, b, pick);
        match &v.result {
            Some(Ok(m)) => ui.colored_label(Color32::LIGHT_GREEN, m),
            Some(Err(e)) => ui.colored_label(Color32::LIGHT_RED, e),
            None => ui.label(""),
        };
        ui.separator();
        self.advanced(ui, v);
    }

    fn controls(
        &self,
        ui: &mut egui::Ui,
        v: &ScxView,
        b: sched::Buttons,
        pick: Option<(String, u32)>,
    ) {
        let send = |c: scx::Cmd| {
            let _ = self.tx.scx.send(c);
        };
        ui.horizontal(|ui| {
            let label = if b.apply == Some(Apply::Switch) {
                "Switch"
            } else {
                "Start"
            };
            if ui
                .add_enabled(b.apply.is_some(), egui::Button::new(label))
                .clicked()
                && let Some((n, m)) = pick
            {
                send(if b.apply == Some(Apply::Switch) {
                    scx::Cmd::Switch(n, m)
                } else {
                    scx::Cmd::Start(n, m)
                });
            }
            if ui.add_enabled(b.stop, egui::Button::new("Stop")).clicked() {
                send(scx::Cmd::Stop);
            }
            if ui
                .add_enabled(b.restore, egui::Button::new("Restore default"))
                .clicked()
            {
                send(scx::Cmd::Restore);
            }
            if v.busy {
                ui.spinner();
                ui.label("waiting for scx_loader (a password prompt may be open)");
            }
        });
    }

    fn advanced(&mut self, ui: &mut egui::Ui, v: &ScxView) {
        let s = &mut self.sched;
        let connected = v.error.is_none();
        ui.checkbox(&mut s.advanced, "Advanced: custom arguments");
        if s.advanced {
            ui.label(
                "One argument per line. Passed to the scheduler as root, after a password prompt.",
            );
            ui.add(
                egui::TextEdit::multiline(&mut s.args_text)
                    .desired_rows(4)
                    .desired_width(f32::INFINITY),
            );
            let args = sched::parse_args(&s.args_text);
            if let Err(e) = &args {
                ui.colored_label(Color32::LIGHT_RED, e);
            }
            let name = s.selected.clone().filter(|_| connected && !v.busy);
            let go = args.ok().zip(name);
            let running = sched::is_running(&v.current);
            let label = if running {
                "Switch with args"
            } else {
                "Start with args"
            };
            if ui
                .add_enabled(go.is_some(), egui::Button::new(label))
                .clicked()
                && let Some((a, n)) = go
            {
                let _ = self.tx.scx.send(if running {
                    scx::Cmd::SwitchWithArgs(n, a)
                } else {
                    scx::Cmd::StartWithArgs(n, a)
                });
            }
        }
    }
}

/// Keeps the picked scheduler and mode valid as the list and the loader change.
fn ensure_selection(s: &mut SchedUi, v: &ScxView) {
    if s.selected.as_ref().is_none_or(|n| !v.supported.contains(n)) {
        s.selected = [&v.current, &v.default_sched]
            .into_iter()
            .find(|n| v.supported.contains(n))
            .or(v.supported.first())
            .cloned();
        s.mode = None;
    }
    let Some(modes) = s.selected.as_ref().and_then(|n| v.modes.get(n)) else {
        return;
    };
    if s.mode.is_none_or(|m| !modes.contains(&m)) {
        s.mode = modes.first().copied();
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let snap = self.shared.get();
        egui::Panel::top("tabs").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.tab, Tab::Live, "Live");
                ui.selectable_value(&mut self.tab, Tab::Rules, "Rules");
                ui.selectable_value(&mut self.tab, Tab::Scheduler, "Scheduler");
            });
        });
        egui::CentralPanel::default().show(ui, |ui| match self.tab {
            Tab::Live => Self::live(ui, &snap),
            Tab::Rules => self.rules(ui, &snap),
            Tab::Scheduler => self.scheduler(ui, &snap),
        });
    }
}
