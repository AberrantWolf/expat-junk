//! Local OCR via `libtesseract`'s C API, loaded dynamically at runtime.
//!
//! Used to recover source text from regions that have no PDF text layer (images
//! and scanned PDFs) when using a text-only translation API (Google/DeepL/Kagi).
//!
//! Calling `TessBaseAPISetImage` directly with packed 24-bit RGB avoids both
//! Leptonica/bindgen build-time dependencies and per-region process spawning:
//! each worker thread keeps its initialized `TessBaseAPI` handle warm across
//! batch translations (e.g. 100+ regions).

use std::cell::RefCell;
use std::ffi::{CStr, CString, OsString, c_char, c_int, c_uchar};
use std::path::PathBuf;
use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow, bail};

/// Default source DPI passed to `TessBaseAPISetSourceResolution` when feeding
/// raw RGB buffers so Tesseract doesn't fall back to 70 DPI with stderr noise.
const DEFAULT_OCR_DPI: c_int = 300;

#[repr(C)]
struct TessBaseAPI {
    _private: [u8; 0],
}

type CreateFn = unsafe extern "C" fn() -> *mut TessBaseAPI;
type DeleteFn = unsafe extern "C" fn(*mut TessBaseAPI);
type Init3Fn = unsafe extern "C" fn(*mut TessBaseAPI, *const c_char, *const c_char) -> c_int;
type SetImageFn =
    unsafe extern "C" fn(*mut TessBaseAPI, *const c_uchar, c_int, c_int, c_int, c_int);
type SetSourceResolutionFn = unsafe extern "C" fn(*mut TessBaseAPI, c_int);
type GetUtf8TextFn = unsafe extern "C" fn(*mut TessBaseAPI) -> *mut c_char;
type DeleteTextFn = unsafe extern "C" fn(*const c_char);
type ClearFn = unsafe extern "C" fn(*mut TessBaseAPI);

struct TesseractLib {
    /// Kept alive for the lifetime of the process (stored in a `OnceLock` static)
    /// so resolved function pointers and thread-local handles never outlive the
    /// loaded shared library.
    _library: libloading::Library,
    create: CreateFn,
    delete: DeleteFn,
    init3: Init3Fn,
    set_image: SetImageFn,
    set_source_resolution: Option<SetSourceResolutionFn>,
    get_utf8_text: GetUtf8TextFn,
    delete_text: DeleteTextFn,
    clear: Option<ClearFn>,
}

impl TesseractLib {
    fn open(candidate: &OsString) -> Result<Self> {
        // SAFETY: Opening a system shared library is inherently unsafe; we only
        // probe explicit user overrides or known `libtesseract` library paths.
        let library = unsafe { libloading::Library::new(candidate) }
            .with_context(|| format!("loading {}", candidate.to_string_lossy()))?;

        // SAFETY: Symbol names and C signatures match Tesseract's stable C API
        // (`tesseract/capi.h` in Tesseract 4.x and 5.x). Copying the raw function
        // pointers is sound because `_library` stays owned by this struct inside
        // a process-wide `OnceLock` that is never dropped.
        unsafe {
            let create = *library
                .get::<CreateFn>(b"TessBaseAPICreate\0")
                .context("resolving TessBaseAPICreate")?;
            let delete = *library
                .get::<DeleteFn>(b"TessBaseAPIDelete\0")
                .context("resolving TessBaseAPIDelete")?;
            let init3 = *library
                .get::<Init3Fn>(b"TessBaseAPIInit3\0")
                .context("resolving TessBaseAPIInit3")?;
            let set_image = *library
                .get::<SetImageFn>(b"TessBaseAPISetImage\0")
                .context("resolving TessBaseAPISetImage")?;
            let set_source_resolution = library
                .get::<SetSourceResolutionFn>(b"TessBaseAPISetSourceResolution\0")
                .ok()
                .map(|sym| *sym);
            let get_utf8_text = *library
                .get::<GetUtf8TextFn>(b"TessBaseAPIGetUTF8Text\0")
                .context("resolving TessBaseAPIGetUTF8Text")?;
            let delete_text = *library
                .get::<DeleteTextFn>(b"TessDeleteText\0")
                .context("resolving TessDeleteText")?;
            let clear = library
                .get::<ClearFn>(b"TessBaseAPIClear\0")
                .ok()
                .map(|sym| *sym);

            Ok(Self {
                _library: library,
                create,
                delete,
                init3,
                set_image,
                set_source_resolution,
                get_utf8_text,
                delete_text,
                clear,
            })
        }
    }
}

