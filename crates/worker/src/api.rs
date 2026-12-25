//! Talking to the control plane, and to S3 through the links it gives.

use std::fs::File;
use std::path::Path;
use std::thread;
use std::time::Duration;

use serde_json::Value;
use ureq::Agent;

/// Why something wasn't done.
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

fn again<T>(mut act: impl FnMut() -> Result<T, Refused>) -> Result<T, String> {
    for n in 1..TRIES {
        match act() {
            Err(Refused::ForNow(_)) => thread::sleep(Duration::from_millis(500 << n)),
            other => return other.map_err(String::from),
        }
    }
    act().map_err(String::from)
}

#[derive(Clone)]
pub struct Api {
    url: String,
    token: String,
    agent: Agent,
    /// Files can take any time, so this one doesn't limit it.
    files: Agent,
}

fn agent(limit: Option<Duration>) -> Agent {
    let config = Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_global(limit);
    config.build().into()
}

type Answer = ureq::http::Response<ureq::Body>;

/// Turns an answer that isn't a success into why.
fn check(answer: Result<Answer, ureq::Error>) -> Result<Answer, Refused> {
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

impl Api {
    pub fn new(url: &str, pass: &str) -> Self {
        Self {
            url: url.trim_end_matches('/').into(),
            token: format!("Bearer {pass}"),
            agent: agent(Some(Duration::from_secs(40))),
            files: agent(None),
        }
    }

    pub fn try_post(&self, what: &str, body: &Value) -> Result<Value, Refused> {
        let post = self.agent.post(format!("{}/worker/{what}", self.url));
        let post = post.header("authorization", &self.token);
        let mut answer = check(post.send(body.to_string()))?;
        // A pipeline can be longer than the usual limit for an answer.
        let read = answer.body_mut().with_config().limit(64 << 20);
        let text = read.read_to_string();
        let text = text.map_err(|e| Refused::ForNow(e.to_string()))?;
        serde_json::from_str(&text).map_err(|e| Refused::Final(e.to_string()))
    }

    pub fn post(&self, what: &str, body: &Value) -> Result<Value, String> {
        again(|| self.try_post(what, body)).map_err(|why| format!("{what}: {why}"))
    }

    pub fn download(&self, link: &Value, to: &Path) -> Result<(), String> {
        let url = link["url"].as_str().ok_or("a link has no address")?;
        again(|| {
            let mut get = self.files.get(url);
            for (name, value) in headers(link) {
                get = get.header(name, value);
            }
            let mut from = check(get.call())?.into_body().into_reader();
            let file = File::create(to).map_err(|e| Refused::Final(e.to_string()))?;
            let copied = std::io::copy(&mut from, &mut &file);
            copied.map(drop).map_err(|e| Refused::ForNow(e.to_string()))
        })
    }

    pub fn upload(&self, link: &Value, from: &Path) -> Result<(), String> {
        let url = link["url"].as_str().ok_or("a link has no address")?;
        again(|| {
            let broken = |e: std::io::Error| Refused::Final(e.to_string());
            let file = File::open(from).map_err(broken)?;
            // S3 has to be told, and takes nothing sent in chunks.
            let size = file.metadata().map_err(broken)?.len();
            let mut put = self.files.put(url).header("content-length", size);
            for (name, value) in headers(link) {
                put = put.header(name, value);
            }
            check(put.send(&file)).map(drop)
        })
    }
}

fn headers(link: &Value) -> impl Iterator<Item = (&str, &str)> {
    let headers = link["headers"].as_object().into_iter().flatten();
    headers.filter_map(|(name, value)| Some((name.as_str(), value.as_str()?)))
}

/// Whether AWS is about to take this machine back. If there's no telling, no.
pub fn has_notice(metadata: &str) -> bool {
    let agent = agent(Some(Duration::from_secs(2)));
    let token = agent.put(format!("{metadata}/latest/api/token"));
    let token = token.header("x-aws-ec2-metadata-token-ttl-seconds", "60");
    let Ok(mut token) = check(token.send_empty()) else {
        return false;
    };
    let Ok(token) = token.body_mut().read_to_string() else {
        return false;
    };
    let notice = agent.get(format!("{metadata}/latest/meta-data/spot/instance-action"));
    // It isn't found until there is one.
    check(notice.header("x-aws-ec2-metadata-token", token).call()).is_ok()
}
