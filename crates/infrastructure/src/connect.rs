//! `pipe-aws github`: makes a GitHub App, has a person approve it, and keeps
//! its key where only the platform can read it.
//!
//! GitHub makes an App from a form that a browser sends it, and hands the
//! browser back with a code. So this serves one page, to this machine only.

use std::io::{IsTerminal, Read};
use std::time::{Duration, Instant};

use clap::Args;
use github::{App, Installed, Kept, SignIn};
use infrastructure::{GITHUB_HOOK, GITHUB_KEY, WEB_SIGN_IN};
use limits::Repository;
use links::Refused;
use serde::de::DeserializeOwned;
use serde_json::json;
use tiny_http::{Header, Response, Server};

use crate::{Place, Result, aws, aws_given, check_account, stack_output};

/// How long a person has for each part. GitHub's code lasts as long.
const PATIENCE: Duration = Duration::from_secs(60 * 60);
const BETWEEN_LOOKS: Duration = Duration::from_secs(3);

#[derive(Args)]
pub struct Options {
    /// A repository to work for, such as someone/thing. Give every one, each
    /// with an option of its own
    #[arg(long = "repository", required = true, value_name = "OWNER/NAME")]
    repositories: Vec<String>,
    /// Make another App, in place of the one there is
    #[arg(long)]
    new: bool,
    #[arg(long, hide = true, default_value = github::API)]
    github_api: String,
    #[arg(long, hide = true, default_value = "https://github.com")]
    github_web: String,
}

#[derive(Args)]
pub struct RepositoryOptions {
    /// The repository, such as someone/thing. The App must be installed on it
    #[arg(value_name = "OWNER/NAME")]
    name: String,
    /// Start nothing for it
    #[arg(long)]
    off: bool,
    /// Start its pipelines again
    #[arg(long, conflicts_with = "off")]
    on: bool,
    /// Jobs at once [at first: 4]
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    max_jobs: Option<u64>,
    /// CPUs at once, so also the most for one job [at first: 16]
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    max_cpus: Option<u64>,
    /// The longest timeout a job may have [at first: 2]
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=168))]
    max_job_hours: Option<u64>,
    /// A job that isn't to run here, as pipeline.job. Give every one, each with
    /// an option of its own
    #[arg(long, value_name = "PIPELINE.JOB")]
    leave_out: Vec<String>,
    /// Leave no job out
    #[arg(long, conflicts_with = "leave_out")]
    leave_none_out: bool,
}

#[derive(Args)]
pub struct WebOptions {
    /// Someone who may only look, by their name on GitHub. Give everyone, each
    /// with an option of their own. Anyone else is taken off
    #[arg(long = "person", value_name = "NAME")]
    people: Vec<String>,
    /// Someone who may also start pipelines, cancel and pause. What they start
    /// costs you money
    #[arg(
        long = "operator",
        value_name = "NAME",
        required_unless_present = "people"
    )]
    operators: Vec<String>,
    /// Ask for the App's client secret again
    #[arg(long)]
    new_secret: bool,
    #[arg(long, hide = true, default_value = github::API)]
    github_api: String,
    #[arg(long, hide = true, default_value = github::WEB)]
    github_web: String,
}

