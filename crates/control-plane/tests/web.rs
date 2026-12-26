//! The pages that people look at. `lifecycle.rs` says what this needs.

#[allow(dead_code, reason = "each test uses some of it")]
mod connected;
#[path = "../../github/tests/fake/mod.rs"]
mod fake;
mod stand_in;

use connected::{Connected, just_connected};
use control_plane::{Platform, Web};
use pipeline_api::*;
use serde_json::{Value, json};
use stand_in::{LIMITS, pipeline};

const URL: &str = "https://pages.test";

struct Pages {
    all: Connected,
    function: Platform,
    secret: String,
}

/// A page as a browser gets it.
struct Got {
    status: u64,
    body: String,
    to: String,
    cookies: Vec<String>,
}

fn ci() -> Value {
    let mut made = pipeline(|p| {
        p.on_push(["main"]);
        let job = |name: &str| {
            let job = p.job(name, Machine::linux(Arch::Any).cpus(4));
            job.timeout(minutes(10)).run("a", "true");
            job
        };
        let build = job("build");
        job("test").needs(&build);
    });
    made["name"] = "ci".into();
    made
}

/// Pages that Ann may look at.
async fn pages() -> Pages {
    let all = just_connected(LIMITS).await;
    all.github.state().people = vec![
        ("ann".into(), 5, "read".into()),
        ("eve".into(), 6, "admin".into()),
    ];
    let secrets = aws_sdk_secretsmanager::Client::new(&all.aws.config);
    let secret = secrets.create_secret();
    let secret = secret.name(format!("{}-web", all.aws.settings.bucket));
    let secret = secret.send().await.unwrap().arn.unwrap();
    let pages = Pages {
        function: Platform::new(&all.aws.config, all.aws.settings.clone()),
        all,
        secret,
    };
    let mut pages = pages;
    pages.function = pages.fresh();
    pages
}

impl Pages {
    /// The function as it starts, which remembers nothing.
    fn fresh(&self) -> Platform {
        let mut settings = self.all.aws.settings.clone();
        settings.machines = None;
        settings.queue = String::new();
        settings.looks = String::new();
        settings.web = Some(Web {
            secret: self.secret.clone(),
            url: URL.into(),
            api: self.all.github.url.clone(),
            github: self.all.github.url.clone(),
        });
        Platform::new(&self.all.aws.config, settings)
    }

    async fn allow(&mut self, people: Value) {
        let secret = json!({
            "client_id": fake::CLIENT, "client_secret": fake::CLIENT_SECRET,
            "signs_with": "only we know this", "people": people,
        });
        let secrets = aws_sdk_secretsmanager::Client::new(&self.all.aws.config);
        let put = secrets.put_secret_value().secret_id(&self.secret);
        put.secret_string(secret.to_string()).send().await.unwrap();
        self.function = self.fresh();
    }

    /// As API Gateway would pass it on.
    async fn ask(&self, route: &str, path: &str, cookies: &[String]) -> Got {
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        let decoded = |text: &str| text.replace("%2F", "/").replace("%3A", ":");
        let query: serde_json::Map<String, Value> = query
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .map(|(name, value)| (name.into(), decoded(value).into()))
            .collect();
        let mut parts = path.split('/').skip(2);
        let event = json!({
            "routeKey": route,
            "rawPath": path,
            "cookies": cookies,
            "queryStringParameters": query,
            "pathParameters": { "run": parts.next(), "job": parts.next().unwrap_or("") },
        });
        let mut event = event;
        if event["pathParameters"]["run"].is_null() {
            event.as_object_mut().unwrap().remove("pathParameters");
        }
        let answer = self.function.handle("web", event).await.unwrap();
        let headers = &answer["headers"];
        assert_eq!(headers["cache-control"], "no-store");
        let policy = headers["content-security-policy"].as_str().unwrap();
        assert!(policy.starts_with("default-src 'none'") && !policy.contains("script"));
        let cookies = answer["cookies"].as_array().into_iter().flatten();
        Got {
            status: answer["statusCode"].as_u64().unwrap(),
            body: answer["body"].as_str().unwrap().into(),
            to: headers["location"].as_str().unwrap_or_default().into(),
            cookies: cookies.map(|c| c.as_str().unwrap().into()).collect(),
        }
    }

    /// Goes to a page and back through GitHub, as this person.
    async fn sign_in(&self, login: &str, path: &str) -> Got {
        let started = self
            .ask("GET /sign-in", &format!("/sign-in?to={path}"), &[])
            .await;
        assert_eq!(started.status, 303);
        let kept = sent(&started.cookies);
        let state = started.to.split("state=").nth(1).unwrap();
        let state = state.split('&').next().unwrap();
        let code = format!("code{login}");
        let codes = |code: String| self.all.github.state().codes.insert(code, login.into());
        codes(code.clone());
        let back = format!("/signed-in?code={code}&state={state}");
        self.ask("GET /signed-in", &back, &kept).await
    }

    async fn ann(&self) -> Vec<String> {
        let got = self.sign_in("ann", "").await;
        assert_eq!((got.status, got.to.as_str()), (303, "/"), "{}", got.body);
        sent(&got.cookies)
    }

