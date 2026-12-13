//! Host adapter for the shared document model. Zoom renders run on one worker
//! at a time; rapid zooms replace the queued request instead of spawning threads.

use base64::Engine as _;
use sha2::{Digest, Sha256};
use std::ops::{Deref, DerefMut};
use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use junk_libs_egui_docview::PageModel;
pub use junk_libs_egui_docview::{Rect, RegionId};
pub use junk_libs_egui_pdfdoc::{PageSource, Region};

pub struct Document {
    inner: junk_libs_egui_pdfdoc::LazyDocument,
    source_fingerprint: String,
    /// White-composited copy of a translucent/transparent image source so live
    /// preview (`PageModel::page_bitmap` + `sample_background`) matches PDF export.
    opaque_image: Option<Arc<image::RgbaImage>>,
    /// Non-fatal notice from opening the file (e.g. multi-page TIFFs).
    open_warning: Option<String>,
}

impl Deref for Document {
    type Target = junk_libs_egui_pdfdoc::LazyDocument;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl DerefMut for Document {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

impl Document {
    pub fn open(path: &Path) -> Result<Self> {
        let bytes = Arc::new(std::fs::read(path)?);
        let source_fingerprint = fingerprint(&bytes);
        let is_pdf = is_pdf_bytes(&bytes)
            || path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("pdf"));
        let mut open_warning = None;
        let inner = if is_pdf {
            junk_libs_egui_pdfdoc::LazyDocument::from_pdf_bytes(bytes, Default::default())?
        } else {
            if is_multipage_tiff(&bytes) {
                open_warning = Some(
                    "Warning: this TIFF has multiple pages; only the first page is loaded. \
                     Convert to PDF to translate all pages."
                        .to_string(),
                );
            }
            // `junk-libs-egui-pdfdoc::LazyDocument` currently exposes no byte-slice
            // constructor for images, so non-PDF sources open by path here.
            junk_libs_egui_pdfdoc::LazyDocument::open(path)?
        };
        let opaque_image = match inner.source() {
            PageSource::Image(img) if img.pixels().any(|p| p[3] < 255) => {
                let mut flattened = (*img).clone();
                composite_over_white(&mut flattened);
                Some(Arc::new(flattened))
            }
            _ => None,
        };
        Ok(Self {
            inner,
            source_fingerprint,
            opaque_image,
            open_warning,
        })
    }

    pub fn snapshot(&self) -> Self {
        Self {
            inner: self.inner.snapshot(),
            source_fingerprint: self.source_fingerprint.clone(),
            opaque_image: self.opaque_image.clone(),
            open_warning: self.open_warning.clone(),
        }
    }

    pub fn source_fingerprint(&self) -> &str {
        &self.source_fingerprint
    }

    pub fn open_warning(&self) -> Option<&str> {
        self.open_warning.as_deref()
    }

    pub fn is_pdf(&self) -> bool {
        matches!(self.inner.source(), PageSource::Pdf(_))
    }

    pub fn pdf_bytes(&self) -> Option<Arc<Vec<u8>>> {
        match self.inner.source() {
            PageSource::Pdf(bytes) => Some(bytes),
            PageSource::Image(_) => None,
        }
    }

    pub fn poll_render(&mut self) -> Result<()> {
        self.inner.poll()
    }

    pub fn clamp_regions(&mut self) {
        for region in &mut self.inner.regions {
            if let Some(page) = self.inner.pages.get(region.page) {
                region.rect.w = region.rect.w.clamp(0.1, page.size.0);
                region.rect.h = region.rect.h.clamp(0.1, page.size.1);
                region.rect.x = region.rect.x.clamp(0.0, page.size.0 - region.rect.w);
                region.rect.y = region.rect.y.clamp(0.0, page.size.1 - region.rect.h);
            }
        }
    }
}

impl PageModel for Document {
    fn page_count(&self) -> usize {
        self.inner.page_count()
    }
    fn page_label(&self, page: usize) -> Option<&str> {
        self.inner.page_label(page)
    }
    fn page_size(&self, page: usize) -> Option<(f32, f32)> {
        self.inner.page_size(page)
    }
    fn page_bitmap(&self, page: usize) -> Option<&image::RgbaImage> {
        if page == 0
            && let Some(img) = self.opaque_image.as_deref()
        {
            return Some(img);
        }
        self.inner.page_bitmap(page)
    }
    fn rerender_page(&mut self, page: usize, scale: f32) {
        self.inner.rerender_page(page, scale);
    }
    fn regions_on(&self, page: usize) -> Vec<(RegionId, Rect)> {
        self.inner.regions_on(page)
    }
    fn add_region(&mut self, page: usize, rect: Rect) -> RegionId {
        self.inner.add_region(page, rect)
    }
    fn region_rect_mut(&mut self, id: RegionId) -> Option<&mut Rect> {
        self.inner.region_rect_mut(id)
    }
    fn remove_region(&mut self, id: RegionId) {
        self.inner.remove_region(id)
    }
}

/// Composite translucent/transparent pixels over opaque white paper in place so
/// background sampling, live preview, and RGB PDF export agree on transparent PNGs.
pub(crate) fn composite_over_white(img: &mut image::RgbaImage) {
    for p in img.pixels_mut() {
        let a = u16::from(p[3]);
        if a == 255 {
            continue;
        }
        let inv = 255 - a;
        p[0] = ((u16::from(p[0]) * a + 255 * inv + 127) / 255) as u8;
        p[1] = ((u16::from(p[1]) * a + 255 * inv + 127) / 255) as u8;
        p[2] = ((u16::from(p[2]) * a + 255 * inv + 127) / 255) as u8;
        p[3] = 255;
    }
}

/// Composite an RGBA image over opaque white into a packed 24-bit RGB buffer.
#[cfg(any(feature = "ocr", test))]
pub(crate) fn rgba_to_white_rgb(image: &image::RgbaImage) -> Vec<u8> {
    let mut rgb = Vec::with_capacity((image.width() * image.height() * 3) as usize);
    for p in image.pixels() {
        let a = u16::from(p[3]);
        let inv = 255 - a;
        rgb.push(((u16::from(p[0]) * a + 255 * inv + 127) / 255) as u8);
        rgb.push(((u16::from(p[1]) * a + 255 * inv + 127) / 255) as u8);
        rgb.push(((u16::from(p[2]) * a + 255 * inv + 127) / 255) as u8);
    }
    rgb
}

/// PDF 1.7 §7.5.2 allows `%PDF-` anywhere within the first 1024 bytes.
fn is_pdf_bytes(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(1024)];
    head.windows(5).any(|w| w == b"%PDF-")
}