fn library_candidates() -> Vec<OsString> {
    if let Some(explicit) = std::env::var_os("EXPAT_JUNK_TESSERACT_LIB")
        && !explicit.is_empty()
    {
        return vec![explicit];
    }

    #[cfg(target_os = "macos")]
    {
        [
            "libtesseract.dylib",
            "libtesseract.5.dylib",
            "/opt/homebrew/lib/libtesseract.dylib",
            "/opt/homebrew/lib/libtesseract.5.dylib",
            "/usr/local/lib/libtesseract.dylib",
            "/usr/local/lib/libtesseract.5.dylib",
            "/opt/local/lib/libtesseract.dylib",
        ]
        .into_iter()
        .map(OsString::from)
        .collect()
    }

    #[cfg(windows)]
    {
        let dlls = [
            "libtesseract-5.dll",
            "tesseract55.dll",
            "tesseract54.dll",
            "tesseract53.dll",
            "tesseract52.dll",
            "tesseract51.dll",
            "tesseract50.dll",
            "tesseract41.dll",
            "tesseract.dll",
        ];
        let mut out: Vec<OsString> = dlls.into_iter().map(OsString::from).collect();
        for env_key in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(base) = std::env::var_os(env_key) {
                let dir = PathBuf::from(base).join("Tesseract-OCR");
                for dll in dlls {
                    out.push(dir.join(dll).into_os_string());
                }
            }
        }
        out
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    {
        ["libtesseract.so.5", "libtesseract.so.4", "libtesseract.so"]
            .into_iter()
            .map(OsString::from)
            .collect()
    }
}

fn fallback_tessdata_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(prefix) = std::env::var_os("TESSDATA_PREFIX")
        && !prefix.is_empty()
    {
        let path = PathBuf::from(prefix);
        let nested = path.join("tessdata");
        if nested.is_dir() {
            dirs.push(nested);
        }
        if path.is_dir() {
            dirs.push(path);
        }
    }

    #[cfg(target_os = "macos")]
    for p in [
        "/opt/homebrew/share/tessdata",
        "/usr/local/share/tessdata",
        "/opt/local/share/tessdata",
    ] {
        let path = PathBuf::from(p);
        if path.is_dir() {
            dirs.push(path);
        }
    }

    #[cfg(windows)]
    for env_key in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(base) = std::env::var_os(env_key) {
            let path = PathBuf::from(base).join("Tesseract-OCR").join("tessdata");
            if path.is_dir() {
                dirs.push(path);
            }
        }
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    for p in [
        "/usr/share/tesseract-ocr/5/tessdata",
        "/usr/share/tesseract-ocr/4.00/tessdata",
        "/usr/share/tessdata",
    ] {
        let path = PathBuf::from(p);
        if path.is_dir() {
            dirs.push(path);
        }
    }

    dirs
}

fn load_library() -> std::result::Result<TesseractLib, String> {
    let candidates = library_candidates();
    let mut last_err = None;
    for candidate in &candidates {
        match TesseractLib::open(candidate) {
            Ok(lib) => return Ok(lib),
            Err(e) => last_err = Some(e),
        }
    }
    let detail = last_err.map(|e| format!(" ({e:#})")).unwrap_or_default();
    Err(format!(
        "Tesseract shared library not found; install Tesseract (libtesseract + language data) \
         or set EXPAT_JUNK_TESSERACT_LIB{detail}"
    ))
}

