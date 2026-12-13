//! Local API-key storage.
//!
//! Keys live in a separate `secrets.json` in the config dir — not in
//! `settings.json`, not in git — with owner-only permissions on Unix. This is a
//! pragmatic local store; moving to the OS keychain (`keyring`) is a future
//! hardening. The `EXPAT_JUNK_API_KEY` env var still overrides stored keys (see
//! [`crate::config::load_api_key`]).

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context, Result};

#[derive(Default)]
pub struct Secrets {
    /// Keyed by provider id (`gemini`, `google`, `deepl`, `kagi`).
    keys: HashMap<String, String>,
    /// Explicit path override (used in tests; `None` resolves the platform config dir).
    path: Option<PathBuf>,
    /// Set when an existing `secrets.json` failed to read or parse on startup, so
    /// the first subsequent write backs it up instead of silently destroying keys.
    needs_backup_before_write: bool,
}

impl Secrets {
    fn default_path() -> Option<PathBuf> {
        directories::ProjectDirs::from("", "", "expat-junk")
            .map(|d| d.config_dir().join("secrets.json"))
    }

    fn resolved_path(&self) -> Option<PathBuf> {
        self.path.clone().or_else(Self::default_path)
    }

    /// Load secrets from the platform config dir. Missing files are normal;
    /// read/parse failures are returned as a warning string so the UI can report
    /// them instead of silently dropping stored keys.
    pub fn load() -> (Self, Option<String>) {
        let Some(path) = Self::default_path() else {
            return (Self::default(), None);
        };
        Self::load_from(path)
    }

    pub(crate) fn load_from(path: PathBuf) -> (Self, Option<String>) {
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return (
                    Self {
                        keys: HashMap::new(),
                        path: Some(path),
                        needs_backup_before_write: false,
                    },
                    None,
                );
            }
            Err(e) => {
                return (
                    Self {
                        keys: HashMap::new(),
                        path: Some(path.clone()),
                        needs_backup_before_write: true,
                    },
                    Some(format!("Reading {}: {e}", path.display())),
                );
            }
        };
        match serde_json::from_slice(&bytes) {
            Ok(keys) => (
                Self {
                    keys,
                    path: Some(path),
                    needs_backup_before_write: false,
                },
                None,
            ),
            Err(e) => (
                Self {
                    keys: HashMap::new(),
                    path: Some(path.clone()),
                    needs_backup_before_write: true,
                },
                Some(format!("Parsing {}: {e}", path.display())),
            ),
        }
    }

    /// The stored key for a provider, if any (empty strings count as unset).
    pub fn get(&self, provider: &str) -> Option<&str> {
        self.keys
            .get(provider)
            .map(String::as_str)
            .filter(|s| !s.is_empty())
    }

    /// Set (or, with an empty value, clear) a provider's key, and persist.
    pub fn set(&mut self, provider: &str, key: String) -> Result<()> {
        let path = self
            .resolved_path()
            .context("no config directory available")?;
        if self.needs_backup_before_write && path.exists() {
            let backup = next_backup_path(&path);
            // Rename works even when `path` has unreadable (e.g. 0000) file
            // permissions, since rename only needs write permission on the parent dir.
            std::fs::rename(&path, &backup).with_context(|| {
                format!("backing up {} to {}", path.display(), backup.display())
            })?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&backup, std::fs::Permissions::from_mode(0o600));
            }
            self.needs_backup_before_write = false;
        }

        let mut keys = self.keys.clone();
        let key = key.trim().to_owned();
        if key.is_empty() {
            keys.remove(provider);
        } else {
            keys.insert(provider.to_owned(), key);
        }
        let json = serde_json::to_vec_pretty(&keys)?;
        crate::persistence::write_private(&path, &json)?;
        self.keys = keys;
        Ok(())
    }

    /// Clear a provider's saved key and persist.
    pub fn clear(&mut self, provider: &str) -> Result<()> {
        self.set(provider, String::new())
    }
}

/// Pick the first unused backup filename (`secrets.json.bak`, `secrets.json.bak.1`, …)
/// so repeated corruption never clobbers an earlier backup.
fn next_backup_path(path: &std::path::Path) -> PathBuf {
    let base = path.with_extension("json.bak");
    if !base.exists() {
        return base;
    }
    for n in 1u32.. {
        let mut candidate = base.as_os_str().to_os_string();
        candidate.push(format!(".{n}"));
        let candidate = PathBuf::from(candidate);
        if !candidate.exists() {
            return candidate;
        }
    }
    base
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_set_and_clear_and_backs_up_corrupt_file_before_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secrets.json");

        let (mut secrets, warning) = Secrets::load_from(path.clone());
        assert!(warning.is_none());
        assert!(secrets.get("gemini").is_none());

        secrets.set("gemini", "  secret-key  ".into()).unwrap();
        assert_eq!(secrets.get("gemini"), Some("secret-key"));

        let (mut reloaded, warning) = Secrets::load_from(path.clone());
        assert!(warning.is_none());
        assert_eq!(reloaded.get("gemini"), Some("secret-key"));

        reloaded.clear("gemini").unwrap();
        assert!(reloaded.get("gemini").is_none());

        std::fs::write(&path, b"{\"deepl\": \"keep-me\", broken}").unwrap();
        let (mut broken, warning) = Secrets::load_from(path.clone());
        assert!(warning.is_some());
        broken.set("gemini", "new-key".into()).unwrap();
        let backup = path.with_extension("json.bak");
        assert_eq!(
            std::fs::read(&backup).unwrap(),
            b"{\"deepl\": \"keep-me\", broken}"
        );
        assert_eq!(broken.get("gemini"), Some("new-key"));

        // A second corruption must not clobber the existing `.bak` file.
        std::fs::write(&path, b"second-corrupt").unwrap();
        let (mut broken2, warning2) = Secrets::load_from(path.clone());
        assert!(warning2.is_some());
        broken2.set("gemini", "third-key".into()).unwrap();
        assert_eq!(
            std::fs::read(&backup).unwrap(),
            b"{\"deepl\": \"keep-me\", broken}"
        );
        let backup1 = dir.path().join("secrets.json.bak.1");
        assert_eq!(std::fs::read(&backup1).unwrap(), b"second-corrupt");

        // Even an unreadable (0000) secrets.json must back up via rename and recover cleanly.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let unreadable = dir.path().join("unreadable_secrets.json");
            std::fs::write(&unreadable, b"locked").unwrap();
            std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
            let (mut recovered, warning) = Secrets::load_from(unreadable.clone());
            assert!(warning.is_some());
            recovered.set("gemini", "fresh-key".into()).unwrap();
            assert_eq!(recovered.get("gemini"), Some("fresh-key"));
            let bak = unreadable.with_extension("json.bak");
            assert!(bak.exists());
            assert_eq!(std::fs::read(&bak).unwrap(), b"locked");
        }
    }
}