/// Says who may look at the platform's pages. GitHub makes a client secret only
/// for a person who asks on its own page, so they have to bring it here.
pub fn web(place: &Place, options: &WebOptions) -> Result<()> {
    check_account(place)?;
    let region = &place.region;
    let output = |what| {
        stack_output(region, "storage", what)
            .map_err(|why| format!("{why}; run ./install.sh first"))
    };
    let (secret, key) = (output(WEB_SIGN_IN)?, output(GITHUB_KEY)?);
    let url = stack_output(region, "control", "Url")?;
    let kept: Option<Kept> = read(region, &key)?;
    let kept = kept.ok_or("there is no App yet; run pipe-aws github first")?;
    let api = &options.github_api;
    // First, so that a wrong name is found before anyone is asked for more.
    let find = |names: &[String]| {
        let names = names.iter().map(|name| {
            github::person(api, name).map_err(|why| format!("{name}: {}", String::from(why)))
        });
        names.collect::<Result<Vec<_>>>()
    };
    let (looks, operates) = (find(&options.people)?, find(&options.operators)?);
    let operators: Vec<u64> = operates.iter().map(|person| person.id).collect();
    let mut people = operates.clone();
    people.extend(looks.into_iter().filter(|p| !operators.contains(&p.id)));
    let client_id = App::new(api, kept.app, &kept.key)?.client_id()?;
    let before: Option<SignIn> = read(region, &secret)?;
    // Another App has another secret, and one can be deleted on GitHub.
    let back = format!("{url}/signed-in");
    let right =
        |sign_in: &SignIn| -> Result<bool> { Ok(sign_in.is_right(&options.github_web, &back)?) };
    let sign_in = match before {
        Some(before) if before.client_id == client_id && !options.new_secret && right(&before)? => {
            SignIn {
                people,
                operators,
                ..before
            }
        }
        _ => {
            say_where(options, &kept, &client_id, &back)?;
            let mut asked = SignIn {
                client_secret: String::new(),
                client_id,
                signs_with: unguessable()?,
                people,
                operators,
            };
            let mut lines = std::io::stdin().lines();
            loop {
                let line = lines.next().ok_or("no client secret was given")?;
                let why = match checked(&line.map_err(|e| format!("can't read it: {e}"))?) {
                    Err(why) => why,
                    Ok(secret) => {
                        asked.client_secret = secret;
                        if right(&asked)? {
                            break asked;
                        }
                        "GitHub says that isn't a client secret of this App".into()
                    }
                };
                eprintln!("{why}; try again:");
            }
        }
    };
    let text = serde_json::to_string(&sign_in).map_err(|e| e.to_string())?;
    put(region, &secret, &text)?;
    let names: Vec<&str> = sign_in.people.iter().map(|p| p.login.as_str()).collect();
    println!("{} can sign in at {url}/ within a minute", names.join(", "));
    let names: Vec<&str> = operates.iter().map(|p| p.login.as_str()).collect();
    match names.is_empty() {
        true => println!("none of them can press anything; --operator is for that"),
        false => println!("{} can also start, cancel and pause", names.join(", ")),
    }
    Ok(())
}

/// Says how to get a client secret, which only the App's owner can.
fn say_where(options: &WebOptions, kept: &Kept, client_id: &str, back: &str) -> Result<()> {
    let owner = kept.installed.as_ref().and_then(|i| i.repositories.first());
    let owner = owner.and_then(|r| r.full_name.split_once('/'));
    let (owner, _) = owner.ok_or("the App isn't installed yet; run pipe-aws github first")?;
    let settings = settings_of(&options.github_api, owner)?;
    let web = &options.github_web;
    eprintln!("open {web}/{settings}/apps/{}, then:", kept.slug);
    eprintln!("(its client ID is {client_id}; another App's secret won't do)");
    eprintln!("1. set the callback URL (or redirect URI) to {back}, and save");
    eprintln!("2. generate a new client secret, and copy it before leaving the page:");
    eprintln!("   GitHub shows all of it only once");
    eprintln!("3. paste it here, and press Enter:");
    Ok(())
}

/// A client secret, or what is wrong with it.
fn checked(given: &str) -> Result<String> {
    let given = given.trim();
    let count = given.chars().count();
    let good = |c: char| c.is_ascii_alphanumeric() || c == '_';
    // Enter pressed before it asked is an empty answer too.
    if given.is_empty() {
        Err("nothing was pasted".into())
    } else if given.contains('*') {
        Err("GitHub shows a whole client secret only once, and that one is hidden; generate a new one".into())
    } else if given.starts_with("Iv") {
        Err("that is the client ID; the client secret is further down the page".into())
    } else if !given.chars().all(good) {
        Err("that has more in it than a client secret; copy only the secret".into())
    } else if count < 40 {
        Err(format!(
            "that has {count} characters, and a client secret has 40"
        ))
    } else {
        Ok(given.into())
    }
}

