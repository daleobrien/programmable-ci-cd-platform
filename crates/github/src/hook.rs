//! The webhook that GitHub sends word of things to.

use ring::hmac;
use serde_json::json;

use crate::{App, Result};

/// What GitHub says that it signed a webhook with.
pub struct Signature([u8; 32]);

impl Signature {
    /// From the header `X-Hub-Signature-256`.
    pub fn read(header: &str) -> Option<Self> {
        let hex = header.strip_prefix("sha256=")?;
        if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let mut bytes = [0; 32];
        for (n, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(hex.get(n * 2..n * 2 + 2)?, 16).ok()?;
        }
        Some(Self(bytes))
    }

    /// Whether it's of this body, as it came. How long that takes says nothing
    /// about the secret.
    pub fn is_of(&self, body: &[u8], secret: &str) -> bool {
        let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
        hmac::verify(&key, body, &self.0).is_ok()
    }
}

impl App {
    /// Sets where the webhook goes, and what it's signed with.
    pub fn set_hook(&self, url: &str, secret: &str) -> Result<()> {
        let hook = json!({
            "url": url, "content_type": "json", "secret": secret, "insecure_ssl": "0",
        });
        let patch = self.server.patch("/app/hook/config", &self.proof()?, &hook);
        patch.map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// From GitHub's documentation.
    #[test]
    fn a_signature_is_checked_as_github_says() {
        let secret = "It's a Secret to Everybody";
        let hex = "757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17";
        let good = Signature::read(&format!("sha256={hex}")).unwrap();
        assert!(good.is_of(b"Hello, World!", secret));
        assert!(!good.is_of(b"Hello, World", secret));
        assert!(!good.is_of(b"Hello, World!", ""));
        let short = format!("sha256={}", &hex[1..]);
        let signed = format!("sha256=+{}", &hex[1..]);
        for bad in ["", hex, &short, &signed, "sha1=00", "sha256=é"] {
            assert!(Signature::read(bad).is_none(), "{bad}");
        }
    }
}
