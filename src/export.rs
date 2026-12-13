//! Export: write a translated PDF.
//!
//! Two strategies, chosen by source type in [`export`]:
//! - **Vector-preserving** (`export_vector`, PDF sources): load the original
//!   from the in-memory PDF bytes with `lopdf` and overlay each translated
//!   region as an opaque image patch (background-matched fill + the translated
//!   text). The original page's vector text/graphics stay untouched — only the
//!   covered source regions become raster.
//! - **Full raster** (`export_raster`, image sources): composite transparent
//!   pixels over white, bake the cover boxes + text onto each page raster, and
//!   embed each page full-size directly via `lopdf`.
//!
//! Both use the shared Unicode shaping/raster engine with explicit Noto fallback
//! fonts, bidi layout, wrapping and auto-fit. Background matching is a flat fill,
//! so photo/textured backgrounds may show a faint seam.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use image::{Rgba, RgbaImage};
use lopdf::{Dictionary, Object, Stream};

use junk_libs_raster::{PixelRect, sample_background};

use crate::document::{Document, Rect, RegionId};
use crate::translation::{Justify, Rotate, Translated};

const POINTS_PER_INCH: f32 = 72.0;

/// Export to `out_path`. For PDF sources this **preserves the original vector
/// content** and overlays only the translated regions (so untranslated text
/// stays sharp and selectable); image sources fall back to a full-raster PDF.
pub fn export(
    doc: &Document,
    source_path: &Path,
    results: &HashMap<RegionId, Translated>,
    out_path: &Path,
) -> Result<()> {
    anyhow::ensure!(
        !same_file(source_path, out_path),
        "export destination must differ from the source document"
    );
    if doc.is_pdf() {
        export_vector(doc, source_path, results, out_path)
    } else {
        export_raster(doc, results, out_path)
    }
}

/// Overlay translated regions onto the original PDF, keeping its vector content.
/// Loads directly from the document's in-memory PDF bytes so export never
/// re-reads or races with the source file on disk.
fn export_vector(
    doc: &Document,
    source_path: &Path,
    results: &HashMap<RegionId, Translated>,
    out_path: &Path,
) -> Result<()> {
    let pdf_bytes = doc
        .pdf_bytes()
        .context("vector export requires a PDF source document")?;
    let mut pdf = lopdf::Document::load_mem(&pdf_bytes)
        .with_context(|| format!("loading source PDF {}", source_path.display()))?;
    if pdf.is_encrypted() {
        // Many official forms carry an owner password with an empty user password.
        // Decrypt in memory so newly added overlay streams are not corrupted.
        pdf.decrypt("")
            .context("source PDF is password-encrypted and cannot be modified for vector export")?;
    }
    let page_ids: Vec<lopdf::ObjectId> = pdf.get_pages().into_values().collect();
    anyhow::ensure!(
        page_ids.len() == doc.pages.len(),
        "source PDF page count mismatch between renderer and exporter"
    );

    let mut overlay_n = 0u32;
    for (page_index, _info) in doc.pages.iter().enumerate() {
        let Some(&page_id) = page_ids.get(page_index) else {
            continue;
        };
        if !doc
            .regions
            .iter()
            .any(|r| r.page == page_index && results.contains_key(&r.id))
        {
            continue;
        }
        let page = doc.render_page(page_index, 2.0)?;
        let geometry = PageGeometry::read(&pdf, page_id)?;
        let displayed = geometry.displayed_size();
        anyhow::ensure!(
            (displayed.0 - page.size.0).abs() < 0.1 && (displayed.1 - page.size.1).abs() < 0.1,
            "source PDF geometry is unsupported for vector export"
        );
        prepare_page(&mut pdf, page_id)?;
        let scale_x = page.bitmap.width() as f32 / page.size.0;
        let scale_y = page.bitmap.height() as f32 / page.size.1;

        let mut page_ops = String::new();
        for region in doc.regions.iter().filter(|r| r.page == page_index) {
            let Some(t) = results.get(&region.id) else {
                continue;
            };
            let px = PixelRect {
                x: (region.rect.x * scale_x).round() as i64,
                y: (region.rect.y * scale_y).round() as i64,
                w: (region.rect.w * scale_x).round() as i64,
                h: (region.rect.h * scale_y).round() as i64,
            };
            let bg = effective_bg(t, || sample_background(&page.bitmap, px));
            let (pw, ph, rgb) = render_patch(region.rect.w, region.rect.h, bg, t);

            let img_id = add_image_xobject(&mut pdf, pw, ph, rgb);
            overlay_n += 1;
            let mut name = format!("XjTr{overlay_n}");
            let resources = pdf.get_dictionary(page_id)?.get(b"Resources")?.as_dict()?;
            let xobjects = resources.get(b"XObject")?.as_dict()?;
            while xobjects.has(name.as_bytes()) {
                overlay_n += 1;
                name = format!("XjTr{overlay_n}");
            }
            pdf.add_xobject(page_id, name.clone().into_bytes(), img_id)
                .with_context(|| format!("adding overlay to page {page_index}"))?;

            let [a, b, c, d, e, f] = geometry.patch_matrix(region.rect);
            use std::fmt::Write as _;
            let _ = writeln!(
                page_ops,
                "q {a:.5} {b:.5} {c:.5} {d:.5} {e:.5} {f:.5} cm /{name} Do Q"
            );
        }
        if !page_ops.is_empty() {
            let mut stream = Stream::new(Dictionary::new(), page_ops.into_bytes());
            let _ = stream.compress();
            let stream_id = pdf.add_object(stream);
            let page_dict = pdf.get_object_mut(page_id)?.as_dict_mut()?;
            match page_dict.get_mut(b"Contents") {
                Ok(Object::Array(arr)) => arr.push(Object::Reference(stream_id)),
                _ => anyhow::bail!("expected prepared Contents array on page {page_index}"),
            }
        }
    }

    let mut bytes = Vec::new();
    pdf.save_to(&mut bytes)
        .context("serializing translated PDF")?;
    crate::persistence::write(out_path, &bytes)?;
    Ok(())
}

