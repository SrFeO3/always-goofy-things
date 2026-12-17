//! Application directory layout (config, data, state).
//!
//! Unix uses the XDG base directories; Windows uses Known Folders. Every
//! subsystem resolves its roots through this module.
//!
//! ```text
//! config: <config dir>/config.toml
//! state : <state dir>/{sessions,stats,archives,logs}/
//! data  : <data dir>/kb/
//! ```

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use etcetera::{BaseStrategy, choose_base_strategy};

/// Application directory name (identical on every platform).
pub(crate) const APP_DIR: &str = "always-goofy-things";

/// Test-only root override. Honoured only in debug builds.
const TEST_ROOT_ENV: &str = "AGT_TEST_ROOT";

/// Absolute roots for this process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Paths {
    pub(crate) config_dir: PathBuf,
    pub(crate) data_dir: PathBuf,
    pub(crate) state_dir: PathBuf,
}

impl Paths {
    /// Resolve the roots for the current user.
    pub(crate) fn resolve() -> Result<Self> {
        #[cfg(debug_assertions)]
        if let Some(root) = std::env::var_os(TEST_ROOT_ENV) {
            let root = PathBuf::from(root);
            return Ok(Self {
                config_dir: root.join("config"),
                data_dir: root.join("data"),
                state_dir: root.join("state"),
            });
        }

        let base = choose_base_strategy()
            .map_err(|e| anyhow!("[PATH_ERROR] cannot determine the home directory: {e}"))?;
        let config_dir = base.config_dir().join(APP_DIR);

        // Windows Known Folders has no state directory, and data/state all
        // belong in Local AppData; on Unix each XDG root is distinct.
        let (data_dir, state_dir) = if cfg!(windows) {
            let local = base.cache_dir().join(APP_DIR);
            (local.join("data"), local.join("state"))
        } else {
            (
                base.data_dir().join(APP_DIR),
                base.state_dir()
                    .unwrap_or_else(|| base.data_dir())
                    .join(APP_DIR),
            )
        };

        Ok(Self {
            config_dir,
            data_dir,
            state_dir,
        })
    }

    pub(crate) fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    pub(crate) fn sessions_dir(&self) -> PathBuf {
        self.state_dir.join("sessions")
    }

    pub(crate) fn stats_dir(&self) -> PathBuf {
        self.state_dir.join("stats")
    }

    pub(crate) fn archives_dir(&self) -> PathBuf {
        self.state_dir.join("archives")
    }

    pub(crate) fn logs_dir(&self) -> PathBuf {
        self.state_dir.join("logs")
    }

    #[cfg_attr(not(feature = "kb"), allow(dead_code))]
    pub(crate) fn kb_root(&self) -> PathBuf {
        self.data_dir.join("kb")
    }
}

/// Resolve the roots for the current user (see [`Paths::resolve`]).
pub(crate) fn get() -> Result<Paths> {
    Paths::resolve()
}

/// A location line for the startup banner.
pub(crate) fn describe_config_file(path: Option<&Path>) -> String {
    match path {
        Some(p) => p.display().to_string(),
        None => "(disabled)".to_string(),
    }
}

/// Create `dir` (and parents) with owner-only permissions on Unix.
pub(crate) fn ensure_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("Failed to create directory {}", dir.display()))?;
    #[cfg(unix)]
    set_mode(dir, 0o700)?;
    Ok(())
}

/// Create `file`'s parent directory with owner-only permissions.
pub(crate) fn ensure_parent(file: &Path) -> Result<()> {
    match file.parent() {
        Some(parent) => ensure_dir(parent),
        None => Ok(()),
    }
}

/// `chmod` on Unix; a no-op elsewhere (default ACLs are used on Windows).
#[cfg(unix)]
pub(crate) fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .with_context(|| format!("Failed to set permissions on {}", path.display()))
}

#[cfg(not(unix))]
pub(crate) fn set_mode(_path: &Path, _mode: u32) -> Result<()> {
    Ok(())
}

/// Open a state file for appending without following symlinks (`O_NOFOLLOW`).
pub(crate) fn open_append(path: &Path) -> Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts
        .open(path)
        .with_context(|| format!("Failed to open {}", path.display()))?;
    #[cfg(unix)]
    set_mode(path, 0o600)?;
    Ok(file)
}

/// Create/truncate a state file without following symlinks.
pub(crate) fn create_file(path: &Path) -> Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts
        .open(path)
        .with_context(|| format!("Failed to create {}", path.display()))?;
    #[cfg(unix)]
    set_mode(path, 0o600)?;
    Ok(file)
}

#[cfg(test)]
#[path = "tests/app_dirs_test.rs"]
mod app_dirs_test;
