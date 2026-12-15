//! Capability masks: `r` / `w` / `x` / `n` (read, write, execute, network
//! reach), each denied, asked, or automatic.
//!
//! A mask is a set of letters:
//!
//! ```text
//! -  deny (the capability is not available; the tool is hidden)
//! r  allow, but confirm every call
//! R  allow without confirmation (automatic)
//! ```
//!
//! Letters may be given in any order and `-` is ignored, so `rwx` and `rwx-`
//! are the same mask. Automatic implies allowed.

use std::fmt;
use std::str::FromStr;

/// Permission level of one capability.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Level {
    /// Not available at all.
    Deny,
    /// Available, but the user confirms every call.
    Ask,
    /// Available without confirmation.
    Auto,
}

/// Capability a call needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Class {
    Read = 0,
    Write = 1,
    Exec = 2,
    Network = 3,
}

impl Class {
    /// Every capability, in mask position order.
    pub(crate) const ALL: [Class; 4] = [Class::Read, Class::Write, Class::Exec, Class::Network];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Class::Read => "r",
            Class::Write => "w",
            Class::Exec => "x",
            Class::Network => "n",
        }
    }
}

/// One family's mask (`transport` of the four levels).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Mask {
    levels: [Level; 4],
}

impl Mask {
    pub(crate) const fn new(levels: [Level; 4]) -> Self {
        Self { levels }
    }

    pub(crate) fn state(self, class: Class) -> Level {
        self.levels[class as usize]
    }

    pub(crate) fn allows(self, class: Class) -> bool {
        self.state(class) != Level::Deny
    }

    /// Classes that run without confirmation.
    pub(crate) fn auto_classes(self) -> Vec<Class> {
        Class::ALL
            .into_iter()
            .filter(|class| self.state(*class) == Level::Auto)
            .collect()
    }

    /// Parse a mask: any subset of `r` `w` `x` `n`, each lowercase (confirm)
    /// or uppercase (automatic). Omitted letters and `-` are denied.
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        if text.is_empty() {
            return Err("mask is empty; use '-' to deny every position".to_string());
        }
        let mut levels = [Level::Deny; 4];
        for ch in text.chars() {
            let (index, level) = match ch {
                '-' => continue,
                'r' => (0, Level::Ask),
                'R' => (0, Level::Auto),
                'w' => (1, Level::Ask),
                'W' => (1, Level::Auto),
                'x' => (2, Level::Ask),
                'X' => (2, Level::Auto),
                'n' => (3, Level::Ask),
                'N' => (3, Level::Auto),
                other => {
                    return Err(format!(
                        "invalid mask character '{other}' (expected r, w, x, n or '-')"
                    ));
                }
            };
            if levels[index] != Level::Deny {
                return Err(format!(
                    "mask letter '{}' appears more than once",
                    ch.to_ascii_lowercase()
                ));
            }
            levels[index] = level;
        }
        Ok(Self { levels })
    }

    pub(crate) fn text(self) -> String {
        let render = |level: Level, lower: char| match level {
            Level::Deny => '-',
            Level::Ask => lower,
            Level::Auto => lower.to_ascii_uppercase(),
        };
        [
            render(self.levels[0], 'r'),
            render(self.levels[1], 'w'),
            render(self.levels[2], 'x'),
            render(self.levels[3], 'n'),
        ]
        .into_iter()
        .collect()
    }

    /// Whether any position is permitted.
    pub(crate) fn allows_any(self) -> bool {
        self.levels.iter().any(|level| *level != Level::Deny)
    }

    /// Rendering for grant listings: `(none)` when every position is denied.
    pub(crate) fn grant_text(self) -> String {
        if self.allows_any() {
            self.text()
        } else {
            "(none)".to_string()
        }
    }
}

impl fmt::Display for Mask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text())
    }
}

impl FromStr for Mask {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text)
    }
}

/// Default masks (CLI defaults).
pub(crate) const FILE_DEFAULT: Mask = Mask::new([Level::Ask, Level::Ask, Level::Ask, Level::Deny]);
pub(crate) const FS_DELETE_DEFAULT: Mask =
    Mask::new([Level::Deny, Level::Deny, Level::Deny, Level::Deny]);
pub(crate) const NET_DEFAULT: Mask = Mask::new([Level::Deny, Level::Deny, Level::Deny, Level::Ask]);
pub(crate) const DATA_DEFAULT: Mask =
    Mask::new([Level::Ask, Level::Deny, Level::Deny, Level::Deny]);
pub(crate) const KB_DEFAULT: Mask = Mask::new([Level::Ask, Level::Ask, Level::Deny, Level::Deny]);
pub(crate) const PYTHON_DEFAULT: Mask =
    Mask::new([Level::Ask, Level::Ask, Level::Ask, Level::Deny]);
pub(crate) const GIT_DEFAULT: Mask = Mask::new([Level::Ask, Level::Deny, Level::Deny, Level::Deny]);
pub(crate) const BASH_DEFAULT: Mask =
    Mask::new([Level::Deny, Level::Deny, Level::Deny, Level::Deny]);
pub(crate) const DEV_DEFAULT: Mask = Mask::new([Level::Deny, Level::Deny, Level::Ask, Level::Deny]);

/// Positions each grant reads. A mask that permits any other position is an
/// error.
fn allowed_classes(name: &str) -> Option<&'static [Class]> {
    match name {
        "file" | "python" => Some(&[Class::Read, Class::Write, Class::Exec]),
        "fs_delete" => Some(&[Class::Write]),
        "net" => Some(&[Class::Network]),
        "data" => Some(&[Class::Read]),
        "kb" | "git" => Some(&[Class::Read, Class::Write]),
        "bash" | "dev" => Some(&[Class::Exec]),
        _ => None,
    }
}

/// Reject letters a grant does not read.
pub(crate) fn validate_grant(name: &str, mask: Mask) -> Result<(), String> {
    let Some(allowed) = allowed_classes(name) else {
        return Err(format!("unknown grant '{name}'"));
    };
    for class in Class::ALL {
        if mask.allows(class) && !allowed.contains(&class) {
            let allowed = allowed
                .iter()
                .map(|class| format!("'{}'", class.label()))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(format!(
                "the '{name}' grant uses only {allowed}; '{}' is not allowed",
                class.label()
            ));
        }
    }
    Ok(())
}

/// Approval for a call that needs `classes`: deny wins, then ask, then auto.
pub(crate) fn decide(mask: Mask, classes: &[Class]) -> Level {
    if classes
        .iter()
        .any(|class| mask.state(*class) == Level::Deny)
    {
        return Level::Deny;
    }
    if classes
        .iter()
        .all(|class| mask.state(*class) == Level::Auto)
    {
        return Level::Auto;
    }
    Level::Ask
}

#[cfg(test)]
#[path = "tests/grant_test.rs"]
mod tests;
