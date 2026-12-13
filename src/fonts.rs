//! Explicit Noto fonts for the UI and shared multilingual translation renderer.

use std::sync::{Arc, Mutex, OnceLock};

/// Bundled variable CJK face; the shaping engine selects the requested weight.
pub const NOTO_SANS_JP: &[u8] = include_bytes!("../assets/fonts/NotoSansJP.ttf");

pub const NOTO_SANS_KR: &[u8] = include_bytes!("../assets/fonts/NotoSansKR.ttf");

// Catch missing `git lfs pull` at compile time instead of silently embedding
// ~130-byte Git LFS pointer text files.
const _: () = assert!(
    NOTO_SANS_JP.len() > 1024 && NOTO_SANS_JP[0] != b'v',
    "assets/fonts/NotoSansJP.ttf looks like a Git LFS pointer; run `git lfs pull`"
);
const _: () = assert!(
    NOTO_SANS_KR.len() > 1024 && NOTO_SANS_KR[0] != b'v',
    "assets/fonts/NotoSansKR.ttf looks like a Git LFS pointer; run `git lfs pull`"
);

/// Process-wide renderer so background export threads share the loaded ~19 MB
/// font database instead of copying and re-parsing it on every export.
static RENDERER: OnceLock<Mutex<junk_libs_text::TextRenderer>> = OnceLock::new();

pub fn with_renderer<R>(f: impl FnOnce(&mut junk_libs_text::TextRenderer) -> R) -> R {
    let mutex = RENDERER.get_or_init(|| {
        Mutex::new(junk_libs_text::TextRenderer::with_fonts([
            NOTO_SANS_JP.to_vec(),
            NOTO_SANS_KR.to_vec(),
        ]))
    });
    let mut guard = mutex.lock().unwrap_or_else(|e| e.into_inner());
    f(&mut guard)
}

pub fn install(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    for (index, data) in junk_libs_text::BUNDLED_FONTS
        .iter()
        .copied()
        .chain([NOTO_SANS_JP, NOTO_SANS_KR])
        .enumerate()
    {
        let name = format!("noto-fallback-{index}");
        fonts
            .font_data
            .insert(name.clone(), Arc::new(egui::FontData::from_static(data)));
        // Register as fallback for both families so `ui.monospace` source/alt
        // previews can also display CJK, Arabic, Thai, and Devanagari text.
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            fonts.families.entry(family).or_default().push(name.clone());
        }
    }
    ctx.set_fonts(fonts);
}
