//! Atomic replacement for user work and private local data.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Stage beside the destination so replacement is atomic on the same filesystem.
/// Resolves symlinks so symlinked files (e.g. dotfile configs) stay symlinks,
/// preserves existing permissions when replacing a file on Unix, and respects the
/// process `umask` for newly created files.
pub fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    write_with_mode(path, bytes, false)
}

/// Atomic replacement for private local data (`secrets.json`, translation cache).
/// Enforces owner-only (`0600`) permissions on Unix before any sensitive bytes
/// are written, regardless of `umask` or prior destination permissions.
pub fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    write_with_mode(path, bytes, true)
}

fn resolve_target(path: &Path) -> PathBuf {
    if let Ok(resolved) = std::fs::canonicalize(path) {
        return resolved;
    }
    let mut current = path.to_path_buf();
    for _ in 0..32 {
        let Ok(link_target) = std::fs::read_link(&current) else {
            break;
        };
        current = if link_target.is_absolute() {
            link_target
        } else {
            current
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."))
                .join(link_target)
        };
        if let Ok(resolved) = std::fs::canonicalize(&current) {
            return resolved;
        }
    }
    current
}

/// Probe the process's effective default file mode (`0o666 & !umask`) once in
/// safe Rust without mutating the process-global `umask`.
#[cfg(unix)]
fn default_file_mode() -> u32 {
    static MODE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| {
        use std::os::unix::fs::PermissionsExt;
        let Ok(dir) = tempfile::tempdir() else {
            return 0o600;
        };
        let probe = dir.path().join("umask_probe");
        std::fs::File::create(&probe)
            .and_then(|f| f.metadata())
            .map(|m| m.permissions().mode() & 0o777)
            .unwrap_or(0o600)
    })
}

fn write_with_mode(path: &Path, bytes: &[u8], private: bool) -> Result<()> {
    let target = resolve_target(path);
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent).context("creating destination directory")?;

    #[cfg(not(unix))]
    let _ = private;

    #[cfg(unix)]
    let desired_perms = {
        use std::os::unix::fs::PermissionsExt;
        if private {
            std::fs::Permissions::from_mode(0o600)
        } else {
            std::fs::metadata(&target)
                .ok()
                .map(|m| m.permissions())
                .unwrap_or_else(|| std::fs::Permissions::from_mode(default_file_mode()))
        }
    };

    let mut staged = tempfile::NamedTempFile::new_in(parent).context("creating temporary file")?;
    #[cfg(unix)]
    staged
        .as_file()
        .set_permissions(desired_perms)
        .context("setting temporary file permissions")?;

    staged.write_all(bytes).context("writing temporary file")?;
    staged
        .as_file()
        .sync_all()
        .context("syncing temporary file")?;
    staged
        .persist(&target)
        .with_context(|| format!("replacing {}", target.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_private_enforces_owner_only_permissions_even_over_looser_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secrets.json");
        write(&path, b"public").unwrap();
        write_private(&path, b"secret").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"secret");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn write_respects_umask_and_preserves_existing_mode_and_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("exported.pdf");
        write(&path, b"v1").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                default_file_mode()
            );
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        }
        write(&path, b"v2").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"v2");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o640
            );

            let target_dir = dir.path().join("dotfiles");
            std::fs::create_dir_all(&target_dir).unwrap();
            let real_cfg = target_dir.join("settings.json");
            std::fs::write(&real_cfg, b"initial").unwrap();
            let link_cfg = dir.path().join("linked_settings.json");
            std::os::unix::fs::symlink(&real_cfg, &link_cfg).unwrap();

            write(&link_cfg, b"updated").unwrap();
            assert!(
                std::fs::symlink_metadata(&link_cfg)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(std::fs::read(&real_cfg).unwrap(), b"updated");

            // Multi-hop dangling symlink chain: link_a -> link_b -> nonexistent.json.
            let final_target = target_dir.join("new_target.json");
            let link_b = dir.path().join("link_b.json");
            let link_a = dir.path().join("link_a.json");
            std::os::unix::fs::symlink(&final_target, &link_b).unwrap();
            std::os::unix::fs::symlink(&link_b, &link_a).unwrap();

            write(&link_a, b"chained").unwrap();
            assert!(
                std::fs::symlink_metadata(&link_a)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert!(
                std::fs::symlink_metadata(&link_b)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(std::fs::read(&final_target).unwrap(), b"chained");
        }
    }
}
