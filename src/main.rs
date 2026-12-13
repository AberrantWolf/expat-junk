#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

// expat-junk: a desktop tool for translating PDFs and images region-by-region.
//
// Pipeline (see module docs for detail):
//   document  -> render page to a bitmap + extract per-character boxes
//   ui        -> user draws/resizes regions over the page on an egui canvas
//   translate -> each region's crop goes to a Translator (Gemini vision / OCR+text API)
//   export    -> bake translations back onto the original as an overlay PDF
//
// The GUI (egui) only owns the interactive editing surface. Rendering, OCR,
// API calls, and PDF generation are all backend modules with no egui dependency.

mod app;
mod cache;
mod config;
mod desktop;
mod document;
mod export;
mod fonts;
mod ocr;
mod persistence;
mod project;
mod secrets;
mod translate;
mod translation;
mod viewer;

#[cfg(windows)]
fn attach_parent_console() {
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    unsafe extern "system" {
        fn AttachConsole(dw_process_id: u32) -> i32;
    }
    // Best-effort: attaches to PowerShell/cmd.exe so `--help` / `--version`
    // print cleanly even under `windows_subsystem = "windows"`.
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

fn main() -> eframe::Result<()> {
    let open_requests = desktop::OpenRequests::default();
    match open_requests.startup_arguments(std::env::args_os().skip(1)) {
        desktop::StartupCommand::Run => {}
        desktop::StartupCommand::Help => {
            #[cfg(windows)]
            attach_parent_console();
            println!(
                "expat-junk {} — translate selected PDF and image regions in place\n\n\
                 Usage: expat-junk [OPTIONS] [FILE]\n\n\
                 Arguments:\n  \
                   [FILE]  PDF, image, or .expj project file to open\n\n\
                 Options:\n  \
                   -h, --help     Print help\n  \
                   -V, --version  Print version",
                env!("CARGO_PKG_VERSION")
            );
            return Ok(());
        }
        desktop::StartupCommand::Version => {
            #[cfg(windows)]
            attach_parent_console();
            println!("expat-junk {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        desktop::StartupCommand::Error(message) => {
            #[cfg(windows)]
            attach_parent_console();
            eprintln!("expat-junk: {message}");
            std::process::exit(2);
        }
    }

    #[cfg(target_os = "macos")]
    let _open_file_events = desktop::macos::OpenFileEvents::install(open_requests.clone());
    let mut viewport = egui::ViewportBuilder::default();
    if let Some(icon) = load_app_icon() {
        viewport = viewport.with_icon(icon);
    }
    let native_options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "expat-junk",
        native_options,
        Box::new(move |cc| Ok(Box::new(app::App::new(cc, open_requests)))),
    )
}

fn load_app_icon() -> Option<egui::IconData> {
    const ICON_PNG: &[u8] = include_bytes!("../assets/icon-256.png");
    let img = image::load_from_memory(ICON_PNG).ok()?.into_rgba8();
    let (width, height) = img.dimensions();
    Some(egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    })
}
