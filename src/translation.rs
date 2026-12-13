//! GUI-independent translation results and presentation settings.

use crate::translate::TranslationResult;

/// How a region's source text was obtained — shown as a badge so the user knows
/// what is being sent to translate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SourceMethod {
    /// Pulled from the PDF text layer (`char_boxes`).
    TextLayer,
    /// Recognized locally with Tesseract (no text layer).
    Ocr,
    /// No text available; only the image was sent (the vision model reads it).
    ImageOnly,
}

/// Horizontal alignment for the overlaid translation text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum Justify {
    #[default]
    Left,
    Center,
    Right,
}

/// 90° rotation for the overlaid text. English documents use both conventions:
/// `Cw` (reads top-to-bottom, head tilted right) is the margin/spine/label norm
/// and the default when rotating; `Ccw` (reads bottom-to-top, head tilted left)
/// is the chart axis-label norm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum Rotate {
    #[default]
    None,
    /// Clockwise — text reads top-to-bottom.
    Cw,
    /// Counter-clockwise — text reads bottom-to-top.
    Ccw,
}

impl Rotate {
    /// Whether the text is turned on its side (so the render buffer's width and
    /// height are swapped before it's rotated back to fill the region).
    pub fn is_sideways(self) -> bool {
        !matches!(self, Rotate::None)
    }
}

/// Per-region presentation overrides the user can tweak after translating. These
/// persist with the project and drive both the live preview and the export, so
/// what you set here is what gets baked into the output.
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct RegionStyle {
    /// User-edited replacement text. `None` means "use the machine translation"
    /// (and keeps tracking it if the region is re-translated).
    pub text: Option<String>,
    /// Render the text rotated 90° (for vertical/sideways layouts).
    pub rotate: Rotate,
    /// Background fill override (sRGB). `None` auto-samples the page around the
    /// region, matching the export's default background fill.
    pub background: Option<[u8; 3]>,
    pub justify: Justify,
    /// Render the text in bold (700 weight) instead of regular (400).
    #[serde(default)]
    pub bold: bool,
    /// Explicit font size in points. `None` auto-fits the largest size (up to the
    /// region height) that fits the box; `Some` sets the starting size, still
    /// shrunk to fit if the text would overflow.
    #[serde(default)]
    pub size_pt: Option<f32>,
}

/// A completed translation plus how its source text was obtained and any
/// user presentation overrides.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Translated {
    pub result: TranslationResult,
    pub method: SourceMethod,
    /// User tweaks to how the translation is rendered. `#[serde(default)]` keeps
    /// projects saved before styling existed loadable.
    #[serde(default)]
    pub style: RegionStyle,
    /// Provenance for detecting translations made with different settings.
    #[serde(default)]
    pub settings: Option<crate::config::Settings>,
}

impl Translated {
    /// Whether this result matches the current translation settings that actually
    /// affect how this region was produced.
    pub fn is_current(&self, settings: &crate::config::Settings) -> bool {
        // Preserve the behavior of legacy projects with unknown provenance.
        let Some(previous) = &self.settings else {
            return true;
        };
        if previous.backend != settings.backend || previous.target_lang != settings.target_lang {
            return false;
        }
        // Google Cloud Translation v2 ignores document context.
        let uses_context = !matches!(
            settings.backend,
            crate::config::Backend::TesseractText {
                api: crate::translate::TextApi::Google
            }
        );
        if uses_context && previous.context != settings.context {
            return false;
        }
        if self.method == SourceMethod::Ocr && previous.source_lang != settings.source_lang {
            return false;
        }
        if self.method == SourceMethod::TextLayer
            && previous.reading_direction != settings.reading_direction
        {
            return false;
        }
        true
    }

    /// The user's edit if present, else the machine translation.
    pub fn display_text(&self) -> &str {
        self.style
            .text
            .as_deref()
            .unwrap_or(&self.result.translation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Backend, Settings};
    use crate::translate::{TextApi, TranslationResult};

    fn translated(method: SourceMethod, settings: Settings) -> Translated {
        Translated {
            result: TranslationResult {
                source_text: "src".into(),
                translation: "dst".into(),
                alternatives: Vec::new(),
                explanation: None,
            },
            method,
            style: RegionStyle::default(),
            settings: Some(settings),
        }
    }

    #[test]
    fn is_current_ignores_settings_that_do_not_affect_the_translation() {
        let base = Settings::default();
        let vision = translated(SourceMethod::ImageOnly, base.clone());
        let mut changed = base.clone();
        changed.source_lang = "jpn".into();
        changed.reading_direction = junk_libs_platen::reading_order::Direction::RightToLeft;
        assert!(vision.is_current(&changed));

        changed.context = "Legal form".into();
        assert!(!vision.is_current(&changed));

        let google_settings = Settings {
            backend: Backend::TesseractText {
                api: TextApi::Google,
            },
            ..Settings::default()
        };
        let google_text = translated(SourceMethod::TextLayer, google_settings.clone());
        let mut google_changed = google_settings.clone();
        google_changed.context = "Ignored by Google v2".into();
        google_changed.source_lang = "jpn".into();
        assert!(google_text.is_current(&google_changed));

        google_changed.reading_direction =
            junk_libs_platen::reading_order::Direction::VerticalRightToLeft;
        assert!(!google_text.is_current(&google_changed));

        let ocr_region = translated(SourceMethod::Ocr, google_settings.clone());
        let mut ocr_changed = google_settings;
        ocr_changed.source_lang = "jpn".into();
        assert!(!ocr_region.is_current(&ocr_changed));
    }
}
