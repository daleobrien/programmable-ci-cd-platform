//! What the platform asks of GitHub, as a GitHub App.
//!
//! An [`App`] proves who it is with its key, and can only ask about itself.
//! For anything in a repository it asks for a [`Token`], which lasts an hour
//! and is for that one repository. All that is written there is how jobs went.

mod archive;
mod checks;
mod hook;
mod people;

use std::fs::File;
use std::path::Path;
use std::time::{Duration, SystemTime};

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use links::Refused;
use ring::rand::SystemRandom;
use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use ureq::Agent;
use ureq::http::StatusCode;

pub use archive::{part, without_top};
pub use checks::{Button, Check, Conclusion, Delivery, State};
pub use hook::Signature;
pub use people::{Person, SignIn, WEB, encoded, person};

pub type Result<T> = std::result::Result<T, Refused>;

pub const API: &str = "https://api.github.com";

/// What an App of ours may do, and all that it may.
pub const PERMISSIONS: [(&str, &str); 4] = [
    ("checks", "write"),
    ("contents", "read"),
    ("metadata", "read"),
    ("pull_requests", "read"),
];

/// The most that GitHub gives at once.
const PAGE: usize = 100;
/// Far more than anyone has, so that a server gone wrong can't hold us.
const MOST_PAGES: usize = 200;
const MOST_ANSWER: u64 = 32 << 20;
/// The largest source, packed.
const MOST_SOURCE: u64 = 1 << 30;