/// Compare two paths after resolving existing directories and symlinks, even when
/// one path (`out_path`) does not exist on disk yet.
pub(crate) fn same_file(a: &Path, b: &Path) -> bool {
    normalize_for_compare(a) == normalize_for_compare(b)
}

fn normalize_for_compare(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }
    if let Some(name) = path.file_name() {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        if let Ok(canonical_parent) = std::fs::canonicalize(parent) {
            return canonical_parent.join(name);
        }
    }
    path.to_path_buf()
}

/// Resolve the nearest page-tree property, including indirect values.
fn inherited(pdf: &lopdf::Document, mut id: lopdf::ObjectId, key: &[u8]) -> Result<Option<Object>> {
    let mut seen = std::collections::HashSet::new();
    loop {
        anyhow::ensure!(
            seen.insert(id) && seen.len() <= 128,
            "invalid PDF page tree"
        );
        let dict = pdf.get_dictionary(id)?;
        if let Ok(value) = dict.get(key) {
            return Ok(Some(pdf.dereference(value)?.1.clone()));
        }
        match dict.get(b"Parent") {
            Ok(parent) => id = parent.as_reference()?,
            Err(_) => return Ok(None),
        }
    }
}

struct PageGeometry {
    bounds: [f32; 4],
    rotation: i64,
}

impl PageGeometry {
    fn read(pdf: &lopdf::Document, id: lopdf::ObjectId) -> Result<Self> {
        let read_box = |key: &[u8]| -> Result<Option<[f32; 4]>> {
            inherited(pdf, id, key)?
                .map(|o| {
                    let array = o.as_array()?;
                    anyhow::ensure!(array.len() == 4, "invalid PDF page box");
                    let x0 = pdf.dereference(&array[0])?.1.as_float()?;
                    let y0 = pdf.dereference(&array[1])?.1.as_float()?;
                    let x1 = pdf.dereference(&array[2])?.1.as_float()?;
                    let y1 = pdf.dereference(&array[3])?.1.as_float()?;
                    // ISO 32000-1 §7.9.5 allows any two diagonally opposite corners.
                    Ok([x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1)])
                })
                .transpose()
        };
        let media = read_box(b"MediaBox")?.context("PDF page has no MediaBox")?;
        let crop = read_box(b"CropBox")?.unwrap_or(media);
        let bounds = [
            media[0].max(crop[0]),
            media[1].max(crop[1]),
            media[2].min(crop[2]),
            media[3].min(crop[3]),
        ];
        anyhow::ensure!(
            bounds.iter().all(|n| n.is_finite()) && bounds[2] > bounds[0] && bounds[3] > bounds[1],
            "invalid PDF page bounds"
        );
        let rotation = inherited(pdf, id, b"Rotate")?
            .map(|o| o.as_i64())
            .transpose()?
            .unwrap_or(0)
            .rem_euclid(360);
        anyhow::ensure!(rotation % 90 == 0, "unsupported PDF page rotation");
        // The current render engine does not model UserUnit in its page sizes.
        // Refuse rather than silently mis-size overlays in other PDF viewers.
        let unit = inherited(pdf, id, b"UserUnit")?
            .map(|o| o.as_float())
            .transpose()?
            .unwrap_or(1.0);
        anyhow::ensure!(
            (unit - 1.0).abs() < f32::EPSILON,
            "PDF UserUnit other than 1 is not supported for vector export"
        );
        Ok(Self { bounds, rotation })
    }

    fn displayed_size(&self) -> (f32, f32) {
        let [x0, y0, x1, y1] = self.bounds;
        if self.rotation == 90 || self.rotation == 270 {
            (y1 - y0, x1 - x0)
        } else {
            (x1 - x0, y1 - y0)
        }
    }

    fn patch_matrix(&self, rect: Rect) -> [f32; 6] {
        let [x0, y0, x1, y1] = self.bounds;
        let (width, height) = (x1 - x0, y1 - y0);
        let (x, y) = (rect.x, self.displayed_size().1 - rect.y - rect.h);
        let (w, h) = (rect.w, rect.h);
        match self.rotation {
            90 => [0.0, w, -h, 0.0, x0 + width - y, y0 + x],
            180 => [-w, 0.0, 0.0, -h, x0 + width - x, y0 + height - y],
            270 => [0.0, -w, h, 0.0, x0 + y, y0 + height - x],
            _ => [w, 0.0, 0.0, h, x0 + x, y0 + y],
        }
    }
}

