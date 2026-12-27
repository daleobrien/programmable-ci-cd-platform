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
        settings.web = Some(Web {
            secret: self.secret.clone(),
            url: URL.into(),
            api: self.all.github.url.clone(),
            github: self.all.github.url.clone(),
        });
        Platform::new(&self.all.aws.config, settings)
    }

    async fn allow(&mut self, people: Value) {
        self.allow_to_press(people, json!([])).await;
    }

    async fn allow_to_press(&mut self, people: Value, operators: Value) {
        let secret = json!({
            "client_id": fake::CLIENT, "client_secret": fake::CLIENT_SECRET,
            "signs_with": "only we know this", "people": people,
            "operators": operators,
        });
        let secrets = aws_sdk_secretsmanager::Client::new(&self.all.aws.config);
        let put = secrets.put_secret_value().secret_id(&self.secret);
        put.secret_string(secret.to_string()).send().await.unwrap();
        self.function = self.fresh();
    }

    async fn ask(&self, route: &str, path: &str, cookies: &[String]) -> Got {
        self.send(route, path, cookies, "").await
    }

    /// As API Gateway would pass it on.
    async fn send(&self, route: &str, path: &str, cookies: &[String], form: &str) -> Got {
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        let decoded = |text: &str| text.replace("%2F", "/").replace("%3A", ":");
        let query: serde_json::Map<String, Value> = query
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .map(|(name, value)| (name.into(), decoded(value).into()))
            .collect();
        let mut parts = path.split('/').skip(2);
        let (first, second) = (parts.next(), parts.next().unwrap_or(""));
        use base64::Engine;
        let form = base64::engine::general_purpose::STANDARD.encode(form);
        let event = json!({
            "routeKey": route,
            "rawPath": path,
            "cookies": cookies,
            "queryStringParameters": query,
            "pathParameters": {
                "run": first, "job": second, "repository": first, "offer": second,
            },
            "body": form,
            "isBase64Encoded": true,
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
            _ if path == "/start" => "GET /start",
            _ if path.starts_with("/start/") => "GET /start/{repository}/{offer}",
            1 => "GET /",
            2 => "GET /view/{run}",
            _ => "GET /view/{run}/{job}",
        };
        self.ask(route, path, cookies).await
    }
}

