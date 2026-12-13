//! User settings and credentials.
//!
//! Settings live in settings.json; credentials live separately in secrets.json.
//! EXPAT_JUNK_API_KEY overrides the selected provider's saved credential.

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::translate::TextApi;

/// Which backend the user has selected.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Backend {
    GeminiVision { model: String },
    TesseractText { api: TextApi },
}

impl Default for Backend {
    fn default() -> Self {
        Backend::GeminiVision {
            model: "gemini-3.5-flash-lite".to_string(),
        }
    }
}

impl Backend {
    /// Identifier for the API credential this backend needs (the secrets key).
    pub fn secret_id(&self) -> &'static str {
        match self {
            Backend::GeminiVision { .. } => "gemini",
            Backend::TesseractText { api } => match api {
                TextApi::Google => "google",
                TextApi::DeepL => "deepl",
                TextApi::Kagi => "kagi",
            },
        }
    }

    /// Human-readable provider name for the settings UI.
    pub fn provider_label(&self) -> &'static str {
        match self {
            Backend::GeminiVision { .. } => "Gemini (vision)",
            Backend::TesseractText { api } => match api {
                TextApi::Google => "Google Translate",
                TextApi::DeepL => "DeepL",
                TextApi::Kagi => "Kagi",
            },
        }
    }
}

/// A language offered in the source/target pickers. `ocr` is the Tesseract code
/// the OCR source path expects; `iso` is the ISO-639 code translation APIs (e.g.
/// Google) expect as the target — the two differ for many languages (Japanese is
/// `jpn` vs `ja`), which is why both are kept.
pub struct Language {
    pub name: &'static str,
    pub ocr: &'static str,
    pub iso: &'static str,
}

/// Curated list of languages with installable Tesseract data, for the pickers.
pub const LANGUAGES: &[Language] = &[
    Language {
        name: "English",
        ocr: "eng",
        iso: "en",
    },
    Language {
        name: "Japanese",
        ocr: "jpn",
        iso: "ja",
    },
    Language {
        name: "Chinese (Simplified)",
        ocr: "chi_sim",
        iso: "zh-CN",
    },
    Language {
        name: "Chinese (Traditional)",
        ocr: "chi_tra",
        iso: "zh-TW",
    },
    Language {
        name: "Korean",
        ocr: "kor",
        iso: "ko",
    },
    Language {
        name: "French",
        ocr: "fra",
        iso: "fr",
    },
    Language {
        name: "German",
        ocr: "deu",
        iso: "de",
    },
    Language {
        name: "Spanish",
        ocr: "spa",
        iso: "es",
    },
    Language {
        name: "Italian",
        ocr: "ita",
        iso: "it",
    },
    Language {
        name: "Portuguese",
        ocr: "por",
        iso: "pt",
    },
    Language {
        name: "Russian",
        ocr: "rus",
        iso: "ru",
    },
    Language {
        name: "Dutch",
        ocr: "nld",
        iso: "nl",
    },
    Language {
        name: "Arabic",
        ocr: "ara",
        iso: "ar",
    },
    Language {
        name: "Hindi",
        ocr: "hin",
        iso: "hi",
    },
    Language {
        name: "Vietnamese",
        ocr: "vie",
        iso: "vi",
    },
    Language {
        name: "Thai",
        ocr: "tha",
        iso: "th",
    },
];

impl Language {
    /// Display name for an OCR (Tesseract) code, falling back to the raw code so
    /// a custom value set outside the picker still shows something sensible.
    pub fn name_for_ocr(code: &str) -> &str {
        LANGUAGES
            .iter()
            .find(|l| l.ocr == code)
            .map_or(code, |l| l.name)
    }

    /// Display name for an ISO target code, falling back to the raw code.
    pub fn name_for_iso(code: &str) -> &str {
        LANGUAGES
            .iter()
            .find(|l| l.iso == code)
            .map_or(code, |l| l.name)
    }
}

/// Persisted, non-secret settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    pub backend: Backend,
    pub target_lang: String,
    /// Optional per-document context / terminology sent to Gemini and DeepL.
    /// Omitted from `settings.json` when empty; retained for `.expj` provenance.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub context: String,
    /// OCR source language as a Tesseract code (e.g. `eng`, `jpn`, `deu`). Only
    /// used for the OCR fallback on pages with no text layer; the matching
    /// tessdata must be installed. Vision/text-layer paths don't need it.
    pub source_lang: String,
    #[serde(default)]
    pub reading_direction: junk_libs_platen::reading_order::Direction,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            backend: Backend::default(),
            target_lang: "en".to_string(),
            context: String::new(),
            source_lang: "eng".to_string(),
            reading_direction: Default::default(),
        }
    }
}

