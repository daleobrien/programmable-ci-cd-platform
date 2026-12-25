//! Writing YAML that a person can read.

use std::fmt::Write as _;

pub enum Yaml {
    Text(String),
    Number(u64),
    /// Something written as it is, with a comment after it.
    Noted(&'static str, &'static str),
    Yes,
    List(Vec<Yaml>),
    Map(Vec<(String, Yaml)>),
}

impl From<&str> for Yaml {
    fn from(text: &str) -> Self {
        Yaml::Text(text.into())
    }
}

impl From<String> for Yaml {
    fn from(text: String) -> Self {
        Yaml::Text(text)
    }
}

/// A map, in the order given.
pub fn map<const N: usize>(entries: [(&str, Yaml); N]) -> Yaml {
    Yaml::Map(entries.map(|(k, v)| (k.to_string(), v)).into())
}

impl Yaml {
    /// The value as a whole document.
    pub fn document(&self) -> String {
        let mut out = String::new();
        self.block(0, &mut out);
        out
    }

    /// Writes the value on lines of its own.
    fn block(&self, indent: usize, out: &mut String) {
        match self {
            Yaml::Map(entries) => {
                for (key, value) in entries {
                    // Room between the parts of a workflow, and between jobs.
                    let roomy = indent == 0
                        || (indent == 2 && matches!(value, Yaml::Map(m) if m.len() > 3));
                    if roomy && !out.is_empty() && !out.ends_with("jobs:\n") {
                        out.push('\n');
                    }
                    let _ = write!(out, "{:indent$}{}:", "", scalar(key));
                    value.after_key(indent, out);
                }
            }
            Yaml::List(items) => {
                for item in items {
                    let _ = write!(out, "{:indent$}-", "");
                    let mut inner = String::new();
                    match item {
                        Yaml::Map(entries) if !entries.is_empty() => {
                            item.block(indent + 2, &mut inner);
                            let _ = write!(out, " {}", &inner[indent + 2..]);
                        }
                        _ => item.after_key(indent, out),
                    }
                }
            }
            _ => self.after_key(indent, out),
        }
    }

    fn after_key(&self, indent: usize, out: &mut String) {
        match self {
            Yaml::Map(entries) if entries.is_empty() => out.push_str(" {}\n"),
            Yaml::List(items) if items.is_empty() => out.push_str(" []\n"),
            Yaml::Map(_) | Yaml::List(_) => {
                out.push('\n');
                self.block(indent + 2, out);
            }
            Yaml::Number(n) => {
                let _ = writeln!(out, " {n}");
            }
            Yaml::Noted(value, note) => {
                let _ = writeln!(out, " {value} # {note}");
            }
            Yaml::Yes => out.push_str(" true\n"),
            Yaml::Text(text) => match lines(text) {
                Some((mark, lines)) => {
                    let _ = writeln!(out, " {mark}");
                    for line in lines {
                        if line.is_empty() {
                            out.push('\n');
                        } else {
                            let _ = writeln!(out, "{:1$}{line}", "", indent + 2);
                        }
                    }
                }
                None => {
                    let _ = writeln!(out, " {}", scalar(text));
                }
            },
        }
    }
}

/// The text as a literal block, if it has several lines and that would give
/// it back exactly.
fn lines(text: &str) -> Option<(&'static str, Vec<&str>)> {
    let (mark, body) = match text.strip_suffix('\n') {
        Some(body) => ("|", body),
        None => ("|-", text),
    };
    let exact = text.contains('\n')
        && !body.is_empty()
        && !body.starts_with([' ', '\n', '\t'])
        && !body.ends_with('\n')
        && body.lines().all(|l| !l.trim().is_empty() || l.is_empty())
        && !body.chars().any(|c| c != '\n' && c != '\t' && special(c));
    exact.then(|| (mark, body.split('\n').collect()))
}

/// Characters YAML won't take as they are.
fn special(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}' | '\u{feff}')
}

fn scalar(text: &str) -> String {
    // Words that some reader or other takes for something else.
    const WORDS: [&str; 9] = ["true", "false", "null", "yes", "no", "on", "off", "y", "n"];
    let plain = text.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || " _-./@+=".contains(c))
        && !text.ends_with(' ')
        && !WORDS.contains(&text.to_ascii_lowercase().as_str());
    // GitHub's own key, which it does read.
    if plain || text == "on" {
        return text.into();
    }
    if !text.chars().any(special) {
        return format!("'{}'", text.replace('\'', "''"));
    }
    let mut out = String::from("\"");
    for c in text.chars() {
        let _ = match c {
            '"' | '\\' => write!(out, "\\{c}"),
            '\n' => write!(out, "\\n"),
            c if special(c) => write!(out, "\\u{:04x}", c as u32),
            c => write!(out, "{c}"),
        };
    }
    out + "\""
}
