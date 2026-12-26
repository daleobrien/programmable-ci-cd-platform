//! The pages that people look at, and the buttons on them. This can only read.
//! What someone presses is passed on, through a queue, to the functions that
//! do such things, which nobody outside can call.
//!
//! Anyone on the internet can call this. Someone signs in with GitHub, which
//! says who they are, and gets a cookie that we have signed. Who may is a list
//! of GitHub's numbers for people, looked at for every page, so taking someone
//! off it works within a minute. Those who may press anything are named apart.

mod cookies;
mod html;
mod pages;
mod presses;

use std::collections::BTreeMap;
use std::time::Duration;

use ::github::{Person, SignIn};
use pipeline_ir::Id;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::github::blocking;
use crate::{Platform, Result, Web};
use cookies::{SIGNED_IN, STARTED};
use html::Html;

/// How long the secret is used before it's read again.
const REMEMBERED: Duration = Duration::from_secs(60);

const LOOK_ONLY: &str = "You can look, but not change anything.";

/// Nothing from anywhere else, and no scripts at all.
const POLICY: &str = "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; \
                      frame-ancestors 'none'; base-uri 'none'";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Request {
    route_key: String,
    #[serde(default)]
    raw_path: String,
    #[serde(default)]
    cookies: Vec<String>,
    #[serde(default)]
    path_parameters: BTreeMap<String, String>,
    #[serde(default)]
    query_string_parameters: BTreeMap<String, String>,
    #[serde(default)]
    body: String,
    #[serde(default)]
    is_base64_encoded: bool,
}

/// Who is looking. The token goes in their forms, if they may press anything.
pub struct Viewer<'a> {
    pub person: &'a Person,
    pub token: Option<String>,
}

impl Request {
    fn given(&self, name: &str) -> Option<&str> {
        self.query_string_parameters.get(name).map(String::as_str)
    }

    fn part(&self, name: &str) -> &str {
        self.path_parameters.get(name).map_or("", |part| part)
    }
}

enum Answer {
    Page(u16, Html),
    /// Somewhere else, with cookies to keep.
    To(String, Vec<String>),
}

pub async fn handle(platform: &Platform, event: Value) -> Result<Value> {
    let request: Request = serde_json::from_value(event)?;
    let mut headers = json!({
        "cache-control": "no-store",
        "content-security-policy": POLICY,
        "content-type": "text/html; charset=utf-8",
        // GitHub needn't know which run someone came from.
        "referrer-policy": "no-referrer",
        "x-content-type-options": "nosniff",
    });
    Ok(match answer(platform, &request).await? {
        Answer::Page(status, page) => {
            json!({ "statusCode": status, "headers": headers, "body": page.to_string() })
        }
        Answer::To(place, cookies) => {
            headers["location"] = place.into();
            json!({ "statusCode": 303, "headers": headers, "cookies": cookies, "body": "" })
        }
    })
}

async fn answer(platform: &Platform, request: &Request) -> Result<Answer> {
    let settings = platform.settings.web.as_ref();
    let settings = settings.ok_or("this function has no pages")?;
    let Some(door) = platform.secret(&settings.secret, REMEMBERED).await? else {
        let why = "Nobody can sign in yet. Run pipe-aws web to say who may.";
        return Ok(Answer::Page(503, pages::notice("Not ready", why, None)));
    };
    // The reason could have some of the secret in it.
    let door: SignIn =
        serde_json::from_str(&door).map_err(|_| "the secret for signing in can't be read")?;
    match request.route_key.as_str() {
        "GET /sign-in" => return start(settings, &door, request),
        "GET /signed-in" => return finish(settings, &door, request).await,
        "POST /sign-out" => return Ok(Answer::To("/".into(), vec![cookies::none(SIGNED_IN)])),
        _ => {}
    }
    let Some(person) = who(&door, request) else {
        let to = format!("/sign-in?to={}", ::github::encoded(ours(&request.raw_path)));
        let why = "This is for the people who run this platform.";
        return Ok(Answer::Page(401, pages::notice("Sign in", why, Some(&to))));
    };
    let operates = door.operators.contains(&person.id);
    if request.route_key.starts_with("POST ") {
        return match operates {
            true => presses::act(platform, &door, person, request).await,
            false => Ok(Answer::Page(
                403,
                pages::notice("Not allowed", LOOK_ONLY, None),
            )),
        };
    }
    let token = cookies::token(&request.cookies, &door.signs_with);
    let person = &Viewer {
        person,
        token: token.filter(|_| operates),
    };
    let asked = request.given("asked").is_some();
    let page = match request.route_key.as_str() {
        "GET /" => pages::home(platform, person, request.given("after"), asked).await?,
        "GET /start" if operates => Some(pages::start(platform, person).await?),
        "GET /start/{repository}/{offer}" if operates => {
            match pages::offer(platform, person, request).await? {
                Some(pages::Offered::Page(page)) => Some(page),
                Some(pages::Offered::Run(run)) => {
                    return Ok(Answer::To(format!("/view/{run}"), Vec::new()));
                }
                None => None,
            }
        }
        "GET /view/{run}" => pages::run(platform, person, request.part("run"), asked).await?,
        "GET /view/{run}/{job}" => match Id::try_from(request.part("job").to_string()) {
            Ok(job) => {
                let before = request.given("before");
                pages::job(platform, person, request.part("run"), &job, before, asked).await?
            }
            Err(_) => None,
        },
        _ => None,
    };
    Ok(match page {
        Some(page) => Answer::Page(200, page),
        None => Answer::Page(
            404,
            pages::notice("Not found", "There is no such page.", None),
        ),
    })
}

