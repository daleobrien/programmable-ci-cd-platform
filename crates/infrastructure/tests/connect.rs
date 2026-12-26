//! Connecting to GitHub, with stand-ins for it, a browser and the `aws`
//! command.

#[path = "../../github/tests/fake/mod.rs"]
mod fake;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, ChildStderr, Command, Stdio};

use fake::GitHub;
use serde_json::Value;

struct World {
    github: GitHub,
    folder: PathBuf,
}

/// An `aws` that keeps the secret in a file, and notes what it's asked.
const AWS: &str = r#"#!/bin/sh
cd "$(dirname "$0")"
echo "$*" >> log
case "$*" in
    sts*) echo 111122223333;;
    *OutputKey*PipeGitHubKey*) echo the-secret;;
    *OutputKey*PipeGitHubHook*) echo the-hook;;
    *OutputKey*PipeWebSignIn*) echo the-web;;
    *OutputKey*Url*) echo https://the-api;;
    *OutputKey*Table*) echo the-table;;
    *get-item*) if [ -e settings ]; then cat settings; else echo None; fi;;
    *put-item*) echo "$4" > item;;
    *describe-secret*the-web*) if [ -e web ]; then echo '{"1":["AWSCURRENT"]}'; else echo None; fi;;
    *describe-secret*) if [ -e secret ]; then echo '{"1":["AWSCURRENT"]}'; else echo None; fi;;
    *get-secret-value*the-web*) cat web;;
    *get-secret-value*) cat secret;;
    *list-secrets*DeletedDate*) k=${5##*Values=}; grep -h "^$k	" jobs gone 2>/dev/null || true;;
    *list-secrets*) k=${4##*Values=}; cut -f1 jobs 2>/dev/null | grep "^$k" || true;;
    *create-secret*) printf '%s\tNone\n' "$4" >> jobs; cat > value;;
    *restore-secret*) printf '%s\tNone\n' "$4" >> jobs; rm gone;;
    *delete-secret*) grep -v "^$4	" jobs > left; mv left jobs; printf '%s\t2026-12-26\n' "$4" > gone;;
    *put-secret-value*pipe/*) cat > value; echo 1;;
    *put-secret-value*the-hook*) cat > hook; echo 1;;
    *put-secret-value*the-web*) cat > web; echo 1;;
    *put-secret-value*) cat > secret; echo 1;;
esac
"#;

impl World {
    fn new(name: &str) -> Self {
        let folder =
            std::env::temp_dir().join(format!("pipe-connect-{}-{name}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("aws"), AWS).unwrap();
        fs::set_permissions(folder.join("aws"), fs::Permissions::from_mode(0o755)).unwrap();
        let github = GitHub::new();
        github.state().repositories = vec![(1, "someone/thing".into())];
        Self { github, folder }
    }

    /// Asks for a repository's settings, or changes them.
    fn repository(&self, arguments: &[&str]) -> (bool, String) {
        let path = std::env::var("PATH").unwrap();
        let ran = Command::new(env!("CARGO_BIN_EXE_pipe-aws"))
            .args(["repository", "--account", "111122223333"])
            .args(arguments)
            .env("PATH", format!("{}:{path}", self.folder.display()))
            .output()
            .unwrap();
        let said = [ran.stdout, ran.stderr].concat();
        (ran.status.success(), String::from_utf8(said).unwrap())
    }

    /// Says who may look at the pages, with `given` pasted in.
    fn web(&self, arguments: &[&str], given: &str) -> (bool, String) {
        let path = std::env::var("PATH").unwrap();
        let (api, web) = (&self.github.url, &self.github.url);
        let mut child = Command::new(env!("CARGO_BIN_EXE_pipe-aws"))
            .args(["web", "--account", "111122223333"])
            .args(["--github-api", api, "--github-web", web])
            .args(arguments)
            .env("PATH", format!("{}:{path}", self.folder.display()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // It may have ended without reading any.
        let _ = child.stdin.take().unwrap().write_all(given.as_bytes());
        let ended = child.wait_with_output().unwrap();
        let said = [ended.stdout, ended.stderr].concat();
        (ended.status.success(), String::from_utf8(said).unwrap())
    }

    /// Gives a secret for jobs, or asks which there are.
    fn job_secret(&self, arguments: &[&str], given: &str) -> (bool, String) {
        let path = std::env::var("PATH").unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_pipe-aws"))
            .args(["secret", "--account", "111122223333"])
            .args(arguments)
            .env("PATH", format!("{}:{path}", self.folder.display()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // It may have ended without reading any.
        let _ = child.stdin.take().unwrap().write_all(given.as_bytes());
        let ended = child.wait_with_output().unwrap();
        let said = [ended.stdout, ended.stderr].concat();
        (ended.status.success(), String::from_utf8(said).unwrap())
    }

    fn start(&self, arguments: &[&str]) -> (Child, BufReader<ChildStderr>) {
        let path = std::env::var("PATH").unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_pipe-aws"))
            .args(["github", "--account", "111122223333"])
            .args([
                "--github-api",
                &self.github.url,
                "--github-web",
                &self.github.url,
            ])
            .args(arguments)
            .env("PATH", format!("{}:{path}", self.folder.display()))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let said = BufReader::new(child.stderr.take().unwrap());
        (child, said)
    }

    fn secret(&self) -> Value {
        serde_json::from_str(&fs::read_to_string(self.folder.join("secret")).unwrap()).unwrap()
    }

    fn log(&self) -> String {
        fs::read_to_string(self.folder.join("log")).unwrap_or_default()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.folder);
    }
}

fn line(said: &mut impl BufRead) -> String {
    let mut line = String::new();
    said.read_line(&mut line).unwrap();
    line
}

/// Whether it worked, and what it printed at the end.
fn end(child: Child, said: &mut impl BufRead) -> (bool, String) {
    let mut rest = String::new();
    said.read_to_string(&mut rest).unwrap();
    let ended = child.wait_with_output().unwrap();
    rest += &String::from_utf8(ended.stdout).unwrap();
    (ended.status.success(), rest)
}

/// Asks for a page as a browser would, but goes nowhere by itself.
fn get(url: &str, host: Option<&str>) -> (u16, String, Option<String>) {
    let agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .build()
        .new_agent();
    let mut get = agent.get(url);
    if let Some(host) = host {
        get = get.header("host", host);
    }
    let mut answer = get.call().unwrap();
    let to = answer.headers().get("location");
    let to = to.map(|to| to.to_str().unwrap().to_string());
    let status = answer.status().as_u16();
    (status, answer.body_mut().read_to_string().unwrap(), to)
}

#[test]
fn an_app_is_approved_and_its_key_kept_out_of_sight() {
    let world = World::new("new");
    // As GitHub's page suggests: everything.
    let two = vec![(1, "someone/thing".into()), (2, "someone/private".into())];
    world.github.state().repositories = two;
    let (child, mut said) = world.start(&["--repository", "Someone/Thing"]);
    let first = line(&mut said);
    let page = first.split_whitespace().nth(1).unwrap().to_string();
    assert!(page.starts_with("http://localhost:"), "{first}");

    // Another site can't use the browser to get at it.
    assert_eq!(get(&page, Some("evil.example")).0, 403);
    let (status, text, _) = get(&page, None);
    assert_eq!(status, 200);
    assert!(text.contains("<li><b>Someone/Thing</b></li>"));
    let state = text.split("apps/new?state=").nth(1).unwrap();
    let state = state.split('"').next().unwrap();
    let manifest = text.split("name=\"manifest\" value=\"").nth(1).unwrap();
    let manifest = manifest.split('"').next().unwrap().replace("&quot;", "\"");
    let manifest: Value = serde_json::from_str(&manifest).unwrap();
    assert_eq!(manifest["public"], false);
    assert_eq!(manifest["hook_attributes"]["url"], "https://the-api/github");
    let mut writes = manifest["default_permissions"].as_object().unwrap().iter();
    assert!(writes.all(|(what, may)| may == "read" || what == "checks"));

    assert_eq!(
        get(&format!("{page}/created?code=goodcode&state=no"), None).0,
        403
    );
    assert_eq!(get(&format!("{page}/created?code=goodcode"), None).0, 403);
    let back = format!("{page}/created?code={}&state={state}", fake::CODE);
    let (status, _, to) = get(&back, None);
    assert_eq!(status, 302);
    let to = to.unwrap();
    assert!(to.ends_with("/apps/pipe-someone/installations/new"), "{to}");

    assert_eq!(
        line(&mut said),
        "made pipe-someone, and kept its key in AWS\n"
    );
    let wrong = line(&mut said);
    assert!(
        wrong.contains("can see someone/private, which you didn't name"),
        "{wrong}"
    );
    // Nothing would be done for any repository yet.
    assert_eq!(world.secret()["installed"], Value::Null);
    world.github.state().repositories.pop();
    let (worked, rest) = end(child, &mut said);
    assert!(worked, "{rest}");
    assert_eq!(rest, "pipe-someone can see only someone/thing\n");

    let kept = world.secret();
    assert_eq!(kept["key"], world.github.key);
    assert_eq!(kept["installed"]["repositories"][0]["id"], 1);
    // GitHub signs with what the platform checks with.
    let hook = fs::read_to_string(world.folder.join("hook")).unwrap();
    assert_eq!(hook.len(), 48);
    let set = world.github.state().hook.clone();
    assert_eq!(
        (&set["secret"], &set["insecure_ssl"]),
        (&hook.clone().into(), &"0".into())
    );
    assert_eq!(set["url"], "https://the-api/github");
    assert_eq!(set["content_type"], "json");
    assert!(!world.log().contains(&hook) && !rest.contains(&hook));
    // Not among the arguments, which any program can see.
    let log = world.log();
    assert!(
        !log.contains("PRIVATE") && log.contains("file:///dev/stdin"),
        "{log}"
    );
}

/// Leaves an App there, as though it had been made before.
fn connected(name: &str) -> World {
    let world = World::new(name);
    let kept = serde_json::json!({
        "app": fake::APP, "slug": "pipe-someone", "key": world.github.key, "installed": null,
    });
    fs::write(world.folder.join("secret"), kept.to_string()).unwrap();
    world
}

#[test]
fn the_same_app_is_used_again() {
    let world = connected("again");
    let two = vec![(1, "someone/thing".into()), (2, "someone/other".into())];
    world.github.state().repositories = two;
    let both = [
        "--repository",
        "someone/thing",
        "--repository",
        "someone/other",
    ];
    let (child, mut said) = world.start(&both);
    let (worked, said) = end(child, &mut said);
    assert!(worked, "{said}");
    assert_eq!(
        said,
        "pipe-someone can see only someone/thing, someone/other\n"
    );
    let installed = &world.secret()["installed"];
    assert_eq!(installed["repositories"].as_array().unwrap().len(), 2);
}

#[test]
fn it_waits_to_be_installed_where_it_is_wanted() {
    let world = connected("waits");
    world.github.state().installed = false;
    let (child, mut said) = world.start(&["--repository", "someone/other"]);
    let wrong = line(&mut said);
    assert!(wrong.contains("isn't installed on someone yet"), "{wrong}");
    world.github.state().installed = true;
    let wrong = line(&mut said);
    let expect = "it can't see someone/other, and can see someone/thing, which you didn't name";
    assert!(wrong.contains(expect), "{wrong}");
    world.github.state().repositories = vec![(2, "someone/other".into())];
    let (worked, said) = end(child, &mut said);
    assert!(worked, "{said}");
}

#[test]
fn an_app_that_is_gone_is_not_waited_for() {
    let world = connected("gone");
    world.github.state().fails_with = Some(404);
    let (child, mut said) = world.start(&["--repository", "someone/thing"]);
    let (worked, said) = end(child, &mut said);
    assert!(!worked);
    assert!(said.contains("use --new"), "{said}");
}

#[test]
fn what_cannot_be_right_is_refused_before_anything_is_asked() {
    let world = World::new("wrong");
    for (names, why) in [
        (&["thing"][..], "isn't a repository"),
        (&["a/b/../c"], "isn't a repository"),
        (&["a/b", "c/d"], "must all have the same owner"),
    ] {
        let names: Vec<&str> = names.iter().flat_map(|n| ["--repository", n]).collect();
        let (child, mut said) = world.start(&names);
        let (worked, said) = end(child, &mut said);
        assert!(!worked && said.contains(why), "{said}");
    }
    assert_eq!(world.log(), "");
}

#[test]
fn a_repositorys_settings_are_kept_unless_changed() {
    let world = connected("settings");
    let (worked, said) = world.repository(&["someone/thing"]);
    assert!(!worked);
    assert!(said.contains("there is no App yet"), "{said}");
    let mut kept = world.secret();
    kept["installed"] = serde_json::json!({
        "id": 70, "repositories": [{ "id": 1, "full_name": "someone/thing" }],
    });
    fs::write(world.folder.join("secret"), kept.to_string()).unwrap();

    let (worked, said) = world.repository(&["someone/other"]);
    assert!(!worked && said.contains("isn't installed on someone/other"));
    // Looking changes nothing.
    let (worked, said) = world.repository(&["Someone/Thing"]);
    assert!(worked, "{said}");
    let expect = "someone/thing: on\nat once: 4 jobs, 16 CPUs\n\
                  longest timeout: 2 hours\nleft out: nothing\n";
    assert_eq!(said, expect);
    assert!(!world.folder.join("item").exists());

    let change = ["someone/thing", "--max-cpus", "96", "--leave-out", "ci.mac"];
    let (worked, said) = world.repository(&change);
    assert!(worked, "{said}");
    let item = fs::read_to_string(world.folder.join("item")).unwrap();
    let item: Value = serde_json::from_str(&item).unwrap();
    assert_eq!(
        (&item["pk"]["S"], &item["sk"]["S"]),
        (&"REPO#1".into(), &"SETTINGS".into())
    );
    let note = item["note"]["S"].as_str().unwrap();
    fs::write(world.folder.join("settings"), note).unwrap();
    let (_, said) = world.repository(&["someone/thing", "--off"]);
    let expect = "someone/thing: off\nat once: 4 jobs, 96 CPUs\n\
                  longest timeout: 2 hours\nleft out: ci.mac\n";
    assert_eq!(said, expect);
    let (worked, said) = world.repository(&["someone/thing", "--leave-out", "mac"]);
    assert!(!worked && said.contains("isn't a job"), "{said}");
}

#[test]
fn only_those_named_can_look_at_the_pages() {
    let world = World::new("web");
    let people = [("ann", 5), ("bob", 6)].map(|(name, id)| (name.into(), id, "read".into()));
    world.github.state().people = people.into();
    let (good, said) = world.web(&["--person", "ann"], fake::CLIENT_SECRET);
    assert!(!good && said.contains("there is no App yet"), "{said}");

    let kept = serde_json::json!({
        "app": fake::APP, "slug": "pipe-someone", "key": world.github.key,
        "installed": { "id": 70, "repositories": [{ "id": 1, "full_name": "someone/thing" }] },
    });
    fs::write(world.folder.join("secret"), kept.to_string()).unwrap();
    let (good, said) = world.web(&["--person", "nobody"], fake::CLIENT_SECRET);
    assert!(!good && said.contains("nobody"), "{said}");
    let (good, said) = world.web(&["--person", "ann"], "what's this, then? no secret");
    assert!(!good && !said.contains("then? no"), "{said}");
    assert!(!world.folder.join("web").exists());

    let (good, said) = world.web(
        &["--person", "ann"],
        &format!(
            "\n*****1234567\n{}\n{}\n",
            "a".repeat(40),
            fake::CLIENT_SECRET
        ),
    );
    assert!(good, "{said}");
    // A mistake is explained, and can be put right.
    assert!(said.contains("generate a new one; try again"), "{said}");
    assert!(
        said.contains("GitHub says that isn't a client secret of this App; try again"),
        "{said}"
    );
    assert!(said.contains("settings/apps/pipe-someone"), "{said}");
    assert!(said.contains(fake::CLIENT), "{said}");
    assert!(said.contains("https://the-api/signed-in"), "{said}");
    let web = || -> Value {
        serde_json::from_str(&fs::read_to_string(world.folder.join("web")).unwrap()).unwrap()
    };
    let first = web();
    assert_eq!(first["client_id"], fake::CLIENT);
    assert_eq!(first["client_secret"], fake::CLIENT_SECRET);
    assert_eq!(
        first["people"],
        serde_json::json!([{ "id": 5, "login": "ann" }])
    );
    // Neither secret was shown, nor given to a program where others can see.
    let signs_with = first["signs_with"].as_str().unwrap();
    assert!(signs_with.len() >= 32);
    for hidden in [fake::CLIENT_SECRET, signs_with] {
        assert!(!said.contains(hidden) && !world.log().contains(hidden));
    }

    // It isn't asked for again, and whoever isn't named is taken off.
    let (good, said) = world.web(&["--person", "bob"], "");
    assert!(good, "{said}");
    let second = web();
    assert_eq!(
        second["people"],
        serde_json::json!([{ "id": 6, "login": "bob" }])
    );
    assert_eq!(second["client_secret"], first["client_secret"]);
    assert_eq!(second["signs_with"], first["signs_with"]);

    // Looking is all that they may do, unless it's said that they may more.
    assert_eq!(second["operators"], serde_json::json!([]));
    assert!(said.contains("none of them can press anything"), "{said}");
    let both = ["--person", "bob", "--person", "ann", "--operator", "ann"];
    let (good, said) = world.web(&both, "");
    assert!(good && said.contains("ann can also start"), "{said}");
    let third = web();
    assert_eq!(third["operators"], serde_json::json!([5]));
    assert_eq!(third["people"].as_array().unwrap().len(), 2);
    let (good, _) = world.web(&[], "");
    assert!(!good);

    // One that has been deleted on GitHub is asked for again.
    let mut deleted = second;
    deleted["client_secret"] = "b".repeat(40).into();
    fs::write(world.folder.join("web"), deleted.to_string()).unwrap();
    let (good, said) = world.web(&["--person", "ann"], fake::CLIENT_SECRET);
    assert!(good, "{said}");
    assert_eq!(web()["client_secret"], fake::CLIENT_SECRET);
}

#[test]
fn a_secret_for_jobs_is_given_and_removed() {
    let world = World::new("job-secrets");
    let kept = serde_json::json!({
        "app": 1, "slug": "pipe-someone", "key": "k",
        "installed": { "id": 2, "repositories": [{ "id": 7, "full_name": "someone/thing" }] },
    });
    fs::write(world.folder.join("secret"), kept.to_string()).unwrap();
    let value = || fs::read_to_string(world.folder.join("value")).unwrap();
    let thing = "someone/thing";
    let none = "someone/thing has no secrets\n";
    assert_eq!(world.job_secret(&[thing], ""), (true, none.into()));

    let set = [thing, "--set", "deploy-key"];
    let has = (true, "someone/thing has: deploy-key\n".to_string());
    assert_eq!(world.job_secret(&set, "line one\nline two\n"), has);
    assert_eq!(value(), "line one\nline two");
    assert_eq!(world.job_secret(&set, "a new one"), has);
    assert_eq!(value(), "a new one");
    let (good, said) = world.job_secret(&set, " \n");
    assert!(!good && said.contains("no value was given"), "{said}");
    assert_eq!(value(), "a new one");

    let remove = [thing, "--remove", "deploy-key"];
    assert_eq!(world.job_secret(&remove, ""), (true, none.into()));
    assert!(!world.job_secret(&remove, "").0);
    assert_eq!(world.job_secret(&set, "back again"), has);
    assert_eq!(value(), "back again");

    for wrong in [
        &["someone/other", "--set", "a"][..],
        &[thing, "--set", "../7/a"],
        &[thing, "--set", "a", "--remove", "a"],
    ] {
        assert!(!world.job_secret(wrong, "x").0, "{wrong:?}");
    }
    let log = world.log();
    assert!(
        log.contains("create-secret --name pipe/7/deploy-key"),
        "{log}"
    );
    for secret in ["line one", "a new one", "back again"] {
        assert!(!log.contains(secret), "{log}");
    }
}