impl Pages {
    /// Presses a button that a page has, with whatever else its form has.
    async fn press(&self, path: &str, button: &str, more: &str, cookies: &[String]) -> Got {
        let page = self.view(path, cookies).await.body;
        let end = page
            .find(button)
            .unwrap_or_else(|| panic!("{button}: {page}"));
        let form = &page[page[..end].rfind("<form").unwrap()..];
        let form = &form[..form.find("</form>").unwrap()];
        let value = |before: &str| {
            let after = form.split(before).nth(1)?;
            Some(after.split('"').next().unwrap().to_string())
        };
        let to = value("action=\"").unwrap();
        let mut sent = format!("token={}", value("name=\"token\" value=\"").unwrap());
        for name in ["repository", "pipeline"] {
            if let Some(value) = value(&format!("name=\"{name}\" value=\"")) {
                sent += &format!("&{name}={value}");
            }
        }
        if let Some(what) = value("name=\"do\" value=\"") {
            sent += &format!("&do={what}");
        }
        let route = match to.matches('/').count() {
            _ if to == "/start" => "POST /start",
            _ if to.starts_with("/start/") => "POST /start/{repository}/{offer}",
            1 => "POST /",
            2 => "POST /view/{run}",
            _ => "POST /view/{run}/{job}",
        };
        self.send(route, &to, cookies, &format!("{sent}{more}"))
            .await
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

/// Ann may press things, and Bob may only look.
async fn pressed() -> (Pages, Vec<String>, Vec<String>) {
    let mut pages = pages().await;
    let bob = ("bob".into(), 7, "admin".into());
    pages.all.github.state().people.push(bob);
    let people = json!([{ "id": 5, "login": "ann" }, { "id": 7, "login": "bob" }]);
    pages.allow_to_press(people, json!([5])).await;
    let ann = pages.ann().await;
    let bob = sent(&pages.sign_in("bob", "").await.cookies);
    (pages, ann, bob)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn only_an_operator_can_press_anything() {
    let (pages, ann, bob) = pressed().await;
    let all = &pages.all;
    all.look().await;
    all.push("main", &all.commit("1", &[ci()]));
    all.look().await;
    let run = all.runs().await[0]["run"].as_str().unwrap().to_string();
    let (of_run, of_job) = (format!("/view/{run}"), format!("/view/{run}/build"));

    // Bob sees everything but the buttons, and can't make up for that.
    for path in ["/", &of_run, &of_job] {
        let page = pages.view(path, &bob).await;
        assert_eq!(page.status, 200);
        assert!(!page.body.contains("name=\"token\""), "{}", page.body);
        assert!(!page.body.contains("/start"));
    }
    assert_eq!(pages.view("/start", &bob).await.status, 404);
    let page = pages.view(&of_run, &ann).await.body;
    let token = page.split("name=\"token\" value=\"").nth(1).unwrap();
    let token = token.split('"').next().unwrap();
    let posts = [
        ("POST /", "/", "do=pause"),
        ("POST /view/{run}", of_run.as_str(), "do=cancel"),
        ("POST /view/{run}/{job}", &of_job, "do=cancel"),
        ("POST /start", "/start", "repository=1&branch="),
        (
            "POST /start/{repository}/{offer}",
            "/start/1/a",
            "pipeline=ci",
        ),
    ];
    for (route, path, form) in posts {
        let theirs = format!("{form}&token={token}");
        for (cookies, form, status) in [
            (&[][..], theirs.as_str(), 401),
            (&bob, &theirs, 403),
            // As another site would send it: her cookie, and no token of hers.
            (&ann, form, 403),
            (&ann, &format!("{form}&token=AAAA"), 403),
        ] {
            let got = pages.send(route, path, cookies, form).await;
            assert_eq!(got.status, status, "{route} {form}");
        }
    }
    all.settle().await;
    assert_eq!(all.run(&run).await["cancelled_by"], Value::Null);
    let odd = format!("do=delete&token={token}");
    assert_eq!(pages.send("POST /", "/", &ann, &odd).await.status, 400);

    // It is hers to press.
    let got = pages.press("/", "Pause", "", &ann).await;
    assert_eq!((got.status, got.to.as_str()), (303, "/?asked=1"));
    all.settle().await;
    let home = pages.view("/?asked=1", &ann).await.body;
    assert!(
        home.contains("Paused.") && home.contains("Resume"),
        "{home}"
    );
    assert!(home.contains("content=\"2; url=/\""), "{home}");
    pages.press("/", "Resume", "", &ann).await;
    all.settle().await;
    assert!(!pages.view("/", &ann).await.body.contains("Paused."));

    // Taken off the list of those who may, while signed in.
    let mut pages = pages;
    let people = json!([{ "id": 5, "login": "ann" }]);
    pages.allow_to_press(people, json!([])).await;
    let pause = format!("do=pause&token={token}");
    assert_eq!(pages.send("POST /", "/", &ann, &pause).await.status, 403);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn a_run_is_cancelled_and_run_again_from_its_page() {
    let (pages, ann, _) = pressed().await;
    let all = &pages.all;
    all.look().await;
    all.push("main", &all.commit("1", &[ci()]));
    all.look().await;
    let run = all.runs().await[0]["run"].as_str().unwrap().to_string();
    let (of_run, of_job) = (format!("/view/{run}"), format!("/view/{run}/build"));

    all.end(&run, "build", "failed").await;
    all.settle().await;
    assert_eq!(all.run(&run).await["status"], "failed");
    let got = pages.press(&of_job, "Run again", "", &ann).await;
    assert_eq!(got.to, format!("{of_job}?asked=1"));
    all.settle().await;
    let there = all.run(&run).await;
    assert_eq!(there["status"], "active");
    assert_eq!(there["jobs"]["build"]["status"], "dispatched");
    assert_eq!(there["jobs"]["test"]["status"], "pending");

    pages.press(&of_run, "Cancel the run", "", &ann).await;
    all.settle().await;
    assert_eq!(all.run(&run).await["cancelled_by"], "ann on GitHub");
    let page = pages.view(&of_run, &ann).await.body;
    assert!(page.contains("Cancelled by ann on GitHub"), "{page}");
    assert!(!page.contains("Cancel the run"), "{page}");

    // Nothing starts again without its source.
    all.end(&run, "build", "failed").await;
    all.settle().await;
    assert_eq!(all.run(&run).await["status"], "cancelled");
    let list = all.s3().list_objects_v2().bucket(&all.aws.settings.bucket);
    let list = list.prefix("sources/").send().await.unwrap();
    for object in list.contents() {
        let delete = all.s3().delete_object().bucket(&all.aws.settings.bucket);
        delete.key(object.key().unwrap()).send().await.unwrap();
    }
    pages.press(&of_run, "Run again", "", &ann).await;
    all.settle().await;
    assert_eq!(all.run(&run).await["status"], "cancelled");
}

/// One to start by hand, with something to choose.
fn release() -> Value {
    let mut made = pipeline(|p| {
        p.on_request();
        let to = p.text_parameter("to", "Where to").choices(["test", "live"]);
        let many = p.integer_parameter("many", "How many").default(2);
        let job = p.job("send", Machine::linux(Arch::Any).cpus(4));
        job.timeout(minutes(10));
        job.run("a", sh("true").env("TO", &to).env("MANY", &many));
    });
    made["name"] = "release".into();
    made
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn a_pipeline_is_started_by_hand() {
    let (pages, ann, bob) = pressed().await;
    let all = &pages.all;
    all.push("main", &all.commit("1", &[ci(), release()]));
    all.push("bare", &all.commit_with("2", &[("which", "2")]));
    // What is there already starts nothing.
    all.look().await;
    assert!(all.runs().await.is_empty());

    let got = pages
        .press("/start", "See its pipelines", "&branch=", &ann)
        .await;
    let offer = got.to.clone();
    assert!(offer.starts_with("/start/1/"), "{offer}");
    assert_eq!(pages.view(&offer, &bob).await.status, 404);
    assert!(
        pages
            .view(&offer, &ann)
            .await
            .body
            .contains("Asking GitHub")
    );
    all.settle().await;
    let page = pages.view(&offer, &ann).await.body;
    for there in [
        "main <code>1111111",
        "Where to",
        "<option>live</option>",
        "value=\"2\"",
        "choose one",
    ] {
        assert!(page.contains(there), "{there}: {page}");
    }
    // `ci` is only for a push.
    assert!(!page.contains("Start ci"), "{page}");

    // What is wrong is said at once, and nothing starts.
    for (more, why) in [
        ("&parameter.to=", "has no default"),
        ("&parameter.to=moon", "must be one of"),
        ("&parameter.to=live&parameter.many=x", "whole number"),
        ("&parameter.to=live&parameter.other=1", "no parameter"),
    ] {
        let got = pages.press(&offer, "Start release", more, &ann).await;
        assert!(
            got.status == 400 && got.body.contains(why),
            "{more}: {}",
            got.body
        );
    }
    all.settle().await;
    assert!(all.runs().await.is_empty());

    // Another commit since then isn't what she was shown.
    all.push("main", &all.commit("3", &[]));
    let more = "&parameter.to=live&parameter.many=";
    let got = pages.press(&offer, "Start release", more, &ann).await;
    assert!(pages.view(&got.to, &ann).await.body.contains("Starting"));
    // Pressed twice, it's one run.
    let twice = pages.press(&offer, "Start release", more, &ann).await;
    assert_eq!(got.to, twice.to);
    all.settle().await;
    let runs = all.runs().await;
    assert_eq!(runs.len(), 1);
    let run = &runs[0];
    assert_eq!(run["commit"], "1".repeat(40));
    assert_eq!(run["parameters"], json!({ "to": "live", "many": 2 }));
    assert_eq!(run["submitted_by"], "ann on GitHub");
    assert_eq!(
        (&run["event"], &run["branch"]),
        (&json!("manual"), &json!("main"))
    );
    let there = pages.view(&got.to, &ann).await;
    let id = run["run"].as_str().unwrap();
    assert_eq!((there.status, there.to), (303, format!("/view/{id}")));
    let page = pages.view(&format!("/view/{id}"), &ann).await.body;
    assert!(page.contains("<li>to <code>live</code>"), "{page}");
    // GitHub shows it too.
    assert!(
        all.shows(&"1".repeat(40))
            .iter()
            .any(|c| c.contains("release"))
    );

    // Branches with nothing to start say so.
    for (branch, why) in [("bare", "no .pipe folder"), ("nope", "no such branch")] {
        let more = format!("&branch={branch}");
        let got = pages
            .press("/start", "See its pipelines", &more, &ann)
            .await;
        all.settle().await;
        let page = pages.view(&got.to, &ann).await.body;
        assert!(page.contains(why), "{page}");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn a_repositorys_limits_hold_for_what_is_started_by_hand() {
    let (pages, ann, _) = pressed().await;
    let all = &pages.all;
    all.push("main", &all.commit("1", &[release()]));
    all.look().await;
    let got = pages
        .press("/start", "See its pipelines", "&branch=main", &ann)
        .await;
    all.settle().await;
    let offer = got.to;
    all.allow(json!({ "cpus": 2 })).await;
    let more = "&parameter.to=live";
    let got = pages.press(&offer, "Start release", more, &ann).await;
    all.settle().await;
    let page = pages.view(&got.to, &ann).await.body;
    assert!(page.contains("the limit is 2"), "{page}");
    // Or once it's turned off.
    all.allow(json!({ "enabled": false })).await;
    let more = "&parameter.to=test";
    let got = pages.press(&offer, "Start release", more, &ann).await;
    all.settle().await;
    let page = pages.view(&got.to, &ann).await.body;
    assert!(page.contains("turned off"), "{page}");
    assert!(
        !pages
            .view("/start", &ann)
            .await
            .body
            .contains("someone/thing")
    );
    // One that isn't connected can't be chosen at all.
    let start = pages
        .view(&offer.replace("/start/1/", "/start/2/"), &ann)
        .await;
    assert_eq!(start.status, 404);
    assert!(all.runs().await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a stand-in for AWS"]
async fn only_the_default_branch_gets_secrets_by_hand() {
    let (pages, ann, _) = pressed().await;
    let all = &pages.all;
    let mut made = pipeline(|p| {
        p.on_request();
        let key = p.secret("deploy-key", "Lets it publish");
        let job = p.job("send", Machine::linux(Arch::Any));
        job.run("a", sh("true").env("KEY", &key));
    });
    made["name"] = "release".into();
    all.push("main", &all.commit("1", &[made.clone()]));
    all.push("side", &all.commit("2", &[made]));
    all.look().await;
    for (branch, status) in [
        ("", "dispatched"),
        ("main", "dispatched"),
        ("side", "failed"),
    ] {
        let more = format!("&branch={branch}");
        let got = pages
            .press("/start", "See its pipelines", &more, &ann)
            .await;
        all.settle().await;
        let got = pages.press(&got.to, "Start release", "", &ann).await;
        all.settle().await;
        let run = got.to.split("run=").nth(1).unwrap();
        assert_eq!(
            all.run(run).await["jobs"]["send"]["status"],
            status,
            "{branch}"
        );
    }
}
