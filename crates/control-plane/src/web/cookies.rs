//! Cookies that hold something we have signed, for so long. Nothing about them
//! is kept here.

use std::time::SystemTime;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::hmac;

use crate::Result;

pub struct Kind {
    /// With this at the start, a browser takes it only from this host, and
    /// sends it only when encrypted.
    name: &'static str,
    seconds: u64,
}

pub const SIGNED_IN: &Kind = &Kind {
    name: "__Host-pipe",
    seconds: 12 * 3600,
};
/// While someone is at GitHub.
pub const STARTED: &Kind = &Kind {
    name: "__Host-pipe-started",
    seconds: 600,
};

fn key(secret: &str) -> hmac::Key {
    hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes())
}

fn now() -> u64 {
    let since = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    since.unwrap_or_default().as_secs()
}

/// The kind is signed too, so that one can't be used as the other.
fn signed(kind: &Kind, value: &str, until: u64) -> String {
    format!("{} {until} {value}", kind.name)
}

pub fn made(kind: &Kind, value: &str, secret: &str) -> Result<String> {
    if secret.is_empty() {
        return Err("there is nothing to sign cookies with".into());
    }
    Ok(set(
        kind,
        &content(kind, value, now() + kind.seconds, secret),
        kind.seconds,
    ))
}

fn content(kind: &Kind, value: &str, until: u64, secret: &str) -> String {
    let tag = hmac::sign(&key(secret), signed(kind, value, until).as_bytes());
    let coded = |bytes: &[u8]| URL_SAFE_NO_PAD.encode(bytes);
    format!(
        "{}.{until}.{}",
        coded(value.as_bytes()),
        coded(tag.as_ref())
    )
}

/// What a form of ours has in it, so that another site can't send one for
/// whoever is signed in. It is only good with their cookie.
pub fn token(cookies: &[String], secret: &str) -> Option<String> {
    let tag = hmac::sign(&key(secret), for_forms(cookies)?.as_bytes());
    Some(URL_SAFE_NO_PAD.encode(tag))
}

pub fn is_token(token: &str, cookies: &[String], secret: &str) -> bool {
    let (Some(text), Ok(tag)) = (for_forms(cookies), URL_SAFE_NO_PAD.decode(token)) else {
        return false;
    };
    hmac::verify(&key(secret), text.as_bytes(), &tag).is_ok()
}

fn for_forms(cookies: &[String]) -> Option<String> {
    Some(format!("form {}", found(cookies, SIGNED_IN)?))
}

fn found<'a>(cookies: &'a [String], kind: &Kind) -> Option<&'a str> {
    let mut ours = cookies.iter().filter_map(|cookie| cookie.split_once('='));
    ours.find(|(name, _)| *name == kind.name)
        .map(|(_, content)| content)
}

/// Has the browser drop one.
pub fn none(kind: &Kind) -> String {
    set(kind, "", 0)
}

fn set(kind: &Kind, content: &str, seconds: u64) -> String {
    let name = kind.name;
    format!("{name}={content}; Path=/; Max-Age={seconds}; Secure; HttpOnly; SameSite=Lax")
}

/// What is in one, if we signed it and it isn't too old.
pub fn read(cookies: &[String], kind: &Kind, secret: &str) -> Option<String> {
    let mut parts = found(cookies, kind)?.split('.');
    let (value, until, tag) = (parts.next()?, parts.next()?, parts.next()?);
    let decoded = |part: &str| URL_SAFE_NO_PAD.decode(part).ok();
    let value = String::from_utf8(decoded(value)?).ok()?;
    let until: u64 = until.parse().ok()?;
    let text = signed(kind, &value, until);
    let good =
        !secret.is_empty() && hmac::verify(&key(secret), text.as_bytes(), &decoded(tag)?).is_ok();
    (good && now() < until).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sent(cookie: &str) -> Vec<String> {
        vec!["other=1".into(), cookie.split(';').next().unwrap().into()]
    }

    #[test]
    fn only_what_we_signed_is_believed() {
        let cookie = made(SIGNED_IN, "5", "key").unwrap();
        assert_eq!(read(&sent(&cookie), SIGNED_IN, "key").as_deref(), Some("5"));
        assert_eq!(read(&sent(&cookie), SIGNED_IN, "another"), None);
        assert_eq!(read(&sent(&cookie), STARTED, "key"), None);
        // Under the other's name, it still isn't one.
        let renamed = cookie.replace(SIGNED_IN.name, STARTED.name);
        assert_eq!(read(&sent(&renamed), STARTED, "key"), None);
        // For someone else, or for longer.
        let mut parts = cookie.split('.');
        let (_, until, tag) = (parts.next(), parts.next().unwrap(), parts.next().unwrap());
        let other = URL_SAFE_NO_PAD.encode("6");
        let forged = format!("{}={other}.{until}.{tag}", SIGNED_IN.name);
        assert_eq!(read(&sent(&forged), SIGNED_IN, "key"), None);
        let longer = cookie.replace(until, "99999999999");
        assert_eq!(read(&sent(&longer), SIGNED_IN, "key"), None);
        for bad in ["", "a", "a.b.c", "..", "NQ.99999999999."] {
            let bad = format!("{}={bad}", SIGNED_IN.name);
            assert_eq!(read(&sent(&bad), SIGNED_IN, "key"), None, "{bad}");
        }
        // Without a key, anyone could sign.
        assert!(made(SIGNED_IN, "5", "").is_err());
        let unsigned = content(SIGNED_IN, "5", now() + 60, "");
        let unsigned = format!("{}={unsigned}", SIGNED_IN.name);
        assert_eq!(read(&sent(&unsigned), SIGNED_IN, ""), None);
    }

    #[test]
    fn a_form_is_good_only_with_its_cookie() {
        let [ann, bob] = ["5", "6"].map(|id| sent(&made(SIGNED_IN, id, "key").unwrap()));
        let token = token(&ann, "key").unwrap();
        assert!(is_token(&token, &ann, "key"));
        assert!(!is_token(&token, &bob, "key"));
        assert!(!is_token(&token, &[], "key"));
        assert!(!is_token(&token, &ann, "another"));
        assert!(!is_token("", &ann, "key"));
        // Nor is a cookie's own tag one.
        assert!(!is_token(ann[1].rsplit('.').next().unwrap(), &ann, "key"));
    }

    #[test]
    fn one_that_is_too_old_is_nothing() {
        let old = content(SIGNED_IN, "5", now(), "key");
        let old = format!("{}={old}", SIGNED_IN.name);
        assert_eq!(read(&sent(&old), SIGNED_IN, "key"), None);
    }
}