/// Count graphics-state save/restore (`q` / `Q`) imbalance in a page's existing
/// content stream so `prepare_page` can push enough outer `q` guards and pop
/// every unclosed `q` (including clipping paths and CTMs) back to depth 0.
fn graphics_stack_guards(pdf: &lopdf::Document, id: lopdf::ObjectId) -> (usize, usize) {
    const MAX_PAGE_DECOMPRESS: usize = 32 * 1024 * 1024;
    let Ok(raw) = pdf.get_page_content_with_limit(id, MAX_PAGE_DECOMPRESS) else {
        return (1, 1);
    };
    let Ok(decoded) = lopdf::content::Content::decode(&raw) else {
        return (1, 1);
    };
    let mut depth = 0i64;
    let mut min_depth = 0i64;
    for op in &decoded.operations {
        match op.operator.as_str() {
            "q" => depth += 1,
            "Q" => {
                depth -= 1;
                min_depth = min_depth.min(depth);
            }
            _ => {}
        }
    }
    let prefix_qs = (1 - min_depth).clamp(1, 256) as usize;
    let suffix_qs = (prefix_qs as i64 + depth).clamp(1, 512) as usize;
    (prefix_qs, suffix_qs)
}

fn prepare_page(pdf: &mut lopdf::Document, id: lopdf::ObjectId) -> Result<()> {
    let mut resources = inherited(pdf, id, b"Resources")?
        .map(|o| o.as_dict().cloned())
        .transpose()?
        .unwrap_or_default();
    let xobjects = resources
        .get(b"XObject")
        .ok()
        .map(|o| -> Result<Dictionary> { Ok(pdf.dereference(o)?.1.as_dict()?.clone()) })
        .transpose()?
        .unwrap_or_default();
    resources.set("XObject", xobjects);
    let (prefix_qs, suffix_qs) = graphics_stack_guards(pdf, id);
    let prefix_ops = "q\n".repeat(prefix_qs).into_bytes();
    let mut suffix_ops = Vec::with_capacity(1 + suffix_qs * 2);
    suffix_ops.push(b'\n');
    for _ in 0..suffix_qs {
        suffix_ops.extend_from_slice(b"Q\n");
    }
    let existing = pdf.get_page_contents(id);
    let prefix = pdf.add_object(Stream::new(Dictionary::new(), prefix_ops));
    let suffix = pdf.add_object(Stream::new(Dictionary::new(), suffix_ops));
    let mut contents = vec![Object::Reference(prefix)];
    contents.extend(existing.into_iter().map(Object::Reference));
    contents.push(Object::Reference(suffix));
    let page = pdf.get_object_mut(id)?.as_dict_mut()?;
    page.set("Resources", resources);
    page.set("Contents", contents);
    Ok(())
}

/// The background fill for a region: the user's override if set, else the
/// auto-sampled page color (computed lazily, since sampling isn't free).
fn effective_bg(t: &Translated, sample: impl FnOnce() -> Rgba<u8>) -> Rgba<u8> {
    match t.style.background {
        Some([r, g, b]) => Rgba([r, g, b, 255]),
        None => sample(),
    }
}

/// Canonical print-resolution (`200 DPI`) pixel dimensions and `px_per_pt` scale
/// for vector PDF overlays. Shared with [`crate::viewer`] so PDF live preview
/// and vector export compute identical line breaks and auto-fit font sizes.
pub(crate) fn vector_patch_geometry(w_pts: f32, h_pts: f32) -> (u32, u32, f32) {
    const DPI: f32 = 200.0;
    let px_per_pt = (DPI / POINTS_PER_INCH)
        .min(junk_libs_platen::MAX_RENDER_DIMENSION as f32 / w_pts.max(h_pts).max(1.0));
    let pw = ((w_pts * px_per_pt).round() as u32).max(1);
    let ph = ((h_pts * px_per_pt).round() as u32).max(1);
    (pw, ph, px_per_pt)
}

/// Render a region's translated content (opaque background + styled text) to raw
/// RGB at print resolution. Returns `(width, height, rgb_bytes)`.
fn render_patch(w_pts: f32, h_pts: f32, bg: Rgba<u8>, t: &Translated) -> (u32, u32, Vec<u8>) {
    let (pw, ph, px_per_pt) = vector_patch_geometry(w_pts, h_pts);
    let patch = render_region_patch(pw, ph, bg, t, px_per_pt);
    let (width, height) = patch.dimensions();
    let rgb = image::DynamicImage::ImageRgba8(patch)
        .into_rgb8()
        .into_raw();
    (width, height, rgb)
}