static LIB: OnceLock<std::result::Result<TesseractLib, String>> = OnceLock::new();

fn library() -> Result<&'static TesseractLib> {
    match LIB.get_or_init(load_library) {
        Ok(lib) => Ok(lib),
        Err(msg) => bail!("{msg}"),
    }
}

/// Whether `libtesseract` could be loaded on this machine. Cached after the
/// first check so UI code can query it every frame cheaply.
pub fn is_available() -> bool {
    library().is_ok()
}

struct TessEngine {
    lib: &'static TesseractLib,
    handle: *mut TessBaseAPI,
    lang: String,
}

impl TessEngine {
    fn new(lib: &'static TesseractLib, lang: &str) -> Result<Self> {
        let c_lang = CString::new(lang).context("invalid OCR language code")?;
        // SAFETY: `lib.create` has no preconditions and returns a heap handle or null.
        let handle = unsafe { (lib.create)() };
        if handle.is_null() {
            bail!("TessBaseAPICreate returned null");
        }
        // Wrap immediately so `Drop` frees `handle` even if initialization fails.
        let engine = Self {
            lib,
            handle,
            lang: lang.to_owned(),
        };

        // First let Tesseract use its built-in default tessdata path / TESSDATA_PREFIX.
        // SAFETY: `engine.handle` is valid and `c_lang` is NUL-terminated.
        let rc = unsafe { (lib.init3)(engine.handle, std::ptr::null(), c_lang.as_ptr()) };
        if rc == 0 {
            return Ok(engine);
        }

        // Fall back to common platform tessdata directories (helpful on Windows
        // and macOS GUI launches that do not inherit shell environment variables).
        for dir in fallback_tessdata_dirs() {
            let Some(dir_str) = dir.to_str() else {
                continue;
            };
            let Ok(c_dir) = CString::new(dir_str) else {
                continue;
            };
            // SAFETY: `engine.handle` is valid and both C strings are NUL-terminated.
            if unsafe { (lib.init3)(engine.handle, c_dir.as_ptr(), c_lang.as_ptr()) } == 0 {
                return Ok(engine);
            }
        }

        bail!("starting Tesseract for '{lang}' (is its tessdata installed?)")
    }

    fn recognize_rgb(&mut self, rgb: &[u8], width: c_int, height: c_int) -> Result<String> {
        let bytes_per_line = width
            .checked_mul(3)
            .ok_or_else(|| anyhow!("OCR image width overflow"))?;
        let expected_len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(3))
            .ok_or_else(|| anyhow!("OCR image size overflow"))?;
        anyhow::ensure!(
            rgb.len() == expected_len,
            "OCR RGB buffer length mismatch: expected {expected_len}, got {}",
            rgb.len()
        );

        // SAFETY: `self.handle` is initialized, `rgb` has `height * bytes_per_line`
        // valid bytes (packed 24-bit RGB), and stays alive through recognition.
        unsafe {
            (self.lib.set_image)(self.handle, rgb.as_ptr(), width, height, 3, bytes_per_line);
            if let Some(set_res) = self.lib.set_source_resolution {
                set_res(self.handle, DEFAULT_OCR_DPI);
            }
        }

        // SAFETY: `self.handle` has a valid image set above. The returned pointer
        // is immediately owned by `TessText`, which frees it via `TessDeleteText`.
        let text_guard = TessText {
            lib: self.lib,
            ptr: unsafe { (self.lib.get_utf8_text)(self.handle) },
        };
        if text_guard.ptr.is_null() {
            bail!("running OCR: TessBaseAPIGetUTF8Text returned null");
        }
        // SAFETY: `text_guard.ptr` is non-null and NUL-terminated per Tesseract's C API.
        let text = unsafe { CStr::from_ptr(text_guard.ptr) }
            .to_string_lossy()
            .into_owned();

