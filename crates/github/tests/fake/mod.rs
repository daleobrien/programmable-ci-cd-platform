//! A server that acts like the parts of GitHub that we use, for tests here
//! and in other crates. It takes only what GitHub would: a proof signed with
//! the App's key, or a token with leave for what is asked.
#![allow(dead_code, reason = "each test uses some of it")]

use std::collections::HashMap;
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard};

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ring::signature::{KeyPair, RSA_PKCS1_2048_8192_SHA256, RsaKeyPair, UnparsedPublicKey};
use serde_json::{Value, json};
use tiny_http::{Header, Request, Response, Server};

pub const APP: u64 = 7;
pub const INSTALLATION: u64 = 70;
/// Swapped for the App's key, once.
pub const CODE: &str = "goodcode";
/// What the App is called when someone signs in, and what proves that it asks.
pub const CLIENT: &str = "Iv1.pipe";
pub const CLIENT_SECRET: &str = "0123456789abcdef0123456789abcdef01234567";

pub struct GitHub {
    pub url: String,
    /// The App's key, as a PEM file.
    pub key: String,
    state: Arc<Mutex<State>>,
    server: Arc<Server>,
}

#[derive(Default)]
pub struct State {
    pub installed: bool,
    /// What the App can see: each repository's number and name.
    pub repositories: Vec<(u64, String)>,
    /// By the repository's number, as GitHub writes them.
    pub branches: HashMap<u64, Vec<Value>>,
    pub pulls: HashMap<u64, Vec<Value>>,
    /// Archives, by commit.
    pub sources: HashMap<String, Vec<u8>>,
    /// Says that there have been too many requests, or that it's broken.
    pub fails_with: Option<u16>,
    /// Every check, as it was last written. Each has its repository's number.
    pub checks: Vec<Value>,
    /// What was sent to the webhook, oldest first, with all that was in it.
    pub deliveries: Vec<Value>,
    /// Where the webhook goes, as it was last set.
    pub hook: Value,
    /// Those who work on the repositories: name, number and what they may do.
    pub people: Vec<(String, u64, String)>,
    /// Who has just signed in, by the code that says so. Each is good once.
    pub codes: HashMap<String, String>,
    /// Every request, such as `GET /app/installations`.
    pub asked: Vec<String>,
    tokens: Vec<Value>,
    code_used: bool,
}

impl GitHub {
    pub fn new() -> Self {
        let made = Command::new("openssl").args(["genrsa", "2048"]).output();
        let key = String::from_utf8(made.expect("openssl is there").stdout).unwrap();
        let lines = key.lines().filter(|line| !line.starts_with("-----"));
        let bytes = STANDARD.decode(lines.collect::<String>()).unwrap();
        // Which of the two it writes depends on whose openssl it is.
        let pair = RsaKeyPair::from_der(&bytes).or_else(|_| RsaKeyPair::from_pkcs8(&bytes));
        let public = pair.unwrap().public_key().as_ref().to_vec();

        let server = Arc::new(Server::http("127.0.0.1:0").unwrap());
        let url = format!("http://{}", server.server_addr());
        let state = Arc::new(Mutex::new(State {
            installed: true,
            ..State::default()
        }));
        let github = Self {
            url,
            key,
            state,
            server,
        };
        let (state, server) = (github.state.clone(), github.server.clone());
        let (url, key) = (github.url.clone(), github.key.clone());
        std::thread::spawn(move || {
            for request in server.incoming_requests() {
                answer(&mut state.lock().unwrap(), request, &url, &key, &public);
            }
        });
        github
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }
}

impl Drop for GitHub {
    fn drop(&mut self) {
        self.server.unblock();
    }
}

