use eframe::egui;
use std::path::PathBuf;
use std::process;
use std::sync::Arc;
use tangolens::app::{build_app_icon, run_proof_shots, CliArgs, TangoLensApp};

fn default_bookmarks_path() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .map(|base| base.join("TangoLens").join("bookmarks.json"))
}

#[cfg(windows)]
fn enable_per_monitor_dpi_v2() {
    #[link(name = "user32")]
    extern "system" {
        fn SetProcessDpiAwarenessContext(value: isize) -> isize;
    }
    const DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2: isize = -4;
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

#[cfg(not(windows))]
fn enable_per_monitor_dpi_v2() {}

fn main() -> eframe::Result<()> {
    enable_per_monitor_dpi_v2();
    let args = match CliArgs::from_env() {
        Ok(parsed) => parsed,
        Err(err) => {
            eprintln!("Error: {err}\n\n{}", CliArgs::usage());
            process::exit(2);
        }
    };

    if args.show_help {
        println!("{}", CliArgs::usage());
        return Ok(());
    }

    if let Some(out_dir) = args.proof_shots_dir {
        match run_proof_shots(args.scan_dir.as_deref(), &out_dir) {
            Ok(paths) => {
                for p in paths {
                    println!("Rendered proof screenshot: {}", p.display());
                }
                return Ok(());
            }
            Err(err) => {
                eprintln!("Proof rendering failed: {err}");
                process::exit(1);
            }
        }
    }

    let initial_scan = args.scan_dir;
    let bookmarks_path = default_bookmarks_path();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1360.0, 860.0])
            .with_min_inner_size([920.0, 600.0])
            .with_icon(Arc::new(build_app_icon())),
        ..Default::default()
    };

    eframe::run_native(
        "TangoLens — Portable Explorer & Disk Lens",
        options,
        Box::new(move |_cc| {
            let mut app = TangoLensApp::new(initial_scan);
            if let Some(path) = bookmarks_path {
                app = app.with_bookmarks_path(path);
            }
            Ok(Box::new(app))
        }),
    )
}