/// Someone on the list who has signed in.
fn who<'a>(door: &'a SignIn, request: &Request) -> Option<&'a Person> {
    let id = cookies::read(&request.cookies, SIGNED_IN, &door.signs_with)?;
    let mut people = door.people.iter();
    people.find(|person| person.id.to_string() == id)
}

/// A page of ours to go back to. Anything else, such as another site, is the
/// first page.
fn ours(path: &str) -> &str {
    let safe = |b: u8| b.is_ascii_alphanumeric() || b"/-_".contains(&b);
    match path.starts_with("/view/") && path.bytes().all(safe) {
        true => path,
        false => "/",
    }
}

fn back(settings: &Web) -> String {
    format!("{}/signed-in", settings.url)
}

fn start(settings: &Web, door: &SignIn, request: &Request) -> Result<Answer> {
    // Only the browser that has the cookie can finish this, so nobody can be
    // signed in as someone else by following a link.
    let state = crate::secret()?;
    let to = ours(request.given("to").unwrap_or_default());
    let started = cookies::made(STARTED, &format!("{state} {to}"), &door.signs_with)?;
    let place = door.address(&settings.github, &state, &back(settings));
    Ok(Answer::To(place, vec![started]))
}

async fn finish(settings: &Web, door: &SignIn, request: &Request) -> Result<Answer> {
    let notice = |status, why: &str| {
        let done = pages::notice("Not signed in", why, Some("/sign-in"));
        Ok(Answer::Page(status, done))
    };
    let started = cookies::read(&request.cookies, STARTED, &door.signs_with);
    let started = started.as_deref().and_then(|both| both.split_once(' '));
    let Some((state, to)) = started else {
        return notice(400, "That took too long, or didn't start here.");
    };
    if request.given("state") != Some(state) {
        return notice(400, "That didn't start here.");
    }
    let Some(code) = request.given("code") else {
        return notice(403, "GitHub didn't say who you are.");
    };
    let (settings, asks, code) = (settings.clone(), door.clone(), code.to_string());
    let person = blocking(move || {
        let back = back(&settings);
        asks.who(&settings.github, &settings.api, &code, &back)
    });
    let person = match person.await? {
        Ok(person) => person,
        Err(why) => {
            println!("signing in: {}", String::from(why));
            return notice(502, "GitHub didn't say who you are.");
        }
    };
    if !door.people.iter().any(|p| p.id == person.id) {
        println!("not on the list: {} on GitHub, {}", person.login, person.id);
        return notice(403, "Your GitHub account isn't on this platform's list.");
    }
    println!("signed in: {} on GitHub, {}", person.login, person.id);
    let signed_in = cookies::made(SIGNED_IN, &person.id.to_string(), &door.signs_with)?;
    Ok(Answer::To(
        to.into(),
        vec![signed_in, cookies::none(STARTED)],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signing_in_leads_only_to_our_own_pages() {
        for good in ["/view/abc", "/view/abc/build-all"] {
            assert_eq!(ours(good), good);
        }
        for bad in [
            "",
            "//evil.test",
            "https://evil.test",
            "/view/../x",
            "/view/a b",
            "/sign-out",
        ] {
            assert_eq!(ours(bad), "/", "{bad}");
        }
    }
}
