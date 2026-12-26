//! Results that GitHub shows on a commit, and the buttons beside them.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{App, Result, Token, headers, read};

/// The most characters that GitHub takes in either part of a check's text.
const MOST_TEXT: usize = 65_000;
const MOST_TITLE: usize = 250;
/// Pages of what GitHub sent, which has every kind of event.
const MOST_PAGES: usize = 10;

/// How something went, or is going.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Check {
    pub name: String,
    /// The commit that it's shown on.
    pub head: String,
    /// Our name for it, which comes back when a button is pressed.
    pub external_id: String,
    pub state: State,
    pub title: String,
    /// Both are Markdown.
    pub summary: String,
    pub text: Option<String>,
    pub button: Option<Button>,
    /// As GitHub writes times.
    pub started: Option<String>,
    pub ended: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum State {
    Queued,
    InProgress,
    Over(Conclusion),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Conclusion {
    Success,
    Failure,
    Neutral,
    Cancelled,
    Skipped,
}

/// GitHub shows 20 characters of a label, and 40 of a description.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Button {
    pub label: &'static str,
    pub description: &'static str,
    pub identifier: &'static str,
}

impl Check {
    pub fn is_over(&self) -> bool {
        matches!(self.state, State::Over(_))
    }

    fn json(&self) -> Value {
        let cut = |text: &str, most: usize| -> String { text.chars().take(most).collect() };
        let mut output = json!({
            "title": cut(&self.title, MOST_TITLE),
            "summary": cut(&self.summary, MOST_TEXT),
        });
        if let Some(text) = &self.text {
            output["text"] = cut(text, MOST_TEXT).into();
        }
        let buttons: Vec<Button> = self.button.into_iter().collect();
        let mut check = json!({
            "name": self.name,
            "head_sha": self.head,
            "external_id": self.external_id,
            "output": output,
            "actions": buttons,
        });
        match self.state {
            State::Queued => check["status"] = "queued".into(),
            State::InProgress => check["status"] = "in_progress".into(),
            State::Over(conclusion) => {
                check["status"] = "completed".into();
                check["conclusion"] = json!(conclusion);
            }
        }
        for (name, time) in [("started_at", &self.started), ("completed_at", &self.ended)] {
            if let Some(time) = time {
                check[name] = time.as_str().into();
            }
        }
        check
    }
}

#[derive(Deserialize)]
struct Listed {
    id: u64,
    external_id: Option<String>,
}

/// Something that GitHub sent to the App's webhook, whether or not it arrived.
#[derive(Clone, Debug, Deserialize)]
pub struct Delivery {
    pub id: u64,
    /// The same if it's sent again.
    pub guid: String,
    pub delivered_at: String,
    pub event: String,
    pub action: Option<String>,
    pub repository_id: Option<u64>,
}

impl Token {
    /// Shows a new check, and gives its number.
    pub fn create_check(&self, check: &Check) -> Result<u64> {
        let path = format!("{}/check-runs", self.path);
        let made: Listed = read(self.server.post(&path, &self.token, &check.json())?)?;
        Ok(made.id)
    }

    pub fn update_check(&self, id: u64, check: &Check) -> Result<()> {
        let path = format!("{}/check-runs/{id}", self.path);
        self.server
            .patch(&path, &self.token, &check.json())
            .map(drop)
    }

    /// The checks of ours on a commit, each by its number and our name for it.
    pub fn checks(&self, head: &str) -> Result<Vec<(u64, String)>> {
        let path = format!("{}/commits/{head}/check-runs?filter=all", self.path);
        let all: Vec<Listed> = self.server.all(&path, &self.token, "check_runs")?;
        let named = |c: Listed| Some((c.id, c.external_id?));
        Ok(all.into_iter().filter_map(named).collect())
    }

    /// Whether someone can push to the repository. The number is there as a
    /// name can be given up, and taken by someone else.
    pub fn can_write(&self, login: &str, user: u64) -> Result<bool> {
        let is_name = |b: u8| b.is_ascii_alphanumeric() || b"-_".contains(&b);
        if login.is_empty() || !login.bytes().all(is_name) {
            return Ok(false);
        }
        let path = format!("{}/collaborators/{login}/permission", self.path);
        let answer: Value = read(self.server.get(&path, &self.token)?)?;
        let may = matches!(answer["permission"].as_str(), Some("admin" | "write"));
        Ok(may && answer["user"]["id"].as_u64() == Some(user))
    }
}

impl App {
    /// What GitHub has sent since a time, newest first.
    pub fn deliveries(&self, since: &str) -> Result<Vec<Delivery>> {
        let mut all = Vec::new();
        let mut cursor = String::new();
        for _ in 0..MOST_PAGES {
            let path = format!("/app/hook/deliveries?per_page=100{cursor}");
            let get = self.server.agent.get(format!("{}{path}", self.server.api));
            let answer = crate::check(headers(get, &self.proof()?).call())?;
            let link = answer.headers().get("link").and_then(|l| l.to_str().ok());
            let next = link.and_then(next_cursor);
            let page: Vec<Delivery> = read(answer.into_body())?;
            let older = page.iter().any(|d| *d.delivered_at < *since);
            all.extend(page.into_iter().filter(|d| *d.delivered_at >= *since));
            match next {
                Some(next) if !older => cursor = format!("&cursor={next}"),
                _ => break,
            }
        }
        Ok(all)
    }

    /// All that was sent in one of them.
    pub fn delivered(&self, id: u64) -> Result<Value> {
        let path = format!("/app/hook/deliveries/{id}");
        let mut answer: Value = read(self.server.get(&path, &self.proof()?)?)?;
        Ok(answer["request"]["payload"].take())
    }
}

/// Where the next page starts, from a `Link` header.
fn next_cursor(link: &str) -> Option<String> {
    let next = link.split(',').find(|part| part.contains("rel=\"next\""))?;
    let after = next.split("cursor=").nth(1)?;
    let safe = |c: &char| c.is_ascii_alphanumeric() || "-_%.".contains(*c);
    Some(after.chars().take_while(safe).collect())
}