/// Where an account's settings are on GitHub.
fn settings_of(api: &str, owner: &str) -> Result<String> {
    Ok(match github::is_organisation(api, owner)? {
        true => format!("organizations/{owner}/settings"),
        false => "settings".into(),
    })
}

/// A repository that the App can see.
fn installed(region: &str, name: &str) -> Result<github::Repository> {
    let secret = stack_output(region, "storage", GITHUB_KEY)?;
    let kept = read(region, &secret)?.and_then(|kept: Kept| kept.installed);
    let installed = kept.ok_or("there is no App yet; run pipe-aws github first")?;
    let mut ours = installed.repositories.into_iter();
    let ours = ours.find(|r| r.full_name.eq_ignore_ascii_case(name));
    ours.ok_or_else(|| format!("the App isn't installed on {name}"))
}

#[derive(Args)]
pub struct SecretOptions {
    /// The repository, such as someone/thing
    name: String,
    /// Give this secret a value, or a new one. It asks for the value, or reads
    /// it from a file with `< file`
    #[arg(long, value_name = "SECRET", value_parser = is_secret)]
    set: Option<String>,
    /// Remove this one. AWS can still restore it for 30 days
    #[arg(long, value_name = "SECRET", value_parser = is_secret, conflicts_with = "set")]
    remove: Option<String>,
}

fn is_secret(text: &str) -> Result<String> {
    let id = pipeline_ir::Id::try_from(text.to_string()).map_err(|e| e.to_string())?;
    Ok(id.to_string())
}

/// Names the secrets that a repository's jobs can have, after any change.
pub fn secret(place: &Place, options: &SecretOptions) -> Result<()> {
    owner(std::slice::from_ref(&options.name))?;
    check_account(place)?;
    let region = &place.region;
    let ours = installed(region, &options.name)?;
    if let Some(name) = &options.set {
        let value = value_of(name)?;
        let key = limits::secret_key(ours.id, name);
        match secret_there(region, &key)? {
            Some(removed) => {
                if removed {
                    aws(
                        region,
                        &["secretsmanager", "restore-secret", "--secret-id", &key],
                    )?;
                }
                put(region, &key, &value)?;
            }
            None => {
                let create = ["secretsmanager", "create-secret", "--name", &key];
                let from = ["--secret-string", "file:///dev/stdin", "--query", "Name"];
                aws_given(region, &[&create[..], &from].concat(), &value)?;
            }
        }
    }
    if let Some(name) = &options.remove {
        let key = limits::secret_key(ours.id, name);
        if secret_there(region, &key)? != Some(false) {
            return Err(format!("{} has no secret '{name}'", ours.full_name));
        }
        remove_secret(region, &key)?;
    }
    let all = secrets(region, &limits::secret_key(ours.id, ""))?;
    match &all[..] {
        [] => println!("{} has no secrets", ours.full_name),
        all => println!("{} has: {}", ours.full_name, all.join(", ")),
    }
    Ok(())
}

/// What someone types, or what is in a file. It's never an argument, which any
/// program could read and the shell would remember.
fn value_of(name: &str) -> Result<String> {
    let mut value = String::new();
    let mut from = std::io::stdin();
    let read = match from.is_terminal() {
        true => {
            eprint!("{name} (it will be seen here): ");
            from.read_line(&mut value)
        }
        false => from.read_to_string(&mut value),
    };
    read.map_err(|e| format!("can't read the value: {e}"))?;
    // Every editor ends a file with a new line, which is not part of it.
    let value = value.trim_end_matches(['\r', '\n']);
    match value.trim().is_empty() {
        true => Err("no value was given".into()),
        false => Ok(value.into()),
    }
}

/// Nothing if there never was one, or whether it has been removed.
fn secret_there(region: &str, key: &str) -> Result<Option<bool>> {
    let filter = format!("Key=name,Values={key}");
    let query = format!("SecretList[?Name=='{key}'].[Name, DeletedDate]");
    let list = [
        "secretsmanager",
        "list-secrets",
        "--include-planned-deletion",
    ];
    let found = aws(
        region,
        &[&list[..], &["--filters", &filter, "--query", &query]].concat(),
    )?;
    let mut words = found.split_whitespace();
    Ok(words
        .next()
        .map(|_| words.next().is_some_and(|date| date != "None")))
}

