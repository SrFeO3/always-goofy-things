//! Capability masks: `r` / `w` / `x`, each denied, asked, or automatic.
//!
//! A mask is three characters:
//!
//! ```text
//! -  deny (the capability is not available; the tool is hidden)
//! r  allow, but confirm every call
//! R  allow without confirmation (automatic)
//! ```
//!
//! `rwx` are the capabilities, in that order. Automatic implies allowed.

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
}

impl Class {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Class::Read => "r",
            Class::Write => "w",
            Class::Exec => "x",
        }
    }
}

/// One family's mask (`transport` of the three levels).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Mask {
    levels: [Level; 3],
}

impl Mask {
    pub(crate) const fn new(levels: [Level; 3]) -> Self {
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
        [Class::Read, Class::Write, Class::Exec]
            .into_iter()
            .filter(|class| self.state(*class) == Level::Auto)
            .collect()
    }

    /// Parse `-rwxRWX` (exactly three positions).
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        let chars: Vec<char> = text.chars().collect();
        if chars.len() != 3 {
            return Err(format!(
                "expected three characters (r/w/x), each '-', lowercase (confirm) or uppercase (automatic); got '{text}'"
            ));
        }
        let mut levels = [Level::Deny; 3];
        for (index, ch) in chars.iter().enumerate() {
            let level = match ch {
                '-' => Level::Deny,
                'r' if index == 0 => Level::Ask,
                'R' if index == 0 => Level::Auto,
                'w' if index == 1 => Level::Ask,
                'W' if index == 1 => Level::Auto,
                'x' if index == 2 => Level::Ask,
                'X' if index == 2 => Level::Auto,
                other => {
                    return Err(format!(
                        "invalid mask character '{other}' at position {} (expected r/w/x or '-')",
                        index + 1
                    ));
                }
            };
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
        ]
        .into_iter()
        .collect()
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
pub(crate) const FILE_DEFAULT: Mask = Mask::new([Level::Ask, Level::Ask, Level::Ask]);
pub(crate) const NET_DEFAULT: Mask = Mask::new([Level::Ask, Level::Deny, Level::Deny]);
pub(crate) const DATA_DEFAULT: Mask = Mask::new([Level::Ask, Level::Deny, Level::Deny]);
pub(crate) const KB_DEFAULT: Mask = Mask::new([Level::Ask, Level::Ask, Level::Deny]);
pub(crate) const PYTHON_DEFAULT: Mask = Mask::new([Level::Deny, Level::Ask, Level::Ask]);
pub(crate) const GIT_DEFAULT: Mask = Mask::new([Level::Ask, Level::Deny, Level::Deny]);
pub(crate) const BASH_DEFAULT: Mask = Mask::new([Level::Ask, Level::Ask, Level::Ask]);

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