/// Whether this is a proof from the App that is good now.
fn is_app(shown: &str, public: &[u8]) -> bool {
    let Some((text, signature)) = shown.rsplit_once('.') else {
        return false;
    };
    let decode = |part: &str| URL_SAFE_NO_PAD.decode(part).unwrap();
    let key = UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, public);
    let claims: Value = serde_json::from_slice(&decode(text.split_once('.').unwrap().1)).unwrap();
    let now = std::time::SystemTime::UNIX_EPOCH
        .elapsed()
        .unwrap()
        .as_secs();
    let (from, to) = (
        claims["iat"].as_u64().unwrap(),
        claims["exp"].as_u64().unwrap(),
    );
    key.verify(text.as_bytes(), &decode(signature)).is_ok()
        && claims["iss"].as_str() == Some(&APP.to_string())
        && from <= now
        && now < to
        && to - from <= 600
}

fn answer(state: &mut State, mut request: Request, url: &str, key: &str, public: &[u8]) {
    let asked = format!("{} {}", request.method(), request.url());
    state.asked.push(asked.clone());
    let header = |name: &'static str| {
        let mut headers = request.headers().iter();
        let found = headers.find(|h| h.field.equiv(name));
        found.map(|h| h.value.as_str().to_string())
    };
    let shown = header("authorization").unwrap_or_default();
    let shown = shown
        .strip_prefix("Bearer ")
        .unwrap_or_default()
        .to_string();
    let named = header("user-agent").is_some();
    let mut body = String::new();
    request.as_reader().read_to_string(&mut body).unwrap();
    let body: Value = serde_json::from_str(&body).unwrap_or_default();

    let (path, query) = request.url().split_once('?').unwrap_or((request.url(), ""));
    let query: HashMap<&str, &str> = query.split('&').filter_map(|q| q.split_once('=')).collect();
    let page = |list: Vec<Value>| -> Vec<Value> {
        let number = |name, or| query.get(name).map_or(or, |n| n.parse().unwrap());
        let (size, page) = (number("per_page", 30), number("page", 1));
        list.into_iter()
            .skip(size * (page - 1))
            .take(size)
            .collect()
    };
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    let token = shown
        .strip_prefix("token-")
        .and_then(|n| state.tokens.get(n.parse::<usize>().ok()?));
    // Whether the token shown can do this to a repository.
    let may = |id: &str, what: &str| {
        token.is_some_and(|t| {
            let ids = t["repository_ids"].as_array();
            // Every token can see what a repository is called, and so on.
            ids.is_none_or(|ids| ids.iter().any(|i| i.as_u64() == id.parse().ok()))
                && (what == "metadata" || !t["permissions"][what].is_null())
                && (what != "checks" || t["permissions"][what] == "write")
        })
    };

    if let Some(status) = state.fails_with {
        let response = Response::from_string("{}").with_status_code(status);
        let left = Header::from_bytes("x-ratelimit-remaining", "0").unwrap();
        return request.respond(response.with_header(left)).unwrap();
    }
    let is_get = request.method().to_string() == "GET";
    let (status, value) = match &parts[..] {
        _ if !named => (403, json!({ "message": "say who you are" })),
        ["users", name] if is_get => {
            let kind = if *name == "company" {
                "Organization"
            } else {
                "User"
            };
            let people = &state.people;
            match people.iter().find(|(login, ..)| login == name) {
                _ if *name == "nobody" => (404, json!({ "message": "Not Found" })),
                Some((login, id, _)) => (200, json!({ "type": kind, "login": login, "id": id })),
                None => (200, json!({ "type": kind })),
            }
        }
        ["login", "oauth", "access_token"] if !is_get => {
            let known = body["client_id"] == CLIENT && body["client_secret"] == CLIENT_SECRET;
            let back = body["redirect_uri"].as_str().unwrap();
            assert!(back.ends_with("/signed-in"), "{back}");
            let who = state.codes.remove(body["code"].as_str().unwrap());
            // GitHub answers 200 either way.
            (
                200,
                match who {
                    _ if !known => json!({ "error": "incorrect_client_credentials" }),
                    Some(login) => json!({ "access_token": format!("person-{login}") }),
                    None => json!({ "error": "bad_verification_code" }),
                },
            )
        }
        ["user"] => {
            let login = shown.strip_prefix("person-").unwrap_or_default();
            match state.people.iter().find(|(name, ..)| name == login) {
                Some((login, id, _)) => (200, json!({ "login": login, "id": id })),
                None => (401, json!({ "message": "who?" })),
            }
        }
        ["app-manifests", CODE, "conversions"] if !is_get && !state.code_used => {
            state.code_used = true;
            let made = json!({
                "id": APP, "slug": "pipe-someone", "pem": key, "webhook_secret": "hook",
            });
            (201, made)
        }
        ["app", ..] if !is_app(&shown, public) => (401, json!({ "message": "who?" })),
        ["app"] => (200, json!({ "id": APP, "client_id": CLIENT })),
        ["app", "installations"] => {
            let settings = "https://github.com/settings/installations/70";
            let one = json!({
                "id": INSTALLATION, "account": { "login": "someone" }, "html_url": settings,
            });
            let all = if state.installed { vec![one] } else { vec![] };
            (200, page(all).into())
        }
        ["app", "installations", "70", "access_tokens"] if state.installed => {
            state.tokens.push(body);
            let token = format!("token-{}", state.tokens.len() - 1);
            (201, json!({ "token": token }))
        }
        ["installation", "repositories"] if token.is_some() => {
            let all = state.repositories.iter();
            let all = all.map(|(id, name)| json!({ "id": id, "full_name": name }));
            (200, json!({ "repositories": page(all.collect()) }))
        }
        ["repositories", id] if is_get && may(id, "contents") => (
            200,
            json!({ "id": id.parse::<u64>().unwrap(), "default_branch": "main" }),
        ),
        ["repositories", id, "branches"] if may(id, "contents") => {
            let all = state.branches.get(&id.parse().unwrap()).cloned();
            (200, page(all.unwrap_or_default()).into())
        }
        ["repositories", id, "pulls"] if may(id, "pull_requests") => {
            let all = state.pulls.get(&id.parse().unwrap()).cloned();
            (200, page(all.unwrap_or_default()).into())
        }
        ["repositories", id, "pulls", number] if may(id, "pull_requests") => {
            let all = state.pulls.get(&id.parse().unwrap()).into_iter().flatten();
            match all
                .clone()
                .find(|p| p["number"].as_u64() == number.parse().ok())
            {
                Some(pull) => (200, pull.clone()),
                None => (404, json!({ "message": "Not Found" })),
            }
        }
        ["repositories", id, "tarball", commit]
            if may(id, "contents") && state.sources.contains_key(*commit) =>
        {
            let to = format!("{url}/codeload/{commit}?token=for-this-only");
            let to = Header::from_bytes("location", to).unwrap();
            let response = Response::empty(302).with_header(to);
            return request.respond(response).unwrap();
        }
        ["repositories", id, "check-runs"] if !is_get && may(id, "checks") => {
            let n = state.checks.len() + 1;
            let mut check = body;
            check["id"] = n.into();
            check["repository"] = id.parse::<u64>().unwrap().into();
            state.checks.push(check);
            (201, state.checks[n - 1].clone())
        }
        ["repositories", id, "check-runs", n] if !is_get && may(id, "checks") => {
            let n: usize = n.parse().unwrap();
            match state.checks.get_mut(n.wrapping_sub(1)) {
                Some(check) => {
                    let (Value::Object(old), Value::Object(new)) = (&mut *check, body) else {
                        panic!("a check is an object");
                    };
                    old.extend(new);
                    (200, check.clone())
                }
                None => (404, json!({ "message": "Not Found" })),
            }
        }
        ["repositories", id, "commits", head, "check-runs"] if may(id, "checks") => {
            let all = state.checks.iter();
            let all = all
                .filter(|c| c["head_sha"] == *head && c["repository"].as_u64() == id.parse().ok());
            (200, json!({ "check_runs": page(all.cloned().collect()) }))
        }
        ["repositories", id, "collaborators", name, "permission"] if may(id, "metadata") => {
            match state.people.iter().find(|(login, ..)| login == name) {
                Some((login, number, permission)) => {
                    let user = json!({ "login": login, "id": number });
                    (200, json!({ "permission": permission, "user": user }))
                }
                None => (404, json!({ "message": "Not Found" })),
            }
        }
        ["app", "hook", "config"] if !is_get => {
            state.hook = body;
            (200, json!({}))
        }
        ["app", "hook", "deliveries"] => {
            // Newest first, and by cursor instead of page.
            let from = query.get("cursor").map_or(0, |c| c.parse().unwrap());
            let size: usize = query["per_page"].parse().unwrap();
            let all = state.deliveries.iter().rev().skip(from).take(size);
            let all: Vec<Value> = all
                .map(|sent| {
                    let mut sent = sent.clone();
                    sent.as_object_mut().unwrap().remove("request");
                    sent
                })
                .collect();
            let mut response = Response::from_string(Value::from(all).to_string());
            if from + size < state.deliveries.len() {
                let next = format!(
                    "<{url}/app/hook/deliveries?per_page={size}&cursor={}>; rel=\"next\"",
                    from + size
                );
                response.add_header(Header::from_bytes("link", next).unwrap());
            }
            return request.respond(response).unwrap();
        }
        ["app", "hook", "deliveries", id] => {
            let mut all = state.deliveries.iter();
            match all.find(|sent| sent["id"].as_u64() == id.parse().ok()) {
                Some(sent) => (200, sent.clone()),
                None => (404, json!({ "message": "Not Found" })),
            }
        }
        // Another server, really, which mustn't be given the token.
        ["codeload", commit] if shown.is_empty() => {
            let response = Response::from_data(state.sources[*commit].clone());
            return request.respond(response).unwrap();
        }
        _ => (404, json!({ "message": "Not Found" })),
    };
    let response = Response::from_string(value.to_string()).with_status_code(status);
    request.respond(response).unwrap();
}