/// Render a `w_px`×`h_px` opaque patch: a flat background fill plus the region's
/// styled translation (edited text, alignment, optional 90° rotation). This is
/// the single source of truth shared by both export paths and the live preview,
/// so what's previewed matches what's exported.
pub(crate) fn render_region_patch(
    w_px: u32,
    h_px: u32,
    bg: Rgba<u8>,
    t: &Translated,
    px_per_pt: f32,
) -> RgbaImage {
    // When rotating, lay the text out in a buffer with width/height swapped, then
    // rotate it back so it fills the region.
    let (bw, bh) = if t.style.rotate.is_sideways() {
        (h_px.max(1), w_px.max(1))
    } else {
        (w_px.max(1), h_px.max(1))
    };

    let lum = 0.299 * bg[0] as f32 + 0.587 * bg[1] as f32 + 0.114 * bg[2] as f32;
    let color = if lum > 140.0 {
        Rgba([0, 0, 0, 255])
    } else {
        Rgba([255, 255, 255, 255])
    };
    let patch = crate::fonts::with_renderer(|renderer| {
        renderer
            .render(
                t.display_text().trim(),
                bw,
                bh,
                bg.0,
                color.0,
                junk_libs_text::TextStyle {
                    alignment: match t.style.justify {
                        Justify::Left => junk_libs_text::Alignment::Left,
                        Justify::Center => junk_libs_text::Alignment::Center,
                        Justify::Right => junk_libs_text::Alignment::Right,
                    },
                    bold: t.style.bold,
                    size_px: t.style.size_pt.map(|s| s * px_per_pt),
                    padding_px: px_per_pt,
                },
            )
            .image
    });

    // `rotate90` is clockwise (text reads top-to-bottom), `rotate270` is
    // counter-clockwise (bottom-to-top). Both swap dims back to (w_px, h_px).
    match t.style.rotate {
        Rotate::None => patch,
        Rotate::Cw => image::imageops::rotate90(&patch),
        Rotate::Ccw => image::imageops::rotate270(&patch),
    }
}

/// Build a FlateDecode-compressed DeviceRGB image XObject and add it to `pdf`.
fn add_image_xobject(pdf: &mut lopdf::Document, w: u32, h: u32, rgb: Vec<u8>) -> lopdf::ObjectId {
    let mut dict = Dictionary::new();
    dict.set("Type", Object::Name(b"XObject".to_vec()));
    dict.set("Subtype", Object::Name(b"Image".to_vec()));
    dict.set("Width", Object::Integer(w as i64));
    dict.set("Height", Object::Integer(h as i64));
    dict.set("ColorSpace", Object::Name(b"DeviceRGB".to_vec()));
    dict.set("BitsPerComponent", Object::Integer(8));
    let mut stream = Stream::new(dict, rgb);
    let _ = stream.compress();
    pdf.add_object(stream)
}

/// Bake translations onto each page raster and write a full-raster multi-page PDF
/// directly via `lopdf` — used for image sources, which have no vector content.
fn export_raster(
    doc: &Document,
    results: &HashMap<RegionId, Translated>,
    out_path: &Path,
) -> Result<()> {
    let mut pdf = lopdf::Document::with_version("1.5");
    let pages_id = pdf.new_object_id();
    let mut kids = Vec::with_capacity(doc.pages.len());

    for page_index in 0..doc.pages.len() {
        let page = doc.render_page(page_index, 2.0)?;
        let mut img = page.bitmap;
        crate::document::composite_over_white(&mut img);
        let scale_x = img.width() as f32 / page.size.0;
        let scale_y = img.height() as f32 / page.size.1;

        for region in doc.regions.iter().filter(|r| r.page == page_index) {
            let Some(t) = results.get(&region.id) else {
                continue;
            };
            let rect = PixelRect {
                x: (region.rect.x * scale_x).round() as i64,
                y: (region.rect.y * scale_y).round() as i64,
                w: (region.rect.w * scale_x).round() as i64,
                h: (region.rect.h * scale_y).round() as i64,
            };
            bake_region(&mut img, rect, t, scale_x);
        }

        let (img_w, img_h) = img.dimensions();
        let rgb = image::DynamicImage::ImageRgba8(img).into_rgb8().into_raw();
        let img_id = add_image_xobject(&mut pdf, img_w, img_h, rgb);
        let ops = format!(
            "q {:.5} 0 0 {:.5} 0 0 cm /Im1 Do Q\n",
            page.size.0, page.size.1
        );
        let mut content = Stream::new(Dictionary::new(), ops.into_bytes());
        let _ = content.compress();
        let content_id = pdf.add_object(content);

        let mut xobjects = Dictionary::new();
        xobjects.set("Im1", Object::Reference(img_id));
        let mut resources = Dictionary::new();
        resources.set("XObject", Object::Dictionary(xobjects));
        let mut page_dict = Dictionary::new();
        page_dict.set("Type", Object::Name(b"Page".to_vec()));
        page_dict.set("Parent", Object::Reference(pages_id));
        page_dict.set(
            "MediaBox",
            Object::Array(vec![
                0.into(),
                0.into(),
                page.size.0.into(),
                page.size.1.into(),
            ]),
        );
        page_dict.set("Resources", Object::Dictionary(resources));
        page_dict.set("Contents", Object::Reference(content_id));
        kids.push(Object::Reference(pdf.add_object(page_dict)));
    }

    let mut pages_dict = Dictionary::new();
    pages_dict.set("Type", Object::Name(b"Pages".to_vec()));
    pages_dict.set("Count", Object::Integer(kids.len() as i64));
    pages_dict.set("Kids", Object::Array(kids));
    pdf.objects.insert(pages_id, Object::Dictionary(pages_dict));

    let mut catalog = Dictionary::new();
    catalog.set("Type", Object::Name(b"Catalog".to_vec()));
    catalog.set("Pages", Object::Reference(pages_id));
    let catalog_id = pdf.add_object(catalog);
    pdf.trailer.set("Root", Object::Reference(catalog_id));

    let mut bytes = Vec::new();
    pdf.save_to(&mut bytes)
        .context("serializing translated raster PDF")?;
    crate::persistence::write(out_path, &bytes)?;
    Ok(())
}

