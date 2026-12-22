//! the kitchen — a cmux-style workspace manager for agent-driven PR work.

mod api;
mod app;
mod ask_thread;
mod attach;
mod dashboard_view;
mod engine;
mod hidden;
mod keybindings;
mod links;
mod notify;
mod panels;
mod plan_view;
mod plugins;
mod relay;
mod settings;
mod slack;
mod terminal;
#[cfg(test)]
mod test_util;
mod theme;
mod ui;
mod viewer;
mod web;

use std::sync::Arc;

fn main() -> eframe::Result {
    kitchen_core::host::augment_local_path();
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).format_timestamp_millis().init();
    let db_path = kitchen_proto::state_dir().join("kitchen.db");
    let hidden = hidden::active();
    let mut viewport = egui::ViewportBuilder::default();
    if hidden {
        viewport = viewport.with_active(false);
    }
    let options = eframe::NativeOptions {
        viewport: viewport
            .with_title("the kitchen")
            .with_inner_size([1400.0, 860.0])
            .with_min_inner_size([800.0, 480.0])
            // Draw under a transparent title bar so it takes the app's dark
            // colors instead of the light system one; app.rs paints it.
            .with_fullsize_content_view(true)
            .with_titlebar_shown(false)
            .with_title_shown(false)
            .with_icon(eframe::icon_data::from_png_bytes(include_bytes!("../../../assets/icon-256.png")).unwrap_or_default()),
        // No default macOS menu: its ⌘H (Hide) and ⌘Q items would swallow
        // those chords before the kitchen sees them. ⌘Q is a keybinding (keybindings/app.rs).
        event_loop_builder: Some(Box::new(move |builder| {
            use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
            builder.with_default_menu(false);
            if hidden {
                builder.with_activation_policy(ActivationPolicy::Accessory).with_activate_ignoring_other_apps(false);
            }
        })),
        // A hidden kitchen keeps its own egui state: the shared file holds
        // the live window's position, which would put this one on screen.
        persist_window: !hidden,
        persistence_path: hidden.then(|| kitchen_proto::state_dir().join("egui.ron")),
        ..Default::default()
    };
    eframe::run_native(
        "the kitchen",
        options,
        Box::new(move |cc| {
            theme::install(&cc.egui_ctx);
            let db = kitchen_core::db::Db::open(&db_path)?;
            let settings_path = settings::Settings::path();
            let (settings, warnings) = settings::Settings::load(&settings_path);
            let engine = engine::Engine::with_settings(cc.egui_ctx.clone(), db, settings, settings_path)?;
            for w in warnings {
                engine.toast_err(w);
            }
            notify::install(&engine);
            // Before attach::install and the plugins: both read the keymap.
            keybindings::watch(&engine);
            attach::install();
            if let Err(e) = api::serve(engine.clone()) {
                engine.toast_err(format!("API socket: {e:#}"));
            }
            engine.set_plugins(plugins::PluginHost::start(&engine, vec![kitchen_proto::state_dir().join("plugins")]));
            viewer::highlight::warm(); // after the plugins added their grammars
            startup(&engine);
            Ok(Box::new(app::KitchenApp::new(engine)))
        }),
    )
}

/// Background setup on launch: relink local skills, refresh every devbox
/// (pull dotfiles, relink skills, update kitchenctl, start its relay).
fn startup(engine: &Arc<engine::Engine>) {
    engine.spawn("local setup", |e| {
        let warnings = kitchen_core::bootstrap::bootstrap_host(&kitchen_core::host::Host::Local, &e.settings().bootstrap_options())?;
        for w in warnings {
            e.toast_err(format!("local setup: {w}"));
        }
        Ok(())
    });
    engine.watch_agents();
    engine.start_tab_mirror();
    for ws in engine.workspaces() {
        // (local workspaces are not bootstrapped at start)
        engine.keep_spares_warm(&ws.row.id);
        if !ws.host().is_local() {
            let id = ws.row.id.clone();
            engine.spawn("devbox setup", move |e| e.bootstrap_workspace(&id));
        }
    }
}