fn remove_secret(region: &str, key: &str) -> Result<()> {
    let delete = ["secretsmanager", "delete-secret", "--secret-id", key];
    let kept = ["--recovery-window-in-days", "30", "--query", "Name"];
    aws(region, &[&delete[..], &kept].concat()).map(drop)
}

/// Those that start with this, without it.
fn secrets(region: &str, start: &str) -> Result<Vec<String>> {
    let filter = format!("Key=name,Values={start}");
    let list = ["secretsmanager", "list-secrets", "--filters", &filter];
    let found = aws(
        region,
        &[&list[..], &["--query", "SecretList[].[Name]"]].concat(),
    )?;
    let names = found.split_whitespace();
    let names = names.filter_map(|name| name.strip_prefix(start));
    let mut names: Vec<String> = names.map(String::from).collect();
    names.sort();
    Ok(names)
}

/// Removes every secret that anyone gave for their jobs.
pub fn remove_secrets(region: &str) -> Result<()> {
    for name in secrets(region, limits::SECRETS)? {
        eprintln!("removing the secret {name}");
        remove_secret(region, &format!("{}{name}", limits::SECRETS))?;
    }
    Ok(())
}

/// Shows a repository's settings, after any change that was asked for.
pub fn repository(place: &Place, options: &RepositoryOptions) -> Result<()> {
    let name = &options.name;
    owner(std::slice::from_ref(name))?;
    if let Some(wrong) = options.leave_out.iter().find(|job| !is_job(job)) {
        return Err(format!("'{wrong}' isn't a job, such as ci.build"));
    }
    check_account(place)?;
    let region = &place.region;
    let ours = installed(region, name)?;

    let table = stack_output(region, "storage", "Table")?;
    let key = json!({
        "pk": { "S": limits::repository_key(ours.id) },
        "sk": { "S": "SETTINGS" },
    });
    let named = ["--table-name", table.as_str()];
    let get = ["dynamodb", "get-item", "--query", "Item.note.S", "--key"];
    let saved = aws(region, &[&get[..], &[&key.to_string()], &named].concat())?;
    let saved: Repository = match saved.as_str() {
        "None" => Repository::default(),
        text => serde_json::from_str(text).map_err(|e| format!("its settings: {e}"))?,
    };
    let leave_out = match (options.leave_none_out, &options.leave_out[..]) {
        (true, _) => Vec::new(),
        (false, []) => saved.leave_out.clone(),
        (false, jobs) => jobs.to_vec(),
    };
    let new = Repository {
        enabled: (saved.enabled || options.on) && !options.off,
        jobs: options.max_jobs.unwrap_or(saved.jobs),
        cpus: options.max_cpus.unwrap_or(saved.cpus),
        job_hours: options.max_job_hours.unwrap_or(saved.job_hours),
        leave_out,
    };
    if new != saved {
        let mut item = key;
        item["note"] = json!({ "S": serde_json::to_string(&new).map_err(|e| e.to_string())? });
        let put = ["dynamodb", "put-item", "--item"];
        aws(region, &[&put[..], &[&item.to_string()], &named].concat())?;
    }
    let Repository {
        enabled,
        jobs,
        cpus,
        job_hours,
        leave_out,
    } = new;
    println!("{}: {}", ours.full_name, if enabled { "on" } else { "off" });
    println!("at once: {jobs} jobs, {cpus} CPUs");
    println!("longest timeout: {job_hours} hours");
    match &leave_out[..] {
        [] => println!("left out: nothing"),
        jobs => println!("left out: {}", jobs.join(", ")),
    }
    Ok(())
}

fn is_job(text: &str) -> bool {
    text.split_once('.').is_some_and(|(pipeline, job)| {
        let is_id = |text: &str| pipeline_ir::Id::try_from(text.to_string()).is_ok();
        is_id(pipeline) && is_id(job)
    })
}