        if let Some(clear) = self.lib.clear {
            // Release per-page buffers between regions while keeping the traineddata
            // model loaded in `self.handle`.
            // SAFETY: `self.handle` is a valid initialized `TessBaseAPI` handle.
            unsafe { clear(self.handle) };
        }
        Ok(text)
    }
}

impl Drop for TessEngine {
    fn drop(&mut self) {
        // SAFETY: `self.handle` was allocated by `self.lib.create` and `self.lib`
        // lives for `'static` in `LIB`.
        unsafe {
            (self.lib.delete)(self.handle);
        }
    }
}

struct TessText<'a> {
    lib: &'a TesseractLib,
    ptr: *mut c_char,
}

impl Drop for TessText<'_> {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: `self.ptr` was allocated by `TessBaseAPIGetUTF8Text` from `self.lib`.
            unsafe {
                (self.lib.delete_text)(self.ptr);
            }
        }
    }
}

thread_local! {
    /// Per-worker cached Tesseract instance keyed by language code so batch
    /// translations reuse the loaded `.traineddata` model instead of reloading
    /// it from disk for every region.
    static ENGINE: RefCell<Option<TessEngine>> = const { RefCell::new(None) };
}

/// Recognize text in `image` for Tesseract language code `lang` (e.g. `eng`).
pub fn recognize(image: &image::RgbaImage, lang: &str) -> Result<String> {
    let lib = library()?;
    if image.width() == 0 || image.height() == 0 {
        return Ok(String::new());
    }
    let width = c_int::try_from(image.width()).context("OCR image width exceeds c_int")?;
    let height = c_int::try_from(image.height()).context("OCR image height exceeds c_int")?;
    let rgb = crate::document::rgba_to_white_rgb(image);

    ENGINE.with_borrow_mut(|slot| {
        let needs_init = slot.as_ref().is_none_or(|engine| engine.lang != lang);
        if needs_init {
            let fresh = TessEngine::new(lib, lang)?;
            *slot = Some(fresh);
        }
        slot.as_mut()
            .expect("initialized above")
            .recognize_rgb(&rgb, width, height)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render_transparent_english_sample() -> image::RgbaImage {
        // `TextRenderer::render` blends glyph RGB onto the background without
        // modifying the alpha channel, so render onto opaque white first and
        // turn glyph darkness into alpha over transparent black (`[0, 0, 0, 0]`).
        let mut image = crate::fonts::with_renderer(|renderer| {
            renderer
                .render(
                    "HELLO 123",
                    260,
                    72,
                    [255, 255, 255, 255],
                    [0, 0, 0, 255],
                    junk_libs_text::TextStyle {
                        size_px: Some(36.0),
                        padding_px: 10.0,
                        ..Default::default()
                    },
                )
                .image
        });
        for p in image.pixels_mut() {
            let coverage = 255 - p[0];
            *p = image::Rgba([0, 0, 0, coverage]);
        }
        image
    }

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

    #[test]
    fn recognizes_rendered_english_text_and_reuses_engine() {
        if !is_available() {
            assert!(
                std::env::var_os("EXPAT_JUNK_REQUIRE_OCR").is_none_or(|v| v.is_empty()),
                "EXPAT_JUNK_REQUIRE_OCR is set, but libtesseract failed to load: {:?}",
                library().err()
            );
            return;
        }

        let sample = render_transparent_english_sample();
        let first = recognize(&sample, "eng").unwrap();
        let second = recognize(&sample, "eng").unwrap();
        assert!(
            first.to_ascii_uppercase().contains("HELLO"),
            "unexpected OCR output: {first:?}"
        );
        assert!(
            first.contains("123"),
            "expected digits in OCR output: {first:?}"
        );
        assert_eq!(first, second);

        // Empty crops return empty text without crashing.
        assert_eq!(recognize(&image::RgbaImage::new(0, 0), "eng").unwrap(), "");

        // Missing language fails cleanly without breaking the cached engine.
        assert!(recognize(&sample, "definitely_missing_tess_lang").is_err());
        assert_eq!(recognize(&sample, "eng").unwrap(), first);
    }
}