pub fn branch(name: &str, commit: &str) -> Value {
    json!({ "name": name, "commit": { "sha": commit } })
}

pub fn pull(number: u64, head: &str, from: Option<u64>, to: u64) -> Value {
    json!({
        "number": number,
        "head": { "ref": "topic", "sha": head, "repo": from.map(|id| json!({ "id": id })) },
        "base": { "ref": "main", "sha": "b".repeat(40), "repo": { "id": to } },
        "mergeable": null,
        "merge_commit_sha": null,
    })
}

/// Something that was sent to the webhook, as GitHub's record has it.
pub fn delivery(id: u64, event: &str, delivered_at: &str, payload: &Value) -> Value {
    json!({
        "id": id, "guid": format!("guid-{id}"), "delivered_at": delivered_at,
        "event": event, "action": payload["action"],
        "repository_id": payload["repository"]["id"],
        "request": { "payload": payload },
    })
}

/// An archive like GitHub's: everything is in one folder, named after the
/// commit, with the commit's ID in a header.
pub fn archive(commit: &str, files: &[(&str, &str)]) -> Vec<u8> {
    let zip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(zip);
    let mut add = |kind, path: &str, mode, content: &[u8]| {
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(kind);
        header.set_mode(mode);
        header.set_mtime(1_700_000_000 + u64::from(commit.as_bytes()[0]));
        header.set_size(content.len() as u64);
        tar.append_data(&mut header, path, content).unwrap();
    };
    let top = format!("someone-thing-{}", &commit[..7]);
    let comment = format!("52 comment={commit}\n");
    add(
        tar::EntryType::XGlobalHeader,
        "pax_global_header",
        0o644,
        comment.as_bytes(),
    );
    add(tar::EntryType::Directory, &format!("{top}/"), 0o775, b"");
    for (path, content) in files {
        let mode = if content.starts_with("#!") {
            0o775
        } else {
            0o664
        };
        let path = format!("{top}/{path}");
        add(tar::EntryType::Regular, &path, mode, content.as_bytes());
    }
    tar.into_inner().unwrap().finish().unwrap()
}