pub fn connect(place: &Place, options: &Options) -> Result<()> {
    let owner = owner(&options.repositories)?;
    check_account(place)?;
    let region = &place.region;
    let secret = stack_output(region, "storage", GITHUB_KEY)
        .map_err(|why| format!("{why}; run ./install.sh first"))?;
    let hook = stack_output(region, "storage", GITHUB_HOOK)
        .map_err(|why| format!("{why}; run ./install.sh first"))?;
    let url = stack_output(region, "control", "Url")?;
    let kept = match options.new {
        true => None,
        false => read(region, &secret)?,
    };
    let mut kept = match kept {
        Some(kept) => kept,
        None => {
            let kept = make(options, owner, &url, |kept| keep(region, &secret, kept))?;
            eprintln!("made {}, and kept its key in AWS", kept.slug);
            kept
        }
    };
    let app = App::new(&options.github_api, kept.app, &kept.key)?;
    let installed = wait_for(&app, &kept.slug, owner, options)?;
    let names: Vec<&str> = installed
        .repositories
        .iter()
        .map(|r| r.full_name.as_str())
        .collect();
    println!("{} can see only {}", kept.slug, names.join(", "));
    // A new secret each time, as nothing has to remember the old one. What
    // GitHub sends meanwhile may be refused, and is found by looking.
    let signed_with = unguessable()?;
    put(region, &hook, &signed_with)?;
    app.set_hook(&hook_address(&url), &signed_with)
        .map_err(|why| format!("GitHub didn't take the webhook: {}", String::from(why)))?;
    kept.installed = Some(installed);
    keep(region, &secret, &kept)
}

fn hook_address(platform: &str) -> String {
    format!("{platform}/github")
}

/// Who has all of these. An App of one account can't be installed on another.
fn owner(repositories: &[String]) -> Result<&str> {
    if let Some(wrong) = repositories.iter().find(|r| !github::is_repository(r)) {
        return Err(format!(
            "'{wrong}' isn't a repository, such as someone/thing"
        ));
    }
    let mut owners = repositories.iter().filter_map(|r| r.split_once('/'));
    let first = owners.next().map(|(owner, _)| owner);
    let first = first.ok_or("say --repository")?;
    match owners.any(|(owner, _)| !owner.eq_ignore_ascii_case(first)) {
        true => Err("the repositories must all have the same owner".into()),
        false => Ok(first),
    }
}

fn read<T: DeserializeOwned>(region: &str, secret: &str) -> Result<Option<T>> {
    let one = |what: &str, query: &str| {
        let which = ["--secret-id", secret, "--query", query];
        aws(region, &[&["secretsmanager", what][..], &which].concat())
    };
    // It's there from when the platform is installed, with nothing in it.
    if one("describe-secret", "VersionIdsToStages")? == "None" {
        return Ok(None);
    }
    let text = one("get-secret-value", "SecretString")?;
    // The reason could have some of the secret in it.
    let kept = serde_json::from_str(&text);
    kept.map(Some)
        .map_err(|_| "what is kept about the App can't be read; run pipe-aws github --new".into())
}

fn keep(region: &str, secret: &str, kept: &Kept) -> Result<()> {
    put(
        region,
        secret,
        &serde_json::to_string(kept).map_err(|e| e.to_string())?,
    )
}

/// Gives a secret to AWS as input, as any program can see another's arguments.
fn put(region: &str, secret: &str, text: &str) -> Result<()> {
    let put = ["secretsmanager", "put-secret-value", "--secret-id", secret];
    let from = ["--secret-string", "file:///dev/stdin"];
    let printed = ["--query", "VersionId"];
    aws_given(region, &[&put[..], &from, &printed].concat(), text).map(drop)
}

