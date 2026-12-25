//! Checked strings: names, environment variable names and workspace paths.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

macro_rules! checked {
    ($(#[$doc:meta])* $name:ident, $pattern:literal, $check:expr, $what:literal) => {
        $(#[$doc])*
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema)]
        #[serde(try_from = "String")]
        pub struct $name(#[schemars(regex(pattern = $pattern))] String);

        impl TryFrom<String> for $name {
            type Error = String;
            fn try_from(text: String) -> Result<Self, String> {
                let check: fn(&str) -> bool = $check;
                if check(&text) { Ok(Self(text)) } else { Err(format!(concat!("{:?} is not ", $what), text)) }
            }
        }

        impl $name {
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

checked!(
    /// A name the author gave. Never derived from position, so unrelated
    /// edits don't change it.
    Id,
    r"^[a-z][a-z0-9_-]{0,62}$",
    |s| s.len() <= 63
        && s.starts_with(|c: char| c.is_ascii_lowercase())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-'),
    "a name: 1 to 63 of a-z, 0-9, '-' and '_', starting with a letter"
);

checked!(
    /// An environment variable's name.
    EnvName,
    r"^[A-Za-z_][A-Za-z0-9_]*$",
    |s| s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
    "an environment variable name"
);

checked!(
    /// A path below the workspace (or home) folder: forward slashes, with no
    /// empty, `.` or `..` segment, so equal paths are equal strings.
    RelPath,
    r"^(?!\.{1,2}(/|$))[^/\\\x00]+(/(?!\.{1,2}(/|$))[^/\\\x00]+)*$",
    |s| !s.contains(['\\', '\0']) && s.split('/').all(|part| !matches!(part, "" | "." | "..")),
    "a relative path without '.' or '..' segments"
);

impl RelPath {
    /// Whether one of the paths is the other, or holds it.
    pub fn overlaps(&self, other: &RelPath) -> bool {
        self.0
            .split('/')
            .zip(other.0.split('/'))
            .all(|(a, b)| a == b)
    }
}