/// Render the region's styled translation patch and composite it (opaque) over
/// the source at `rect`.
fn bake_region(img: &mut RgbaImage, rect: PixelRect, t: &Translated, px_per_pt: f32) {
    if rect.w <= 0 || rect.h <= 0 {
        return;
    }
    let bg = effective_bg(t, || sample_background(img, rect));
    let patch = render_region_patch(rect.w as u32, rect.h as u32, bg, t, px_per_pt);
    image::imageops::replace(img, &patch, rect.x, rect.y);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::{Document, Rect};
    use crate::translate::TranslationResult;
    use crate::translation::{Justify, RegionStyle, Rotate, SourceMethod, Translated};
    use lopdf::dictionary;

    fn styled(translation: &str, style: RegionStyle) -> Translated {
        Translated {
            result: TranslationResult {
                source_text: "src".into(),
                translation: translation.into(),
                alternatives: Vec::new(),
                explanation: None,
            },
            method: SourceMethod::TextLayer,
            style,
            settings: None,
        }
    }

    #[test]
    fn shapes_bundled_scripts_and_wraps_cjk_onto_multiple_lines() {
        crate::fonts::with_renderer(|renderer| {
            let wrapped = renderer.render(
                "これは改行のない長い日本語の文章です",
                120,
                80,
                [255; 4],
                [0, 0, 0, 255],
                junk_libs_text::TextStyle {
                    size_px: Some(16.0),
                    ..Default::default()
                },
            );
            assert_eq!(wrapped.layout.missing_glyphs, 0);
            assert!(!wrapped.layout.overflow);
            assert!(
                wrapped.layout.lines > 1,
                "expected CJK text to wrap onto multiple lines, got {}",
                wrapped.layout.lines
            );

            for text in [
                "안녕하세요 세계",
                "مرحبا بالعالم",
                "שלום עולם",
                "नमस्ते दुनिया",
                "สวัสดีชาวโลก",
                "Tiếng Việt",
            ] {
                let output =
                    renderer.render(text, 120, 80, [255; 4], [0, 0, 0, 255], Default::default());
                assert_eq!(output.layout.missing_glyphs, 0, "{text}");
                assert!(!output.layout.overflow, "{text}");
            }
        });
    }

    #[test]
    fn vector_export_handles_inherited_geometry_resources_and_unbalanced_graphics_state() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("source.pdf");
        let out = dir.path().join("translated.pdf");
        for (rotation, stream_bytes) in [
            (
                0_i64,
                &b"BT /F1 10 Tf 30 50 Td (Original) Tj ET 2 0 0 2 10 20 cm\n"[..],
            ),
            // Stray excess Q operators followed by a CTM shift.
            (
                90,
                &b"BT /F1 10 Tf 30 50 Td (Original) Tj ET Q Q 2 0 0 2 80 90 cm\n"[..],
            ),
            // Unclosed q with an active 5x5 clipping path that would clip overlays
            // if not popped back to initial depth.
            (
                180,
                &b"BT /F1 10 Tf 30 50 Td (Original) Tj ET q 0 0 5 5 re W n q 3 0 0 3 0 0 cm\n"[..],
            ),
            (
                270,
                &b"BT /F1 10 Tf 30 50 Td (Original) Tj ET 2 0 0 2 10 20 cm\n"[..],
            ),
        ] {
            let mut pdf = lopdf::Document::with_version("1.5");
            let pages_id = pdf.new_object_id();
            let font_id = pdf.add_object(lopdf::dictionary! {
                "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica"
            });
            let resources = lopdf::dictionary! {"Font" => lopdf::dictionary! {"F1" => font_id}};
            let content = pdf.add_object(Stream::new(Dictionary::new(), stream_bytes.to_vec()));
            let page_id = pdf.add_object(
                lopdf::dictionary! {"Type" => "Page", "Parent" => pages_id, "Contents" => content},
            );
            let second_id = pdf.add_object(
                lopdf::dictionary! {"Type" => "Page", "Parent" => pages_id, "Contents" => content},
            );
            pdf.objects.insert(
                pages_id,
                lopdf::dictionary! {
                    "Type" => "Pages",
                    "Kids" => vec![page_id.into(), second_id.into()],
                    "Count" => 2,
                    "MediaBox" => vec![10.into(), 20.into(), 230.into(), 320.into()],
                    "CropBox" => vec![20.into(), 40.into(), 220.into(), 280.into()],
                    "Rotate" => rotation,
                    "Resources" => resources,
                }
                .into(),
            );
            let catalog =
                pdf.add_object(lopdf::dictionary! {"Type" => "Catalog", "Pages" => pages_id});
            pdf.trailer.set("Root", catalog);
            pdf.save(&src).unwrap();
            let original_bytes = std::fs::read(&src).unwrap();
            let mut doc = Document::open(&src).unwrap();
            let id = doc.add_region(
                0,
                Rect {
                    x: 15.0,
                    y: 25.0,
                    w: 65.0,
                    h: 35.0,
                },
            );
            let t = styled(
                "Hello",
                RegionStyle {
                    background: Some([250, 0, 0]),
                    ..Default::default()
                },
            );
            let results = HashMap::from([(id, t)]);
            assert!(export(&doc, &src, &results, &src).is_err());
            assert_eq!(std::fs::read(&src).unwrap(), original_bytes);
            export(&doc, &src, &results, &out).unwrap();
            let loaded = lopdf::Document::load(&out).unwrap();
            assert_eq!(loaded.get_pages().len(), 2);
            assert!(loaded.extract_text(&[1]).unwrap().contains("Original"));
            let rendered = junk_libs_platen::render_pdf(&out, 2.0).unwrap();
            let image = &rendered[0].image;
            let inside = image.get_pixel(150, 110);
            assert!(
                inside[0] > 200 && inside[1] < 40,
                "rotation {rotation}: {inside:?}"
            );
            assert!(image.get_pixel(10, 10)[1] > 200);
            assert!(rendered[1].image.get_pixel(150, 110)[1] > 200);
        }
    }

    #[test]
    fn same_file_resolves_relative_and_symlinked_parents_for_new_targets() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("doc.pdf");
        std::fs::write(&src, b"pdf").unwrap();
        let via_dot = dir.path().join(".").join("doc.pdf");
        assert!(same_file(&src, &via_dot));
        assert!(!same_file(&src, &dir.path().join("doc-translated.pdf")));
    }

    #[test]
    fn page_geometry_normalizes_inverted_mediabox_corners() {
        let mut pdf = lopdf::Document::with_version("1.5");
        let pages_id = pdf.new_object_id();
        let page_id = pdf.add_object(lopdf::dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 280.into(), 200.into(), 0.into()],
        });
        pdf.objects.insert(
            pages_id,
            lopdf::dictionary! {"Type" => "Pages", "Kids" => vec![page_id.into()], "Count" => 1}
                .into(),
        );
        let geometry = PageGeometry::read(&pdf, page_id).unwrap();
        assert_eq!(geometry.bounds, [0.0, 0.0, 200.0, 280.0]);
        assert_eq!(geometry.displayed_size(), (200.0, 280.0));
    }

    #[test]
    fn patch_honors_style_overrides() {
        let t = styled(
            "machine",
            RegionStyle {
                text: Some("EDITED".into()),
                background: Some([10, 20, 30]),
                justify: Justify::Right,
                rotate: Rotate::None,
                bold: true,
                size_pt: Some(12.0),
            },
        );
        assert_eq!(t.display_text(), "EDITED");
        let patch = render_region_patch(120, 40, Rgba([10, 20, 30, 255]), &t, 2.0);
        assert_eq!(patch.dimensions(), (120, 40));
        assert_eq!(*patch.get_pixel(0, 0), Rgba([10, 20, 30, 255]));

        for rotate in [Rotate::Cw, Rotate::Ccw] {
            let rotated = styled(
                "hello",
                RegionStyle {
                    rotate,
                    ..Default::default()
                },
            );
            let patch = render_region_patch(120, 40, Rgba([255, 255, 255, 255]), &rotated, 2.0);
            assert_eq!(patch.dimensions(), (120, 40));
        }
    }

    #[test]
    fn image_export_preserves_orientation_and_bakes_translations() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("marker.png");
        let out = dir.path().join("exported.pdf");
        let mut image = RgbaImage::from_pixel(595, 842, Rgba([255; 4]));
        for y in 0..84 {
            for x in 0..59 {
                image.put_pixel(x, y, Rgba([255, 0, 0, 255]));
            }
        }
        image.save(&src).unwrap();
        let mut doc = Document::open(&src).unwrap();
        let id = doc.add_region(
            0,
            Rect {
                x: 100.0,
                y: 100.0,
                w: 200.0,
                h: 50.0,
            },
        );
        let results = HashMap::from([(
            id,
            styled(
                "Translated",
                RegionStyle {
                    background: Some([0, 0, 250]),
                    ..Default::default()
                },
            ),
        )]);

        export(&doc, &src, &results, &out).unwrap();
        assert!(std::fs::read(&out).unwrap().starts_with(b"%PDF"));

        let rendered = junk_libs_platen::render_pdf(&out, 1.0).unwrap();
        let img = &rendered[0].image;
        let (rw, rh) = (img.width(), img.height());
        let top_left = img.get_pixel(rw / 20, rh / 20);
        let bottom_left = img.get_pixel(rw / 20, rh - rh / 20);

        assert!(
            top_left[0] > 150 && top_left[1] < 100,
            "top-left not red — export is vertically flipped: {top_left:?}"
        );
        assert!(
            !(bottom_left[0] > 150 && bottom_left[1] < 100),
            "bottom-left is red — export is vertically flipped: {bottom_left:?}"
        );
        let inside = img.get_pixel(110, 110);
        assert!(
            inside[2] > 180 && inside[0] < 80,
            "overlay missing: {inside:?}"
        );
    }

    #[test]
    fn transparent_png_composites_over_white_instead_of_black() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("transparent.png");
        let out = dir.path().join("transparent.pdf");
        // Fully transparent black pixels `[0, 0, 0, 0]` must sample as white paper.
        let image = RgbaImage::from_pixel(200, 100, Rgba([0, 0, 0, 0]));
        image.save(&src).unwrap();
        let mut doc = Document::open(&src).unwrap();
        let id = doc.add_region(
            0,
            Rect {
                x: 20.0,
                y: 20.0,
                w: 80.0,
                h: 30.0,
            },
        );
        let results = HashMap::from([(id, styled("Hi", RegionStyle::default()))]);
        export(&doc, &src, &results, &out).unwrap();
        let rendered = junk_libs_platen::render_pdf(&out, 1.0).unwrap();
        let corner = rendered[0].image.get_pixel(5, 5);
        assert!(
            corner[0] > 240 && corner[1] > 240 && corner[2] > 240,
            "transparent PNG exported as dark background: {corner:?}"
        );
    }

    #[test]
    fn vector_export_decrypts_owner_password_pdf() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("owner_locked.pdf");
        let out = dir.path().join("decrypted_out.pdf");

        let mut pdf = lopdf::Document::with_version("1.5");
        let pages_id = pdf.new_object_id();
        let font_id = pdf.add_object(lopdf::dictionary! {
            "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica"
        });
        let resources = lopdf::dictionary! {"Font" => lopdf::dictionary! {"F1" => font_id}};
        let content = pdf.add_object(Stream::new(
            Dictionary::new(),
            b"BT /F1 10 Tf 20 20 Td (Protected) Tj ET\n".to_vec(),
        ));
        let page_id = pdf.add_object(lopdf::dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
            "Resources" => resources,
            "Contents" => content,
        });
        pdf.objects.insert(
            pages_id,
            lopdf::dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }
            .into(),
        );
        let catalog = pdf.add_object(lopdf::dictionary! {"Type" => "Catalog", "Pages" => pages_id});
        pdf.trailer.set("Root", catalog);
        pdf.trailer.set(
            "ID",
            Object::Array(vec![
                Object::string_literal("0123456789abcdef"),
                Object::string_literal("0123456789abcdef"),
            ]),
        );
        let state = lopdf::encryption::EncryptionState::try_from(
            lopdf::encryption::EncryptionVersion::V1 {
                document: &pdf,
                owner_password: "owner",
                user_password: "",
                permissions: lopdf::encryption::Permissions::all(),
            },
        )
        .unwrap();
        pdf.encrypt(&state).unwrap();
        assert!(pdf.is_encrypted());
        pdf.save(&src).unwrap();

        let mut doc = Document::open(&src).unwrap();
        let id = doc.add_region(
            0,
            Rect {
                x: 20.0,
                y: 20.0,
                w: 80.0,
                h: 40.0,
            },
        );
        let results = HashMap::from([(
            id,
            styled(
                "Translated",
                RegionStyle {
                    background: Some([250, 0, 0]),
                    ..Default::default()
                },
            ),
        )]);
        export(&doc, &src, &results, &out).unwrap();
        let exported = lopdf::Document::load(&out).unwrap();
        assert!(!exported.is_encrypted());
        assert!(exported.extract_text(&[1]).unwrap().contains("Protected"));
    }

    #[test]
    fn page_geometry_resolves_indirect_mediabox_scalars() {
        let mut pdf = lopdf::Document::with_version("1.5");
        let pages_id = pdf.new_object_id();
        let x0 = pdf.add_object(Object::Integer(10));
        let y0 = pdf.add_object(Object::Real(20.5));
        let x1 = pdf.add_object(Object::Integer(210));
        let y1 = pdf.add_object(Object::Real(320.5));
        let page_id = pdf.add_object(lopdf::dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![x0.into(), y0.into(), x1.into(), y1.into()],
        });
        pdf.objects.insert(
            pages_id,
            lopdf::dictionary! {"Type" => "Pages", "Kids" => vec![page_id.into()], "Count" => 1}
                .into(),
        );
        let geometry = PageGeometry::read(&pdf, page_id).unwrap();
        assert_eq!(geometry.bounds, [10.0, 20.5, 210.0, 320.5]);
        assert_eq!(geometry.displayed_size(), (200.0, 300.0));
    }

    #[test]
    fn vector_export_combines_multiple_regions_into_one_overlay_stream() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("multi.pdf");
        let out = dir.path().join("multi_out.pdf");

        let mut pdf = lopdf::Document::with_version("1.5");
        let pages_id = pdf.new_object_id();
        let content = pdf.add_object(Stream::new(Dictionary::new(), Vec::new()));
        let page_id = pdf.add_object(lopdf::dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
            "Contents" => content,
        });
        pdf.objects.insert(
            pages_id,
            lopdf::dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }
            .into(),
        );
        let catalog = pdf.add_object(lopdf::dictionary! {"Type" => "Catalog", "Pages" => pages_id});
        pdf.trailer.set("Root", catalog);
        pdf.save(&src).unwrap();

        let mut doc = Document::open(&src).unwrap();
        let r1 = doc.add_region(
            0,
            Rect {
                x: 10.0,
                y: 10.0,
                w: 60.0,
                h: 40.0,
            },
        );
        let r2 = doc.add_region(
            0,
            Rect {
                x: 110.0,
                y: 110.0,
                w: 60.0,
                h: 40.0,
            },
        );
        let results = HashMap::from([
            (
                r1,
                styled(
                    "One",
                    RegionStyle {
                        background: Some([250, 0, 0]),
                        ..Default::default()
                    },
                ),
            ),
            (
                r2,
                styled(
                    "Two",
                    RegionStyle {
                        background: Some([0, 0, 250]),
                        ..Default::default()
                    },
                ),
            ),
        ]);
        export(&doc, &src, &results, &out).unwrap();

        let exported = lopdf::Document::load(&out).unwrap();
        let exported_page_id = *exported.get_pages().values().next().unwrap();
        // Contents should be [prefix, original, suffix, single_combined_overlay].
        assert_eq!(exported.get_page_contents(exported_page_id).len(), 4);

        let rendered = junk_libs_platen::render_pdf(&out, 1.0).unwrap();
        let img = &rendered[0].image;
        let p1 = img.get_pixel(15, 15);
        let p2 = img.get_pixel(115, 115);
        assert!(p1[0] > 200 && p1[2] < 40, "first region missing: {p1:?}");
        assert!(p2[2] > 200 && p2[0] < 40, "second region missing: {p2:?}");
    }

    #[test]
    fn user_password_encrypted_pdf_fails_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("user_locked.pdf");

        let mut pdf = lopdf::Document::with_version("1.5");
        let pages_id = pdf.new_object_id();
        let page_id = pdf.add_object(lopdf::dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
        });
        pdf.objects.insert(
            pages_id,
            lopdf::dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }
            .into(),
        );
        let catalog = pdf.add_object(lopdf::dictionary! {"Type" => "Catalog", "Pages" => pages_id});
        pdf.trailer.set("Root", catalog);
        pdf.trailer.set(
            "ID",
            Object::Array(vec![
                Object::string_literal("0123456789abcdef"),
                Object::string_literal("0123456789abcdef"),
            ]),
        );
        let state = lopdf::encryption::EncryptionState::try_from(
            lopdf::encryption::EncryptionVersion::V1 {
                document: &pdf,
                owner_password: "owner",
                user_password: "secret",
                permissions: lopdf::encryption::Permissions::all(),
            },
        )
        .unwrap();
        pdf.encrypt(&state).unwrap();
        pdf.save(&src).unwrap();

        // Both opening (renderer) and decrypting with an empty user password fail cleanly.
        let mut loaded = lopdf::Document::load(&src).unwrap();
        assert!(loaded.is_encrypted());
        assert!(loaded.decrypt("").is_err());
        if let Ok(doc) = Document::open(&src) {
            let out = dir.path().join("out.pdf");
            assert!(export(&doc, &src, &HashMap::new(), &out).is_err());
        }
    }
}
