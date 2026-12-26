//! Moving files over the links that the control plane gives: an address, and
//! the headers to send with it.

use std::fs::File;
use std::path::Path;
use std::thread;
use std::time::Duration;

use serde_json::Value;
use ureq::Agent;

/// Why something wasn't done.
#[derive(Debug)]
pub enum Refused {
    /// Asking again could help.
    ForNow(String),
    Final(String),
}

impl From<Refused> for String {
    fn from(why: Refused) -> Self {
        let (Refused::ForNow(why) | Refused::Final(why)) = why;
        why
    }
}

/// About two minutes in all.
const TRIES: u32 = 8;

pub fn again<T>(mut act: impl FnMut() -> Result<T, Refused>) -> Result<T, String> {
    for n in 1..TRIES {
        match act() {
            Err(Refused::ForNow(_)) => thread::sleep(Duration::from_millis(500 << n)),
            other => return other.map_err(String::from),
        }
    }
    act().map_err(String::from)
}

/// What makes requests. Files can take any time, so not all have a limit.
pub fn agent(limit: Option<Duration>) -> Agent {
    let config = Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_global(limit);
    config.build().into()
}

pub type Answer = ureq::http::Response<ureq::Body>;

/// Turns an answer that isn't a success into why.
pub fn check(answer: Result<Answer, ureq::Error>) -> Result<Answer, Refused> {
    let mut answer = answer.map_err(|e| Refused::ForNow(e.to_string()))?;
    let status = answer.status();
    if status.is_success() {
        return Ok(answer);
    }
    let body = answer.body_mut().read_to_string().unwrap_or_default();
    let body: String = body.chars().take(300).collect();
    let why = format!("{}: {body}", status.as_u16());
    match status.as_u16() {
        408 | 429 | 500.. => Err(Refused::ForNow(why)),
        _ => Err(Refused::Final(why)),
    }
}

pub fn download(link: &Value, to: &Path) -> Result<(), String> {
    again(|| download_once(link, to, None))
}

/// One try, for as long as `limit`.
pub fn download_once(link: &Value, to: &Path, limit: Option<Duration>) -> Result<(), Refused> {
    let mut get = agent(limit).get(address(link)?);
    for (name, value) in headers(link) {
        get = get.header(name, value);
    }
    let mut from = check(get.call())?.into_body().into_reader();
    let file = File::create(to).map_err(|e| Refused::Final(e.to_string()))?;
    let copied = std::io::copy(&mut from, &mut &file);
    copied.map(drop).map_err(|e| Refused::ForNow(e.to_string()))
}

pub fn upload(link: &Value, from: &Path) -> Result<(), String> {
    again(|| upload_once(link, from, None))
}

/// One try, for as long as `limit`.
pub fn upload_once(link: &Value, from: &Path, limit: Option<Duration>) -> Result<(), Refused> {
    let broken = |e: std::io::Error| Refused::Final(e.to_string());
    let file = File::open(from).map_err(broken)?;
    // S3 has to be told, and takes nothing sent in chunks.
    let size = file.metadata().map_err(broken)?.len();
    let mut put = agent(limit).put(address(link)?);
    put = put.header("content-length", size);
    for (name, value) in headers(link) {
        put = put.header(name, value);
    }
    check(put.send(&file)).map(drop)
}

fn address(link: &Value) -> Result<&str, Refused> {
    let url = link["url"].as_str();
    url.ok_or_else(|| Refused::Final("a link has no address".into()))
}

fn headers(link: &Value) -> impl Iterator<Item = (&str, &str)> {
    let headers = link["headers"].as_object().into_iter().flatten();
    headers.filter_map(|(name, value)| Some((name.as_str(), value.as_str()?)))
}