/// Classic TIFF 6.0 multi-page check: returns true if the first IFD points to a
/// non-zero next IFD offset.
fn is_multipage_tiff(bytes: &[u8]) -> bool {
    if bytes.len() < 8 {
        return false;
    }
    let little = match &bytes[..4] {
        b"II\x2a\x00" => true,
        b"MM\x00\x2a" => false,
        _ => return false,
    };
    let read_u16 = |off: usize| -> Option<u16> {
        let slice: [u8; 2] = bytes.get(off..off + 2)?.try_into().ok()?;
        Some(if little {
            u16::from_le_bytes(slice)
        } else {
            u16::from_be_bytes(slice)
        })
    };
    let read_u32 = |off: usize| -> Option<u32> {
        let slice: [u8; 4] = bytes.get(off..off + 4)?.try_into().ok()?;
        Some(if little {
            u32::from_le_bytes(slice)
        } else {
            u32::from_be_bytes(slice)
        })
    };
    let Some(ifd0) = read_u32(4).map(|n| n as usize) else {
        return false;
    };
    let Some(entries) = read_u16(ifd0).map(usize::from) else {
        return false;
    };
    let Some(next_off) = entries
        .checked_mul(12)
        .and_then(|n| ifd0.checked_add(2).and_then(|base| base.checked_add(n)))
    else {
        return false;
    };
    read_u32(next_off).is_some_and(|next| next != 0)
}

fn fingerprint(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::dictionary;

    fn blank_pdf(width_pt: f32, height_pt: f32) -> Vec<u8> {
        let mut pdf = lopdf::Document::with_version("1.5");
        let pages_id = pdf.new_object_id();
        let page_id = pdf.add_object(lopdf::dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), width_pt.into(), height_pt.into()],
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
        let mut out = Vec::new();
        pdf.save_to(&mut out).unwrap();
        out
    }

    #[test]
    fn opens_extensionless_pdf_via_magic_header() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source_without_ext");
        std::fs::write(&path, blank_pdf(85.0, 113.0)).unwrap();
        let doc = Document::open(&path).unwrap();
        assert!(doc.is_pdf());
        assert_eq!(doc.pages.len(), 1);
    }

    #[test]
    fn transparent_png_preview_bitmap_is_composited_over_white() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("alpha.png");
        let img = image::RgbaImage::from_pixel(16, 16, image::Rgba([0, 0, 0, 0]));
        img.save(&path).unwrap();
        let doc = Document::open(&path).unwrap();
        assert_eq!(
            *doc.page_bitmap(0).unwrap().get_pixel(0, 0),
            image::Rgba([255, 255, 255, 255])
        );
    }

    #[test]
    fn detects_multipage_tiff_ifd_chain() {
        // Minimal little-endian TIFF header + 0-entry IFD0 pointing to IFD1 at offset 16.
        let mut multi = Vec::new();
        multi.extend_from_slice(b"II\x2a\x00");
        multi.extend_from_slice(&8u32.to_le_bytes()); // IFD0 offset
        multi.extend_from_slice(&0u16.to_le_bytes()); // 0 entries
        multi.extend_from_slice(&16u32.to_le_bytes()); // next IFD offset != 0
        assert!(is_multipage_tiff(&multi));

        let mut single = multi.clone();
        single[10..14].copy_from_slice(&0u32.to_le_bytes());
        assert!(!is_multipage_tiff(&single));
    }

    #[test]
    fn async_zoom_keeps_only_latest_requested_render() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.pdf");
        std::fs::write(&path, blank_pdf(85.0, 113.0)).unwrap();
        let mut doc = Document::open(&path).unwrap();
        PageModel::rerender_page(&mut doc, 0, 1.0);
        PageModel::rerender_page(&mut doc, 0, 3.0);
        PageModel::rerender_page(&mut doc, 0, 4.0);
        assert_eq!(doc.resident_pages(), 0);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while doc.is_rendering() {
            doc.poll_render().unwrap();
            assert!(std::time::Instant::now() < deadline, "render timed out");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let scale = doc.bitmap(0).unwrap().width() as f32 / doc.pages[0].size.0;
        assert!((scale - 4.0).abs() < 0.02);
    }
}