/// Serves the page until GitHub sends the browser back to it. The App's key is
/// given only once, so it goes to `keep` before anything else.
fn make(
    options: &Options,
    owner: &str,
    platform: &str,
    keep: impl Fn(&Kept) -> Result<()>,
) -> Result<Kept> {
    let api = &options.github_api;
    let settings = settings_of(api, owner)?;
    let server = Server::http("127.0.0.1:0").map_err(|e| format!("can't serve a page: {e}"))?;
    let port = server.server_addr().to_ip().map_or(0, |a| a.port());
    let here = format!("localhost:{port}");
    let state = unguessable()?;
    let manifest = json!({
        // GitHub allows 34 characters, and lets a person change it.
        "name": format!("pipe-{owner}").chars().take(34).collect::<String>(),
        "url": "https://github.com/daleobrien/programmable-ci-cd-platform",
        "description": "Runs this account's pipelines on its own AWS account",
        "public": false,
        "redirect_url": format!("http://{here}/created"),
        // For people who sign in to look at the pages.
        "callback_urls": [format!("{platform}/signed-in")],
        // It can't be turned on later. It gets a secret of ours after this.
        "hook_attributes": { "url": hook_address(platform), "active": true },
        "default_permissions": github::PERMISSIONS.iter().copied()
            .collect::<std::collections::BTreeMap<_, _>>(),
        "default_events": ["check_run", "check_suite", "pull_request", "push"],
    });
    let to = format!("{}/{settings}/apps/new?state={state}", options.github_web);
    let page = page(&to, &manifest.to_string(), &options.repositories);
    eprintln!("open http://{here} in a browser where you're signed in to GitHub");

    let until = Instant::now() + PATIENCE;
    loop {
        let left = until.saturating_duration_since(Instant::now());
        let request = server.recv_timeout(left).map_err(|e| e.to_string())?;
        let request = request.ok_or("nobody approved the App within an hour")?;
        // A page elsewhere can have a browser ask us things, by some other
        // name for this machine.
        let mut headers = request.headers().iter();
        let ours = headers.any(|h| h.field.equiv("host") && h.value == here.as_str());
        let (path, query) = request.url().split_once('?').unwrap_or((request.url(), ""));
        let value = |name: &str| {
            let mut pairs = query.split('&').filter_map(|pair| pair.split_once('='));
            pairs.find(|(n, _)| *n == name).map_or("", |(_, v)| v)
        };
        let (status, text) = match path {
            _ if !ours => (403, "This is only for this machine".into()),
            "/" => (200, page.clone()),
            "/created" if value("state") != state => (403, "This didn't start here".into()),
            "/created" => {
                let made = github::created(api, value("code"));
                let kept = made.map_err(String::from).and_then(|made| {
                    let kept = Kept {
                        app: made.id,
                        slug: made.slug,
                        key: made.pem,
                        installed: None,
                    };
                    keep(&kept).map(|()| kept)
                });
                let to = kept.as_ref().ok();
                let to = to.map(|kept| install_address(options, &kept.slug));
                let to = to.and_then(|to| Header::from_bytes("location", to).ok());
                let _ = request.respond(match to {
                    Some(to) => Response::from_string("")
                        .with_status_code(302)
                        .with_header(to),
                    None => Response::from_string("That didn't work. The terminal says why.")
                        .with_status_code(500),
                });
                return kept.map_err(|why| {
                    let web = &options.github_web;
                    format!("{why}\nif GitHub made the App, delete it at {web}/{settings}/apps, then try again")
                });
            }
            _ => (404, "There is nothing here".into()),
        };
        let html = Header::from_bytes("content-type", "text/html; charset=utf-8");
        let mut response = Response::from_string(text).with_status_code(status);
        response.add_header(html.map_err(|()| "a bad header")?);
        let _ = request.respond(response);
    }
}

fn install_address(options: &Options, slug: &str) -> String {
    format!("{}/apps/{slug}/installations/new", options.github_web)
}

