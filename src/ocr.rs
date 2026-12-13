//! Local OCR via Tesseract, behind the `ocr` feature.
//!
//! Used to recover source text from regions that have no PDF text layer (images
//! and scanned PDFs) when using a text-only translation API (Google/DeepL/Kagi).
//! `leptess` links the system Tesseract + Leptonica C libraries at build time,
//! so this whole path is off by default; build with `--features ocr` (and have
//! the relevant tessdata installed).
//!
//! When the feature is off, [`recognize`] still exists but reports unavailability,
//! so callers can treat OCR as a best-effort step without `cfg` at every site.

#[cfg(feature = "ocr")]
thread_local! {
    /// Per-worker cached Tesseract instance keyed by language code so batch
    /// translations reuse the loaded `.traineddata` model instead of reloading
    /// it from disk for every region.
    static ENGINE: std::cell::RefCell<Option<(String, leptess::LepTess)>> =
        const { std::cell::RefCell::new(None) };
}

/// Recognize text in `image` for Tesseract language code `lang` (e.g. `eng`).
#[cfg(feature = "ocr")]
pub fn recognize(image: &image::RgbaImage, lang: &str) -> anyhow::Result<String> {
    use image::ImageEncoder as _;

    let rgb = crate::document::rgba_to_white_rgb(image);
    let mut bmp = Vec::new();
    image::codecs::bmp::BmpEncoder::new(&mut bmp)
        .write_image(
            &rgb,
            image.width(),
            image.height(),
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|e| anyhow::anyhow!("encoding region for OCR: {e}"))?;

    // Errors are formatted via Display rather than `?` so we don't depend on the
    // leptess error types being Send + Sync.
    ENGINE.with_borrow_mut(|slot| {
        let needs_init = slot
            .as_ref()
            .is_none_or(|(cached_lang, _)| cached_lang != lang);
        if needs_init {
            let tess = leptess::LepTess::new(None, lang).map_err(|e| {
                anyhow::anyhow!("starting Tesseract for '{lang}' (is its tessdata installed?): {e}")
            })?;
            *slot = Some((lang.to_owned(), tess));
        }
        let (_, tess) = slot.as_mut().expect("initialized above");
        tess.set_image_from_mem(&bmp)
            .map_err(|e| anyhow::anyhow!("loading region into Tesseract: {e}"))?;
        tess.get_utf8_text()
            .map_err(|e| anyhow::anyhow!("running OCR: {e}"))
    })
}

#[cfg(not(feature = "ocr"))]
pub fn recognize(_image: &image::RgbaImage, _lang: &str) -> anyhow::Result<String> {
    anyhow::bail!("OCR is not built in; rebuild with `--features ocr`")
}

/// Whether this build can OCR (the `ocr` feature is enabled). Lets the UI tell
/// the user what will happen to a region with no text layer.
pub const AVAILABLE: bool = cfg!(feature = "ocr");

#[cfg(test)]
mod tests {
    #[cfg(feature = "ocr")]
    use super::*;

    #[test]
    fn composites_transparent_pixels_over_white() {
        let mut img = image::RgbaImage::new(2, 1);
        img.put_pixel(0, 0, image::Rgba([0, 0, 0, 0]));
        img.put_pixel(1, 0, image::Rgba([10, 20, 30, 255]));
        assert_eq!(
            crate::document::rgba_to_white_rgb(&img),
            vec![255, 255, 255, 10, 20, 30]
        );
    }

    #[cfg(feature = "ocr")]
    #[test]
    fn recognizes_rendered_english_text_and_reuses_engine() {
        let raster = crate::fonts::with_renderer(|renderer| {
            renderer.render(
                "HELLO 123",
                260,
                72,
                [255, 255, 255, 0], // transparent background with black glyphs
                [0, 0, 0, 255],
                junk_libs_text::TextStyle {
                    size_px: Some(36.0),
                    padding_px: 10.0,
                    ..Default::default()
                },
            )
        });
        let first = recognize(&raster.image, "eng").unwrap();
        let second = recognize(&raster.image, "eng").unwrap();
        assert!(
            first.to_ascii_uppercase().contains("HELLO"),
            "unexpected OCR output: {first:?}"
        );
        assert_eq!(first, second);
    }
}
