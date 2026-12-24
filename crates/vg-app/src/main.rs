//! The `vastgrid` binary: eframe/egui shell. Presentation and wiring only; no data logic.
//! Owned by WP6. `vastgrid [FILE] [--demo [ROWS] [COLS]]`.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
use vg_app::args::{parse_args, Parsed, USAGE};
use vg_app::settings::Settings;
use vg_app::{AppOptions, VastgridApp};

fn main() -> eframe::Result<()> {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(Parsed::Run(a)) => a,
        Ok(Parsed::Help) => {
            println!("{USAGE}");
            return Ok(());
        }
        Ok(Parsed::Version) => {
            println!("vastgrid {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Err(e) => {
            eprintln!("vastgrid: {e}");
            std::process::exit(2);
        }
    };
    let settings_path = Settings::default_path();
    let settings = settings_path
        .as_deref()
        .map(Settings::load)
        .unwrap_or_default();

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("vastgrid")
        .with_app_id("vastgrid")
        .with_min_inner_size([520.0, 360.0])
        .with_drag_and_drop(true)
        .with_maximized(settings.maximized);
    match settings.window {
        Some([x, y, w, h]) => {
            viewport = viewport.with_inner_size([w, h]).with_position([x, y]);
        }
        None => viewport = viewport.with_inner_size([1280.0, 800.0]),
    }
    let options = eframe::NativeOptions {
        viewport,
        vsync: true,
        ..Default::default()
    };
    eframe::run_native(
        "vastgrid",
        options,
        Box::new(move |cc| {
            vg_app::fonts::spawn_fallback_loader(&cc.egui_ctx);
            let mut app = VastgridApp::new(AppOptions {
                args,
                settings,
                settings_path,
            });
            // The platform clipboard carries the HTML table flavour; without one (headless) the
            // app keeps egui's text-only clipboard.
            if let Some(clip) = vg_app::clipboard::ArboardClipboard::new() {
                app.set_clipboard(Box::new(clip));
            }
            // macOS: the menu bar lives at the top of the screen (a no-op elsewhere).
            app.install_native_menu(&cc.egui_ctx);
            Ok(Box::new(app))
        }),
    )
}
