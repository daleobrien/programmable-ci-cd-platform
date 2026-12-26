//! GitHub's webhook: what says at once that something is new.
//!
//! Anyone on the internet can call this, so nothing is believed until its
//! signature is checked. Even then it only says which repository to look at,
//! or which button was pressed, and the function for GitHub does the rest.
//! This one has neither the App's key nor the platform's table.
//!
//! GitHub doesn't send a webhook again. What is lost is found by the look
//! every five minutes.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use aws_sdk_secretsmanager::operation::get_secret_value::GetSecretValueError;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Platform, Result, aws, presses};

/// How long a secret is used before it's read again.
const REMEMBERED: Duration = Duration::from_secs(60);
/// The same, for one that a call doesn't fit. There may be a new one, as
/// GitHub sends word of a new App before its secret is kept. But anyone can
/// send what doesn't fit, so it's not read each time.
const DOUBTED: Duration = Duration::from_secs(3);

/// The secret that GitHub signs with, and when it was read.
#[derive(Default)]
pub struct Remembered(Mutex<Option<(Instant, Option<String>)>>);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Request {
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    body: String,
    #[serde(default)]
    is_base64_encoded: bool,
}

pub async fn handle(platform: &Platform, event: Value) -> Result<Value> {
    let request: Request = serde_json::from_value(event)?;
    let (status, said) = answer(platform, request).await?;
    Ok(json!({
        "statusCode": status,
        "headers": { "content-type": "text/plain" },
        "body": said,
    }))
}

async fn answer(platform: &Platform, request: Request) -> Result<(u16, &'static str)> {
    let header = |name: &str| request.headers.get(name).map(String::as_str);
    let signature = header("x-hub-signature-256").and_then(::github::Signature::read);
    // Before anything that takes time or costs money.
    let (Some(signature), Some(event), Some(id)) = (
        signature,
        header("x-github-event"),
        header("x-github-delivery"),
    ) else {
        return Ok((401, "this is only for GitHub"));
    };
    let body = match request.is_base64_encoded {
        true => STANDARD.decode(&request.body).ok(),
        false => Some(request.body.into_bytes()),
    };
    let Some(body) = body else {
        return Ok((400, "the body can't be read"));
    };
    let fits = |secret: &Option<String>| {
        let secret = secret.as_ref();
        secret.is_some_and(|secret| signature.is_of(&body, secret))
    };
    let mut known = secret(platform, REMEMBERED).await?;
    if !fits(&known) {
        known = secret(platform, DOUBTED).await?;
    }
    if known.is_none() {
        return Ok((503, "there is no App yet"));
    }
    if !fits(&known) {
        return Ok((401, "this is only for GitHub"));
    }
    let Ok(sent) = serde_json::from_slice::<Value>(&body) else {
        return Ok((400, "the body isn't JSON"));
    };
    if presses::is_press(event, sent["action"].as_str()) {
        let Some((repository, press)) = presses::read(id, event, &sent) else {
            return Ok((200, "nothing to do"));
        };
        let message = json!({ "repository": repository, "press": press });
        platform.queue_look(repository, &message).await?;
        return Ok((202, "seen"));
    }
    match sent["repository"]["id"].as_u64() {
        Some(repository) if is_news(event, &sent) => {
            platform.tell_github(repository, None).await?;
            Ok((202, "seen"))
        }
        _ => Ok((200, "nothing to do")),
    }
}

/// Whether a branch or a pull request may have something new to run. GitHub
/// also sends word of each check, most of which are our own.
fn is_news(event: &str, sent: &Value) -> bool {
    match event {
        "push" => {
            let of = sent["ref"].as_str();
            of.is_some_and(|name| name.starts_with("refs/heads/"))
        }
        // `edited` is also for another base.
        "pull_request" => matches!(
            sent["action"].as_str(),
            Some("opened" | "reopened" | "synchronize" | "edited" | "closed")
        ),
        _ => false,
    }
}

/// Nothing, if `pipe-aws github` hasn't made one yet. It may be this old.
async fn secret(platform: &Platform, age: Duration) -> Result<Option<String>> {
    let remembered = &platform.hook.0;
    let there = remembered.lock().map_err(|e| e.to_string())?.clone();
    if let Some((when, secret)) = there
        && when.elapsed() < age
    {
        return Ok(secret);
    }
    let name = &platform.settings.hook_secret;
    let get = platform.secrets.get_secret_value().secret_id(name);
    let secret = match get.send().await {
        // An empty one would let anyone sign.
        Ok(secret) => secret
            .secret_string()
            .filter(|s| !s.is_empty())
            .map(String::from),
        Err(e) => match e.as_service_error() {
            Some(GetSecretValueError::ResourceNotFoundException(_)) => None,
            _ => return Err(aws(e)),
        },
    };
    *remembered.lock().map_err(|e| e.to_string())? = Some((Instant::now(), secret.clone()));
    Ok(secret)
}
