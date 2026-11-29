#![cfg_attr(test, expect(clippy::unwrap_used, reason = "tests may unwrap"))]

mod app;
mod backend;
mod cgroups;
mod editor;
mod sched;
mod scx;
mod state;

use eframe::egui;

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_app_id("moe.requiem.focus-gui")
            .with_inner_size([900.0, 600.0]),
        ..eframe::NativeOptions::default()
    };
    eframe::run_native(
        "focus-gui",
        options,
        Box::new(|cc| {
            let shared = state::Shared::new(cc.egui_ctx.clone());
            let tx = backend::spawn(shared.clone())?;
            Ok(Box::new(app::App::new(shared, tx)))
        }),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))
}
