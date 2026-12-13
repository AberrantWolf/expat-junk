//! Host adapter between the shared `junk-libs-egui-docview` widget and our
//! translation domain.
//!
//! The interactive page canvas (zoom/pan, draw/move/resize/delete regions) lives
//! in `junk-libs-egui-docview` as `DocView`, driven by the `PageModel` our
//! [`crate::document::Document`] implements. This module owns the per-region
//! rendered-patch cache and [`RegionOverlay`] that paints each translated
//! region's styled patch over the page.
//!
//! For PDF documents, patches rasterize at the exact same print resolution
//! ([`crate::export::vector_patch_geometry`]) used by `export_vector`, so line
//! wrapping and auto-fit sizing in the live preview match the exported PDF at
//! every zoom level (and zooming never invalidates cached patch textures).

use std::collections::HashMap;

use egui::Color32;
use image::Rgba;
use junk_libs_egui_docview::{OverlayCtx, RegionOverlay};

use crate::document::RegionId;
use crate::export::{render_region_patch, vector_patch_geometry};
use crate::translation::{Justify, Rotate, Translated};

/// Persistent GPU patch cache; shaping uses the same shared renderer as export.
#[derive(Default)]
pub struct TranslationOverlay {
    patches: HashMap<RegionId, CachedPatch>,
}

impl TranslationOverlay {
    /// Invalidate the patch cache (e.g. when a new document is opened).
    pub fn reset(&mut self) {
        self.patches.clear();
    }

    /// Borrow the overlay for one frame's render.
    pub fn frame<'a>(
        &'a mut self,
        results: &'a HashMap<RegionId, Translated>,
        show: bool,
        is_pdf: bool,
    ) -> TranslationFrame<'a> {
        TranslationFrame {
            results,
            show,
            is_pdf,
            patches: &mut self.patches,
        }
    }

    /// Drop cached patches whose regions no longer have a translation or are not
    /// on the active page, releasing their GPU texture memory without allocating.
    pub fn prune(
        &mut self,
        results: &HashMap<RegionId, Translated>,
        is_visible: impl Fn(RegionId) -> bool,
    ) {
        self.patches
            .retain(|id, _| results.contains_key(id) && is_visible(*id));
    }
}

struct CachedPatch {
    key: PatchKey,
    tex: egui::TextureHandle,
}

#[derive(Clone, PartialEq, Eq)]
struct PatchKey {
    text: String,
    rotate: Rotate,
    bg_override: Option<[u8; 3]>,
    justify: Justify,
    bold: bool,
    size_pt_bits: Option<u32>,
    pos_bits: (u32, u32),
    dims_px: (u32, u32),
    scale_bits: u32,
}

impl PatchKey {
    fn matches(
        &self,
        text: &str,
        t: &Translated,
        pos_bits: (u32, u32),
        dims_px: (u32, u32),
        scale_bits: u32,
    ) -> bool {
        self.text == text
            && self.rotate == t.style.rotate
            && self.bg_override == t.style.background
            && self.justify == t.style.justify
            && self.bold == t.style.bold
            && self.size_pt_bits == t.style.size_pt.map(f32::to_bits)
            && self.pos_bits == pos_bits
            && self.dims_px == dims_px
            && self.scale_bits == scale_bits
    }
}

/// One frame's borrow of [`TranslationOverlay`] + the current results, wired into
/// the widget as its [`RegionOverlay`].
pub struct TranslationFrame<'a> {
    results: &'a HashMap<RegionId, Translated>,
    show: bool,
    is_pdf: bool,
    patches: &'a mut HashMap<RegionId, CachedPatch>,
}

impl RegionOverlay for TranslationFrame<'_> {
    fn paint(&mut self, ctx: &OverlayCtx) -> bool {
        if !self.show || !ctx.painter().clip_rect().intersects(ctx.screen_rect()) {
            return false;
        }
        let id = ctx.id();
        let Some(t) = self.results.get(&id) else {
            return false;
        };
        let pr = ctx.page_rect();
        let (w_px, h_px, patch_scale) = if self.is_pdf {
            vector_patch_geometry(pr.w, pr.h)
        } else {
            let scale = ctx.bitmap_scale();
            (
                (pr.w * scale).round() as u32,
                (pr.h * scale).round() as u32,
                scale,
            )
        };
        if w_px == 0 || h_px == 0 {
            return false;
        }

        let text = t.display_text().trim();
        let pos_bits = (pr.x.to_bits(), pr.y.to_bits());
        let dims_px = (w_px, h_px);
        let scale_bits = patch_scale.to_bits();
        let cache_hit = self
            .patches
            .get(&id)
            .is_some_and(|c| c.key.matches(text, t, pos_bits, dims_px, scale_bits));

        if !cache_hit {
            // Only sample page pixels when rebuilding the patch on a cache miss.
            let bg = match t.style.background {
                Some([r, g, b]) => Rgba([r, g, b, 255]),
                None => {
                    let c = ctx.sample_background(pr);
                    Rgba([c[0], c[1], c[2], 255])
                }
            };
            let patch = render_region_patch(w_px, h_px, bg, t, patch_scale);
            let img = egui::ColorImage::from_rgba_unmultiplied(
                [patch.width() as usize, patch.height() as usize],
                patch.as_raw(),
            );
            let tex = ctx.egui_ctx().load_texture(
                format!("tr-{}", id.0),
                img,
                egui::TextureOptions::LINEAR,
            );
            let key = PatchKey {
                text: text.to_owned(),
                rotate: t.style.rotate,
                bg_override: t.style.background,
                justify: t.style.justify,
                bold: t.style.bold,
                size_pt_bits: t.style.size_pt.map(f32::to_bits),
                pos_bits,
                dims_px,
                scale_bits,
            };
            self.patches.insert(id, CachedPatch { key, tex });
        }

        if let Some(c) = self.patches.get(&id) {
            ctx.painter().image(
                c.tex.id(),
                ctx.screen_rect(),
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                Color32::WHITE,
            );
            true
        } else {
            false
        }
    }
}
