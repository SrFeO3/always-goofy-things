//! Runtime safety policy, changeable with `/config` while the app runs.
//!
//! The policy is eight capability masks (file, fs_delete, net, data, kb,
//! python, git, bash). It is never read from or written to `config.toml`;
//! startup values come from the CLI or the environment.

use std::sync::RwLock;

use crate::grant::Mask;
use crate::startup::Config;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Policy {
    pub(crate) file: Mask,
    pub(crate) fs_delete: Mask,
    pub(crate) net: Mask,
    pub(crate) data: Mask,
    pub(crate) kb: Mask,
    pub(crate) python: Mask,
    pub(crate) git: Mask,
    pub(crate) bash: Mask,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            file: crate::grant::FILE_DEFAULT,
            fs_delete: crate::grant::FS_DELETE_DEFAULT,
            net: crate::grant::NET_DEFAULT,
            data: crate::grant::DATA_DEFAULT,
            kb: crate::grant::KB_DEFAULT,
            python: crate::grant::PYTHON_DEFAULT,
            git: crate::grant::GIT_DEFAULT,
            bash: crate::grant::BASH_DEFAULT,
        }
    }
}

impl Policy {
    /// Startup policy from the resolved CLI/environment values.
    pub(crate) fn from_config(config: &Config) -> Self {
        Self {
            file: config.grant_file,
            fs_delete: config.grant_fs_delete,
            net: config.grant_net,
            data: config.grant_data,
            kb: config.grant_kb,
            python: config.grant_python,
            git: config.grant_git,
            bash: config.grant_bash,
        }
    }
}

static POLICY: RwLock<Option<Policy>> = RwLock::new(None);

pub(crate) fn init(policy: Policy) {
    *POLICY.write().expect("runtime policy lock poisoned") = Some(policy);
}

pub(crate) fn get() -> Policy {
    POLICY
        .read()
        .expect("runtime policy lock poisoned")
        .as_ref()
        .copied()
        .unwrap_or_default()
}

pub(crate) fn update(change: impl FnOnce(&mut Policy)) {
    let mut guard = POLICY.write().expect("runtime policy lock poisoned");
    change(guard.get_or_insert_with(Policy::default));
}

#[cfg(test)]
#[path = "tests/runtime_test.rs"]
mod tests;