/// What is kept about an App, where only the platform can read it. It has no
/// `Debug`, so that it can't end up in a log.
#[derive(Clone, Serialize, Deserialize)]
pub struct Kept {
    pub app: u64,
    /// Its name in addresses.
    pub slug: String,
    pub key: String,
    /// Nothing is done for any repository until this is there, and then only
    /// for those it names.
    pub installed: Option<Installed>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Installed {
    pub id: u64,
    pub repositories: Vec<Repository>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Repository {
    /// This stays the same when it's renamed.
    pub id: u64,
    pub full_name: String,
}

/// An App that GitHub has just made. Its key can't be had again.
#[derive(Deserialize)]
pub struct Created {
    pub id: u64,
    pub slug: String,
    pub pem: String,
}

#[derive(Debug, Deserialize)]
pub struct Installation {
    pub id: u64,
    pub account: Account,
    /// Where a person changes it.
    pub html_url: String,
}

#[derive(Debug, Deserialize)]
pub struct Account {
    pub login: String,
}

#[derive(Debug, PartialEq, Deserialize)]
pub struct Branch {
    pub name: String,
    pub commit: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PullRequest {
    pub number: u64,
    /// The commit that results are shown on.
    pub head: String,
    pub branch: String,
    /// The branch it is to be merged into.
    pub base: String,
    /// Whether its branch is in another repository, which anyone can have.
    pub from_fork: bool,
}

/// What a pull request would be if it were merged.
#[derive(Debug, PartialEq)]
pub enum Merge {
    /// GitHub works it out when it's first asked, in a few seconds.
    NotYet,
    Conflicts,
    Commit(String),
}

/// A server that acts as GitHub does.
#[derive(Clone)]
struct Server {
    api: String,
    agent: Agent,
}

impl Server {
    fn new(api: &str) -> Self {
        Self {
            api: api.trim_end_matches('/').into(),
            agent: links::agent(Some(Duration::from_secs(20))),
        }
    }

    fn get(&self, path: &str, token: &str) -> Result<ureq::Body> {
        let get = self.agent.get(format!("{}{path}", self.api));
        check(headers(get, token).call()).map(|answer| answer.into_body())
    }

    fn patch(&self, path: &str, token: &str, body: &Value) -> Result<ureq::Body> {
        let patch = self.agent.patch(format!("{}{path}", self.api));
        check(headers(patch, token).send(body.to_string())).map(|answer| answer.into_body())
    }

    fn post(&self, path: &str, token: &str, body: &Value) -> Result<ureq::Body> {
        let post = self.agent.post(format!("{}{path}", self.api));
        check(headers(post, token).send(body.to_string())).map(|answer| answer.into_body())
    }

    /// Everything in a list that comes in pages. `within` is where in each
    /// answer the list is, if the answer isn't one.
    fn all<T: DeserializeOwned>(&self, path: &str, token: &str, within: &str) -> Result<Vec<T>> {
        let mut all = Vec::new();
        let join = if path.contains('?') { '&' } else { '?' };
        for page in 1..=MOST_PAGES {
            let path = format!("{path}{join}per_page={PAGE}&page={page}");
            let mut answer: Value = read(self.get(&path, token)?)?;
            let list = match within {
                "" => answer,
                name => answer[name].take(),
            };
            let list: Vec<T> = understand(list)?;
            let last = list.len() < PAGE;
            all.extend(list);
            if last {
                return Ok(all);
            }
        }
        Err(Refused::Final(format!("{path}: has no end")))
    }
}

fn headers<B>(request: ureq::RequestBuilder<B>, token: &str) -> ureq::RequestBuilder<B> {
    let request = request
        .header("accept", "application/vnd.github+json")
        .header("content-type", "application/json")
        .header("user-agent", "pipe")
        .header("x-github-api-version", "2022-11-28");
    match token {
        "" => request,
        token => request.header("authorization", format!("Bearer {token}")),
    }
}

/// GitHub says 403 for too many requests, as well as for what isn't allowed.
fn check(answer: std::result::Result<links::Answer, ureq::Error>) -> Result<links::Answer> {
    if let Ok(answer) = &answer
        && answer.status() == StatusCode::FORBIDDEN
    {
        let header = |name| answer.headers().get(name).and_then(|v| v.to_str().ok());
        if header("retry-after").is_some() || header("x-ratelimit-remaining") == Some("0") {
            return Err(Refused::ForNow("GitHub has had too many requests".into()));
        }
    }
    links::check(answer)
}

fn read<T: DeserializeOwned>(mut body: ureq::Body) -> Result<T> {
    let text = body.with_config().limit(MOST_ANSWER).read_to_string();
    let text = text.map_err(|e| Refused::ForNow(e.to_string()))?;
    let value = serde_json::from_str(&text);
    understand(value.map_err(|e| Refused::Final(format!("GitHub's answer: {e}")))?)
}

fn understand<T: DeserializeOwned>(value: Value) -> Result<T> {
    serde_json::from_value(value).map_err(|e| Refused::Final(format!("GitHub's answer: {e}")))
}

/// Whether this is `owner/name`, and safe to put in an address.
pub fn is_repository(name: &str) -> bool {
    let part = |text: &str| {
        let mut bytes = text.bytes();
        !matches!(text, "" | "." | "..")
            && bytes.all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    };
    name.split_once('/')
        .is_some_and(|(a, b)| part(a) && part(b))
}

fn is_commit(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Swaps the code that GitHub gives once an App is made for its key.
pub fn created(api: &str, code: &str) -> Result<Created> {
    if code.is_empty() || !code.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(Refused::Final("that isn't a code of GitHub's".into()));
    }
    let path = format!("/app-manifests/{code}/conversions");
    read(Server::new(api).post(&path, "", &json!({}))?)
}

/// Whether an account is an organisation, as Apps are made elsewhere for one.
pub fn is_organisation(api: &str, account: &str) -> Result<bool> {
    let account: Value = read(Server::new(api).get(&format!("/users/{account}"), "")?)?;
    Ok(account["type"] == "Organization")
}

pub struct App {
    id: u64,
    key: RsaKeyPair,
    server: Server,
}

impl App {
    /// `key` is as GitHub gives it, a PEM file.
    pub fn new(api: &str, id: u64, key: &str) -> std::result::Result<Self, String> {
        let lines = key.lines().filter(|line| !line.starts_with("-----"));
        let bytes = STANDARD.decode(lines.collect::<String>().trim());
        // Says nothing of what was in it.
        let bytes = bytes.map_err(|_| "the App's key isn't a PEM file")?;
        let key = RsaKeyPair::from_der(&bytes).or_else(|_| RsaKeyPair::from_pkcs8(&bytes));
        Ok(Self {
            id,
            key: key.map_err(|_| "the App's key isn't an RSA key")?,
            server: Server::new(api),
        })
    }

    /// Proof of which App this is, for a few minutes.
    fn proof(&self) -> Result<String> {
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        let now = now.unwrap_or_default().as_secs();
        let claims = json!({
            // GitHub refuses one from the future, and clocks differ.
            "iat": now.saturating_sub(60),
            "exp": now + 300,
            "iss": self.id.to_string(),
        });
        let part = |value: Value| URL_SAFE_NO_PAD.encode(value.to_string());
        let header = part(json!({ "alg": "RS256", "typ": "JWT" }));
        let text = format!("{header}.{}", part(claims));
        let mut signature = vec![0; self.key.public().modulus_len()];
        let random = SystemRandom::new();
        self.key
            .sign(&RSA_PKCS1_SHA256, &random, text.as_bytes(), &mut signature)
            .map_err(|_| Refused::Final("the App's key can't sign".into()))?;
        Ok(format!("{text}.{}", URL_SAFE_NO_PAD.encode(signature)))
    }

    /// The accounts it's installed on.
    pub fn installations(&self) -> Result<Vec<Installation>> {
        self.server.all("/app/installations", &self.proof()?, "")
    }

    /// Every repository that an installation can see.
    pub fn repositories(&self, installation: u64) -> Result<Vec<Repository>> {
        let limits = json!({ "permissions": { "metadata": "read" } });
        let token = self.ask(installation, &limits)?;
        let path = "/installation/repositories";
        self.server.all(path, &token, "repositories")
    }

    /// A token to read one repository, and say how jobs went there.
    pub fn token(&self, installation: u64, repository: &Repository) -> Result<Token> {
        let limits = json!({
            "repository_ids": [repository.id],
            "permissions": { "checks": "write", "contents": "read", "pull_requests": "read" },
        });
        // By its number, so that what is read is what was meant, whatever has
        // its name by now.
        Ok(Token {
            server: self.server.clone(),
            token: self.ask(installation, &limits)?,
            path: format!("/repositories/{}", repository.id),
        })
    }

    fn ask(&self, installation: u64, limits: &Value) -> Result<String> {
        #[derive(Deserialize)]
        struct Given {
            token: String,
        }
        let path = format!("/app/installations/{installation}/access_tokens");
        let given: Given = read(self.server.post(&path, &self.proof()?, limits)?)?;
        Ok(given.token)
    }
}

/// Leave to read one repository, and write checks there, for an hour.
#[derive(Clone)]
pub struct Token {
    server: Server,
    token: String,
    path: String,
}

impl Token {
    pub fn branches(&self) -> Result<Vec<Branch>> {
        #[derive(Deserialize)]
        struct Listed {
            name: String,
            commit: Commit,
        }
        let path = format!("{}/branches", self.path);
        let all: Vec<Listed> = self.server.all(&path, &self.token, "")?;
        let branch = |listed: Listed| Branch {
            name: listed.name,
            commit: listed.commit.sha,
        };
        Ok(all.into_iter().map(branch).collect())
    }

    /// The one that the repository's owner has made its main one.
    pub fn default_branch(&self) -> Result<String> {
        #[derive(Deserialize)]
        struct Itself {
            default_branch: String,
        }
        let itself: Itself = read(self.server.get(&self.path, &self.token)?)?;
        Ok(itself.default_branch)
    }

    /// Those that are open.
    pub fn pull_requests(&self) -> Result<Vec<PullRequest>> {
        let path = format!("{}/pulls?state=open", self.path);
        let all: Vec<Pull> = self.server.all(&path, &self.token, "")?;
        Ok(all.into_iter().map(PullRequest::from).collect())
    }

    /// A pull request as it is now, and what it would be if merged. What a
    /// webhook says of that is empty or out of date.
    pub fn merge(&self, number: u64) -> Result<(PullRequest, Merge)> {
        let path = format!("{}/pulls/{number}", self.path);
        let pull: Pull = read(self.server.get(&path, &self.token)?)?;
        let merge = match (pull.mergeable, &pull.merge_commit_sha) {
            (Some(true), Some(commit)) => Merge::Commit(commit.clone()),
            (Some(false), _) => Merge::Conflicts,
            _ => Merge::NotYet,
        };
        Ok((pull.into(), merge))
    }

    /// Leaves a commit's files in `to`, as a `tar.gz` without the folder that
    /// GitHub puts around them.
    pub fn source(&self, commit: &str, to: &Path) -> Result<()> {
        if !is_commit(commit) {
            return Err(Refused::Final(format!("'{commit}' isn't a commit")));
        }
        let get = format!("{}{}/tarball/{commit}", self.server.api, self.path);
        // It answers with another address, which isn't sent the token.
        let get = links::agent(Some(Duration::from_secs(240))).get(get);
        let body = check(headers(get, &self.token).call())?.into_body();
        let packed = body.into_with_config().limit(MOST_SOURCE).reader();
        let file = File::create(to).map_err(|e| Refused::Final(e.to_string()))?;
        without_top(packed, file).map_err(|e| Refused::ForNow(format!("the source: {e}")))
    }
}

#[derive(Deserialize)]
struct Commit {
    sha: String,
}

#[derive(Deserialize)]
struct Pull {
    number: u64,
    head: End,
    base: End,
    mergeable: Option<bool>,
    merge_commit_sha: Option<String>,
}

#[derive(Deserialize)]
struct End {
    #[serde(rename = "ref")]
    branch: String,
    sha: String,
    /// Nothing, if it has been deleted.
    repo: Option<Numbered>,
}

#[derive(PartialEq, Deserialize)]
struct Numbered {
    id: u64,
}

impl From<Pull> for PullRequest {
    fn from(pull: Pull) -> Self {
        Self {
            number: pull.number,
            from_fork: pull.head.repo.is_none() || pull.head.repo != pull.base.repo,
            head: pull.head.sha,
            branch: pull.head.branch,
            base: pull.base.branch,
        }
    }
}