fn unguessable() -> Result<String> {
    let mut bytes = [0; 24];
    getrandom::fill(&mut bytes).map_err(|e| e.to_string())?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn page(to: &str, manifest: &str, repositories: &[String]) -> String {
    let safe = |text: &str| {
        let text = text.replace('&', "&amp;").replace('"', "&quot;");
        text.replace('<', "&lt;").replace('>', "&gt;")
    };
    let list = repositories
        .iter()
        .map(|name| format!("<li><b>{}</b></li>", safe(name)));
    format!(
        r#"<!doctype html>
<html lang="en">
<meta charset="utf-8">
<title>Connect pipe to GitHub</title>
<style>body {{ font: 16px/1.5 system-ui; max-width: 38em; margin: 4em auto; padding: 0 1em }}
button {{ font: inherit; padding: .5em 1em }}</style>
<h1>Connect pipe to GitHub</h1>
<p>GitHub will ask you to make an App. It can read code and pull requests, and
write check results. It can't change code or settings.</p>
<p>Then it asks where to install it. <b>All repositories is chosen to begin
with.</b> Choose "Only select repositories" instead, and pick only:</p>
<ul>{}</ul>
<form method="post" action="{}">
<input type="hidden" name="manifest" value="{}">
<button>Go to GitHub</button>
</form>
</html>
"#,
        list.collect::<String>(),
        safe(to),
        safe(manifest),
    )
}

/// Waits until the App can see what was asked for and nothing else, saying
/// what is wrong meanwhile.
fn wait_for(app: &App, slug: &str, owner: &str, options: &Options) -> Result<Installed> {
    let until = Instant::now() + PATIENCE;
    let mut said = String::new();
    loop {
        let wrong = match look(app, owner, &options.repositories) {
            Ok(Ok(installed)) => return Ok(installed),
            Ok(Err(None)) => {
                let to = install_address(options, slug);
                format!("it isn't installed on {owner} yet; do that at {to}")
            }
            Ok(Err(Some(wrong))) => wrong,
            Err(Refused::ForNow(why)) => format!("GitHub can't say for now: {why}"),
            Err(Refused::Final(why)) => {
                return Err(format!(
                    "GitHub doesn't know the App: {why}\nif it has been deleted, use --new"
                ));
            }
        };
        if Instant::now() > until {
            return Err(format!("gave up after an hour: {wrong}"));
        }
        if wrong != said {
            eprintln!("waiting: {wrong}");
            said = wrong;
        }
        std::thread::sleep(BETWEEN_LOOKS);
    }
}

type Looked = std::result::Result<Installed, Option<String>>;

fn look(app: &App, owner: &str, wanted: &[String]) -> github::Result<Looked> {
    let all = app.installations()?.into_iter();
    let ours = |login: &str| login.eq_ignore_ascii_case(owner);
    let Some(there) = all.into_iter().find(|i| ours(&i.account.login)) else {
        return Ok(Err(None));
    };
    let seen = app.repositories(there.id)?;
    let same = |a: &String, b: &github::Repository| a.eq_ignore_ascii_case(&b.full_name);
    let missing: Vec<&str> = wanted
        .iter()
        .filter(|name| !seen.iter().any(|r| same(name, r)))
        .map(String::as_str)
        .collect();
    let extra = seen.iter().filter(|r| !wanted.iter().any(|n| same(n, r)));
    let extra: Vec<&str> = extra.map(|r| r.full_name.as_str()).collect();
    let mut wrong = Vec::new();
    if !missing.is_empty() {
        wrong.push(format!("can't see {}", missing.join(", ")));
    }
    if let Some(first) = extra.first() {
        let others = match extra.len() {
            1 => String::new(),
            n => format!(" and {} more", n - 1),
        };
        wrong.push(format!("can see {first}{others}, which you didn't name"));
    }
    if !wrong.is_empty() {
        let settings = &there.html_url;
        let wrong = wrong.join(", and ");
        return Ok(Err(Some(format!("it {wrong}; change that at {settings}"))));
    }
    Ok(Ok(Installed {
        id: there.id,
        repositories: seen,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wrong_client_secret_is_explained() {
        let good = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(checked(&format!("\n {good}\r\n")).unwrap(), good);
        for (bad, why) in [
            ("\n", "nothing was pasted"),
            ("*****89abcdef", "only once"),
            ("Iv23liabcdefabcdefab", "client ID"),
            ("0123456789abcdef 0123456789abcdef", "only the secret"),
            ("89abcdef", "has 8 characters"),
        ] {
            let said = checked(bad).unwrap_err();
            assert!(said.contains(why), "{said}");
        }
    }
}
