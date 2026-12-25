//! The canonical form of a document, and its digest.

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::model::Pipeline;

/// The document as RFC 8785 canonical JSON: no spaces, keys sorted by UTF-16
/// code unit. [`crate::validate`] refuses the numbers that would need more.
pub fn canonical(pipeline: &Pipeline) -> String {
    let value = serde_json::to_value(pipeline).expect("the IR has only string keys");
    let mut out = String::new();
    write(&value, &mut out);
    out
}

/// `sha256:` and the hash of the canonical form.
pub fn digest(pipeline: &Pipeline) -> String {
    let hash = Sha256::digest(canonical(pipeline));
    let hex: String = hash.iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256:{hex}")
}

fn write(value: &Value, out: &mut String) {
    match value {
        Value::Array(items) => {
            out.push('[');
            for (n, item) in items.iter().enumerate() {
                if n > 0 {
                    out.push(',');
                }
                write(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut entries: Vec<_> = map.iter().collect();
            entries.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
            out.push('{');
            for (n, (key, item)) in entries.into_iter().enumerate() {
                if n > 0 {
                    out.push(',');
                }
                out.push_str(&Value::from(key.as_str()).to_string());
                out.push(':');
                write(item, out);
            }
            out.push('}');
        }
        plain => out.push_str(&plain.to_string()),
    }
}