    async fn view(&self, path: &str, cookies: &[String]) -> Got {
        let route = match path.split('?').next().unwrap().matches('/').count() {
            1 => "GET /",
            2 => "GET /view/{run}",
            _ => "GET /view/{run}/{job}",
        };
        self.ask(route, path, cookies).await
    }
}

/// The cookies that a browser would send back.
fn sent(cookies: &[String]) -> Vec<String> {
    let kept = cookies.iter().filter(|c| !c.contains("Max-Age=0"));
    for cookie in cookies {
        assert!(cookie.starts_with("__Host-"), "{cookie}");
        assert!(
            cookie.ends_with("Secure; HttpOnly; SameSite=Lax"),
            "{cookie}"
        );
    }
    kept.map(|c| c.split(';').next().unwrap().into()).collect()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn only_people_on_the_list_get_in() {
    let mut pages = pages().await;
    // Nobody has said who may yet.
    assert_eq!(pages.view("/", &[]).await.status, 503);
    pages.allow(json!([{ "id": 5, "login": "ann" }])).await;

    // Whether a page is there is nobody's business.
    let run = "0".repeat(32);
    for path in ["/", &format!("/view/{run}"), &format!("/view/{run}/build")] {
        let got = pages.view(path, &[]).await;
        assert_eq!(got.status, 401, "{path}");
        assert!(got.body.contains("Sign in with GitHub"));
    }
    let ann = pages.ann().await;
    let got = pages.view("/", &ann).await;
    assert_eq!(got.status, 200);
    assert!(got.body.contains("ann") && got.body.contains("There are no runs yet"));
    assert_eq!(pages.view(&format!("/view/{run}"), &ann).await.status, 404);
    // It goes back to where it started, if that's ours.
    let place = format!("%2Fview%2F{run}");
    assert_eq!(
        pages.sign_in("ann", &place).await.to,
        format!("/view/{run}")
    );
    assert_eq!(
        pages.sign_in("ann", "https%3A%2F%2Fevil.test").await.to,
        "/"
    );

    // An admin of the repository, and not on the list.
    let got = pages.sign_in("eve", "").await;
    assert_eq!(got.status, 403);
    assert!(sent(&got.cookies).is_empty());

    let out = pages.ask("POST /sign-out", "/sign-out", &ann).await;
    assert!(out.cookies[0].contains("Max-Age=0"));

    // Taken off the list, while signed in.
    pages.allow(json!([{ "id": 6, "login": "ann" }])).await;
    assert_eq!(pages.view("/", &ann).await.status, 401);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn nobody_is_signed_in_by_a_link() {
    let mut pages = pages().await;
    pages.allow(json!([{ "id": 5, "login": "ann" }])).await;
    let code = |name: &str| {
        let mut state = pages.all.github.state();
        state.codes.insert(name.into(), "ann".into());
    };
    let started = pages.ask("GET /sign-in", "/sign-in", &[]).await;
    let kept = sent(&started.cookies);
    let state = started.to.split("state=").nth(1).unwrap();
    let state = state.split('&').next().unwrap().to_string();
    code("one");
    // Without the cookie, with another's state, or with none.
    for (path, cookies) in [
        (format!("/signed-in?code=one&state={state}"), &[][..]),
        ("/signed-in?code=one&state=other".into(), &kept),
        ("/signed-in?code=one".into(), &kept),
    ] {
        let got = pages.ask("GET /signed-in", &path, cookies).await;
        assert_eq!(got.status, 400, "{path}");
        assert!(got.cookies.is_empty());
    }
    // None of those got as far as GitHub.
    assert_eq!(pages.all.github.state().codes.len(), 1);
    let refused = format!("/signed-in?error=access_denied&state={state}");
    let got = pages.ask("GET /signed-in", &refused, &kept).await;
    assert_eq!(got.status, 403);
    let wrong = format!("/signed-in?code=wrong&state={state}");
    let got = pages.ask("GET /signed-in", &wrong, &kept).await;
    assert_eq!(got.status, 502);
    // What starts signing in isn't being signed in.
    assert_eq!(pages.view("/", &kept).await.status, 401);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn a_run_can_be_watched() {
    let mut pages = pages().await;
    pages.allow(json!([{ "id": 5, "login": "ann" }])).await;
    let ann = pages.ann().await;
    let all = &pages.all;
    all.look().await;
    all.push("main", &all.commit("1", &[ci()]));
    all.look().await;
    let run = all.runs().await[0]["run"].as_str().unwrap().to_string();

    let home = pages.view("/", &ann).await.body;
    for there in [
        "someone/thing main",
        "1111111",
        "● running",
        "ci",
        "4 <small>of 16",
    ] {
        assert!(home.contains(there), "{there}: {home}");
    }
    // It asks for itself again.
    assert!(home.contains("http-equiv=\"refresh\""));
    let page = pages.view(&format!("/view/{run}"), &ann).await.body;
    for there in [
        "● starting a machine",
        "○ waiting",
        "<svg",
        &format!("https://github.com/someone/thing/commit/{}", "1".repeat(40)),
    ] {
        assert!(page.contains(there), "{there}: {page}");
    }
    let log = pages.view(&format!("/view/{run}/build"), &ann).await.body;
    assert!(log.contains("It hasn't printed anything"), "{log}");
    assert_eq!(
        pages.view(&format!("/view/{run}/nope"), &ann).await.status,
        404
    );

    // Whatever a job prints is only text.
    let bad = "<script>alert(1)</script> \u{1b}[31mred\u{1b}[0m & \"more\"";
    all.print(&run, "build", &["first", bad]).await;
    all.end(&run, "build", "failed").await;
    all.settle().await;
    let log = pages.view(&format!("/view/{run}/build"), &ann).await.body;
    let safe = "first\n&lt;script&gt;alert(1)&lt;/script&gt; red &amp; &quot;more&quot;\n";
    assert!(log.contains(safe), "{log}");
    assert!(log.contains("&#39;a&#39; exited with 1"), "{log}");
    // All over, so there is nothing to ask again for.
    let page = pages.view(&format!("/view/{run}"), &ann).await.body;
    assert!(
        page.contains("✗ failed") && page.contains("– skipped"),
        "{page}"
    );
    assert!(!page.contains("http-equiv") && !log.contains("http-equiv"));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn nothing_that_is_given_gets_into_a_page_as_html() {
    let mut pages = pages().await;
    pages.allow(json!([{ "id": 5, "login": "ann" }])).await;
    let ann = pages.ann().await;
    let bad = "\"><img src=x onerror=alert(1)>'";
    let body = json!({
        "idempotency_key": "1", "pipeline": ci(), "commit": "1".repeat(40),
        "branch": bad, "project": format!("github.com/{bad}"),
    });
    let event = json!({
        "routeKey": "POST /runs", "body": body.to_string(),
        "requestContext": { "authorizer": { "iam": { "userArn": bad } } },
    });
    let api = &pages.all.aws.platform;
    let answer = api.handle("api", event).await.unwrap();
    let made: Value = serde_json::from_str(answer["body"].as_str().unwrap()).unwrap();
    let run = made["run"].as_str().unwrap();
    for path in ["/", &format!("/view/{run}"), &format!("/view/{run}/build")] {
        let page = pages.view(path, &ann).await.body;
        assert!(
            !page.contains("<img") && !page.contains(bad),
            "{path}: {page}"
        );
    }
    let page = pages.view(&format!("/view/{run}"), &ann).await.body;
    assert!(page.contains("&quot;&gt;&lt;img src=x"), "{page}");
    // What only the caller says isn't made a link.
    assert!(!page.contains("href=\"https://github.com"));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn every_run_is_listed_the_newest_first() {
    let mut pages = pages().await;
    pages.allow(json!([{ "id": 5, "login": "ann" }])).await;
    let api = &pages.all.aws.platform;
    let caller = json!({ "authorizer": { "iam": { "userArn": "someone" } } });
    let mut made = Vec::new();
    for n in 0..53 {
        let body = json!({
            "idempotency_key": n.to_string(), "pipeline": ci(), "commit": "1".repeat(40),
        });
        let event = json!({
            "routeKey": "POST /runs", "body": body.to_string(), "requestContext": caller,
        });
        let answer = api.handle("api", event).await.unwrap();
        let run: Value = serde_json::from_str(answer["body"].as_str().unwrap()).unwrap();
        made.push(run["run"].as_str().unwrap().to_string());
    }
    let list = async |after: Option<&str>| -> Value {
        let mut event = json!({ "routeKey": "GET /runs", "requestContext": caller });
        if let Some(after) = after {
            event["queryStringParameters"] = json!({ "after": after });
        }
        let answer = api.handle("api", event).await.unwrap();
        serde_json::from_str(answer["body"].as_str().unwrap()).unwrap()
    };
    let first = list(None).await;
    let rest = list(first["next"].as_str()).await;
    assert_eq!(first["runs"].as_array().unwrap().len(), 50);
    assert_eq!(rest["next"], Value::Null);
    let both = [&first["runs"], &rest["runs"]];
    let both = both.iter().flat_map(|runs| runs.as_array().unwrap());
    let both: Vec<&Value> = both.collect();
    let times: Vec<&str> = both
        .iter()
        .map(|r| r["created"].as_str().unwrap())
        .collect();
    assert!(times.is_sorted_by(|a, b| a >= b), "{times:?}");
    let mut found: Vec<&str> = both.iter().map(|r| r["run"].as_str().unwrap()).collect();
    found.sort_unstable();
    made.sort_unstable();
    assert_eq!(found, made);
    assert!(list(Some("nonsense")).await["errors"].is_array());

    // The page has the same way on.
    let ann = pages.ann().await;
    let home = pages.view("/", &ann).await.body;
    let next = home.split("/?after=").nth(1).unwrap();
    let next = next.split('"').next().unwrap();
    let older = pages.view(&format!("/?after={next}"), &ann).await;
    assert_eq!(older.body.matches("<tr><td>").count(), 23);
    assert_eq!(pages.view("/?after=nonsense", &ann).await.status, 404);
}