impl Settings {
    fn config_path() -> Option<std::path::PathBuf> {
        directories::ProjectDirs::from("", "", "expat-junk")
            .map(|d| d.config_dir().join("settings.json"))
    }

    /// Load settings from the platform config dir, returning defaults plus a
    /// warning if the file exists but cannot be read or parsed.
    pub fn load() -> (Self, Option<String>) {
        let Some(path) = Self::config_path() else {
            return (Self::default(), None);
        };
        Self::load_from(&path)
    }

    pub(crate) fn load_from(path: &std::path::Path) -> (Self, Option<String>) {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Self::default(), None),
            Err(e) => {
                return (
                    Self::default(),
                    Some(format!("Reading {}: {e}", path.display())),
                );
            }
        };
        match serde_json::from_slice(&bytes) {
            Ok(settings) => (settings, None),
            Err(e) => (
                Self::default(),
                Some(format!("Parsing {}: {e}", path.display())),
            ),
        }
    }

    /// Persist settings to the platform config dir.
    pub fn save(&self) -> Result<()> {
        let Some(path) = Self::config_path() else {
            anyhow::bail!("no config directory available");
        };
        self.save_to(&path)
    }

    pub(crate) fn save_to(&self, path: &std::path::Path) -> Result<()> {
        let json = serde_json::to_vec_pretty(self)?;
        crate::persistence::write(path, &json)?;
        Ok(())
    }
}

/// Fetch the API key for the active backend. The `EXPAT_JUNK_API_KEY` env var
/// overrides everything (handy for dev); otherwise it comes from the local
/// secrets store, set via the Settings window.
pub fn load_api_key(secrets: &crate::secrets::Secrets, backend: &Backend) -> Result<String> {
    load_api_key_with_env(
        secrets,
        backend,
        std::env::var("EXPAT_JUNK_API_KEY").ok().as_deref(),
    )
}

fn load_api_key_with_env(
    secrets: &crate::secrets::Secrets,
    backend: &Backend,
    env_override: Option<&str>,
) -> Result<String> {
    if let Some(trimmed) = env_override.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(trimmed.to_owned());
    }
    secrets
        .get(backend.secret_id())
        .map(str::to_owned)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "no API key set for {} — open Settings to add one",
                backend.provider_label()
            )
        })
}

impl Language {
    /// ISO-639 code matching an OCR (Tesseract) code, if known.
    pub fn iso_for_ocr(code: &str) -> Option<&'static str> {
        LANGUAGES.iter().find(|l| l.ocr == code).map(|l| l.iso)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_and_report_corrupt_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");

        let (defaults, warning) = Settings::load_from(&path);
        assert!(warning.is_none());
        assert_eq!(defaults, Settings::default());

        let custom = Settings {
            target_lang: "ja".into(),
            source_lang: "jpn".into(),
            ..Settings::default()
        };
        custom.save_to(&path).unwrap();
        // Empty context must not clutter settings.json.
        let saved_json = std::fs::read_to_string(&path).unwrap();
        assert!(!saved_json.contains("\"context\""));

        let (reloaded, warning) = Settings::load_from(&path);
        assert!(warning.is_none());
        assert_eq!(reloaded, custom);

        std::fs::write(&path, b"not json").unwrap();
        let (_, warning) = Settings::load_from(&path);
        assert!(warning.is_some());
    }

    #[test]
    fn load_api_key_trims_env_override_and_falls_back_when_blank() {
        let dir = tempfile::tempdir().unwrap();
        let (mut secrets, _) = crate::secrets::Secrets::load_from(dir.path().join("secrets.json"));
        let backend = Backend::TesseractText {
            api: TextApi::DeepL,
        };
        assert!(load_api_key_with_env(&secrets, &backend, None).is_err());

        secrets.set("deepl", "stored-key:fx".into()).unwrap();
        assert_eq!(
            load_api_key_with_env(&secrets, &backend, Some("   \n")).unwrap(),
            "stored-key:fx"
        );
        assert_eq!(
            load_api_key_with_env(&secrets, &backend, Some("  env-key:fx\n")).unwrap(),
            "env-key:fx"
        );
    }
}
