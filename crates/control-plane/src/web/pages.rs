//! What each page has on it. One that shows something still going on asks for
//! itself again.

use std::collections::BTreeMap;
use std::time::SystemTime;

use ::github::{encoded, is_repository};
use aws_sdk_cloudwatchlogs::operation::get_log_events::GetLogEventsError;
use aws_sdk_dynamodb::primitives::{DateTime, DateTimeFormat};
use pipeline_ir::{Id, Parameter, Pipeline};

use super::html::{Html, html};
use super::presses::{PARAMETER, ours};
use super::{Request, Viewer};
use crate::by_hand::Stage;
use crate::show::plain;
use crate::store::{Happened, InUse, Listed, run_at};
use crate::worker::stream;
use crate::{DAYS_SOURCES_ARE_KEPT, Job, JobStatus, Platform, Result, Run, RunStatus, aws};

const MOST_RUNS: i32 = 30;
/// Of those that wait for room, as each has to be read.
const MOST_WAITING: usize = 10;
const MOST_LINES: i32 = 2000;

const STYLE: &str = include_str!("style.css");

/// How often a page asks for itself again, in seconds.
const OFTEN: u64 = 5;
const SELDOM: u64 = 30;

/// Has the browser ask again in a while. After something was pressed that's
/// soon, and without what says so.
fn again(seconds: u64, asked: bool, place: &str) -> Html {
    match asked {
        true => html!("<meta http-equiv=\"refresh\" content=\"2; url={}\">", place),
        false => html!("<meta http-equiv=\"refresh\" content=\"{}\">", seconds),
    }
}

/// What to say once something was pressed.
fn asked_for(asked: bool) -> Option<Html> {
    asked.then(|| html!("<p class=\"note\">Asked. This takes a few seconds.</p>"))
}

/// A form with only a button, for those who may press it.
fn button(viewer: &Viewer<'_>, place: &str, what: &str, label: &str) -> Option<Html> {
    let token = viewer.token.as_ref()?;
    Some(html!(
        "<form method=\"post\" action=\"{}\"><input type=\"hidden\" name=\"token\" value=\"{}\">\
         <button name=\"do\" value=\"{}\">{}</button></form>",
        place,
        token,
        what,
        label
    ))
}

/// A page around something. It's about nobody's runs if nobody has signed in.
fn page(title: &str, viewer: Option<&Viewer>, again: Option<Html>, main: &Html) -> Html {
    let out = viewer.map(|viewer| {
        html!(
            "<form method=\"post\" action=\"/sign-out\">{} <button>Sign out</button></form>",
            viewer.person.login
        )
    });
    html!(
        "<!doctype html>\n<html lang=\"en\">\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width\">\n\
         <meta name=\"color-scheme\" content=\"light dark\">\n{}\
         <title>{} · pipe</title>\n<style>{}</style>\n\
         <header><a href=\"/\">pipe</a>{}</header>\n<main>\n{}\n</main>\n</html>\n",
        again,
        title,
        Html(STYLE.into()),
        out,
        main
    )
}

pub fn notice(title: &str, why: &str, sign_in: Option<&str>) -> Html {
    let sign_in = sign_in.map(|to| {
        html!(
            "<p><a class=\"button\" href=\"{}\">Sign in with GitHub</a></p>",
            to
        )
    });
    let main = html!("<h1>{}</h1><p>{}</p>{}", title, why, sign_in);
    page(title, None, None, &main)
}

/// What is going on, and the newest runs. Or older ones, from `after`.
pub async fn home(
    platform: &Platform,
    viewer: &Viewer<'_>,
    after: Option<&str>,
    asked: bool,
) -> Result<Option<Html>> {
    let Some((runs, next)) = platform.runs(after, MOST_RUNS).await? else {
        return Ok(None);
    };
    let rows: Vec<Html> = runs.iter().map(row).collect();
    let table = match runs.is_empty() {
        true => html!("<p>There are no runs yet.</p>"),
        false => html!(
            "<table><thead><tr><th>Status<th>Pipeline<th>From<th>Started<th>Took\
             <tbody>{}</table>",
            rows
        ),
    };
    let older = next.map(|next| {
        html!(
            "<p><a href=\"/?after={}\">Older runs</a></p>",
            encoded(&next)
        )
    });
    if after.is_some() {
        let main = html!("<h1>Older runs</h1>{}{}", table, older);
        return Ok(Some(page("Older runs", Some(viewer), None, &main)));
    }
    let limits = &platform.settings.limits;
    let InUse { jobs, cpus, paused } = platform.in_use().await?;
    let press = match paused {
        true => button(viewer, "/", "resume", "Resume"),
        false => button(viewer, "/", "pause", "Pause"),
    };
    let start = viewer.token.as_ref();
    let start = start.map(|_| html!("<a class=\"button\" href=\"/start\">Start a pipeline</a>"));
    let paused = paused.then(|| {
        html!("<p class=\"note\"><b>Paused.</b> No job starts until someone resumes it.</p>")
    });
    let main = html!(
        "{}{}<dl class=\"use\"><div><dt>Jobs in progress<dd>{} <small>of {}</small></div>\
         <div><dt>CPUs in use<dd>{} <small>of {}</small></div></dl><div class=\"buttons\">{}{}</div>{}<h1>Runs</h1>{}{}",
        asked_for(asked),
        paused,
        jobs,
        limits.jobs,
        cpus,
        limits.cpus,
        start,
        press,
        waiting(platform).await?,
        table,
        older
    );
    let going = runs.iter().any(|run| run.status == RunStatus::Active);
    let again = again(if going { OFTEN } else { SELDOM }, asked, "/");
    Ok(Some(page("Runs", Some(viewer), Some(again), &main)))
}

/// The runs that there is no room for, the next to get some first.
async fn waiting(platform: &Platform) -> Result<Option<Html>> {
    let places = platform.queue().await?;
    let mut rows = Vec::new();
    for place in places.iter().take(MOST_WAITING) {
        let Some((run, _)) = platform.run(&run_at(place)).await? else {
            continue;
        };
        let priority = name(&run.priority);
        rows.push(html!(
            "<li><a href=\"/view/{}\">{}</a> {} <small>{} priority</small>",
            run.id,
            run.pipeline,
            run.project,
            priority
        ));
    }
    let more = places.len().saturating_sub(MOST_WAITING) as u64;
    let more = (more > 0).then(|| html!("<li>and {} more", more));
    Ok((!rows.is_empty()).then(|| html!("<h2>Waiting for room</h2><ol>{}{}</ol>", rows, more)))
}

fn row(run: &Listed) -> Html {
    let from = From {
        project: &run.project,
        branch: &run.branch,
        commit: &run.commit,
        pull_request: run.origin.as_ref().and_then(|o| o.pull_request),
        evaluates: run.origin.as_ref().map(|o| o.event) == Some(Happened::Evaluate),
    };
    html!(
        "<tr><td>{}<td><a href=\"/view/{}\">{}</a><td>{}<td>{}<td>{}\n",
        mark(&name(&run.status)),
        run.id,
        run.pipeline,
        from.said(),
        ago(&run.created),
        took(Some(&run.created), run.ended.as_deref())
    )
}

struct From<'a> {
    project: &'a str,
    branch: &'a str,
    commit: &'a str,
    pull_request: Option<u64>,
    evaluates: bool,
}

impl From<'_> {
    /// Such as `someone/thing main 1234567`.
    fn said(&self) -> Html {
        let project = self.project.strip_prefix("github.com/");
        let which = match (self.pull_request, self.branch) {
            _ if self.evaluates => "for its pipelines".into(),
            (Some(number), _) => format!("pull request {number}"),
            (None, branch) => branch.to_string(),
        };
        let commit: String = self.commit.chars().take(7).collect();
        html!(
            "{} {} <code>{}</code>",
            project.unwrap_or(self.project),
            which,
            commit
        )
    }
}

pub async fn run(
    platform: &Platform,
    viewer: &Viewer<'_>,
    id: &str,
    asked: bool,
) -> Result<Option<Html>> {
    let Some((run, jobs)) = platform.run(id).await? else {
        return Ok(None);
    };
    let going = run.status == RunStatus::Active;
    // Kept for a time only, and the rest is worth seeing without it.
    let graph = match platform.load_pipeline(&run.digest).await {
        Ok(pipeline) => graph(&run.id, &pipeline, &jobs),
        Err(why) => {
            println!("no graph for {}: {why}", run.id);
            None
        }
    };
    let place = format!("/view/{}", run.id);
    let unfinished = jobs.values().any(stopped_short);
    let press = match (going, &run.cancelled_by) {
        (true, None) if unfinished => vec![
            button(viewer, &place, "again", "Run again what failed"),
            button(viewer, &place, "cancel", "Cancel the run"),
        ],
        (true, None) => vec![button(viewer, &place, "cancel", "Cancel the run")],
        (false, _) if unfinished && can_run_again(&run) => {
            vec![button(viewer, &place, "again", "Run again what failed")]
        }
        _ => Vec::new(),
    };
    let rows = jobs.iter().map(|(id, job)| {
        html!(
            "<tr><td>{}<td><a href=\"/view/{}/{}\">{}</a><td>{}<td>{}<td>{}\n",
            mark(&name(&job.status)),
            run.id,
            id.as_str(),
            id.as_str(),
            job.reason.as_deref().map(plain),
            machine(job),
            took(job.started.as_deref(), job.ended.as_deref())
        )
    });
    let rows: Vec<Html> = rows.collect();
    let main = html!(
        "{}<h1>{} {}</h1><p>{}</p><p>Started {}, by {}. {}</p><div class=\"buttons\">{}</div>{}{}{}\
         <table><thead><tr><th>Status<th>Job<th>Why<th>Machine<th>Took<tbody>{}</table>",
        asked_for(asked),
        run.pipeline,
        mark(&name(&run.status)),
        source(&run),
        ago(&run.created),
        run.submitted_by,
        lasted(&run),
        press,
        parameters(&run),
        held_up(platform, &run).await?,
        graph,
        rows
    );
    let again = (going || asked).then(|| again(OFTEN, asked, &place));
    Ok(Some(page(&run.pipeline, Some(viewer), again, &main)))
}

fn stopped_short(job: &Job) -> bool {
    matches!(job.status, JobStatus::Failed | JobStatus::Cancelled)
}

/// Its source is there for so long, and can't be had again.
fn can_run_again(run: &Run) -> bool {
    let kept = (DAYS_SOURCES_ARE_KEPT * 24 * 3600) as i64;
    seconds(&run.created).is_some_and(|created| now() - created < kept)
}

/// What it was given, if it takes anything.
fn parameters(run: &Run) -> Option<Html> {
    let all = run.parameters.iter();
    let all =
        all.map(|(id, value)| html!("<li>{} <code>{}</code>", id.as_str(), value.to_string()));
    let all: Vec<Html> = all.collect();
    (!all.is_empty()).then(|| html!("<ul class=\"given\">{}</ul>", all))
}

/// Where it came from, with a link if GitHub is what said so.
fn source(run: &Run) -> Html {
    let from = From {
        project: &run.project,
        branch: &run.branch,
        commit: &run.commit,
        pull_request: run.origin.as_ref().and_then(|o| o.pull_request),
        evaluates: run.origin.as_ref().map(|o| o.event) == Some(Happened::Evaluate),
    };
    let repository = run.project.strip_prefix("github.com/");
    let link = run.origin.as_ref().zip(repository);
    let link = link.filter(|(_, repository)| is_repository(repository));
    let link = link.map(|(origin, repository)| {
        html!(
            " <a href=\"https://github.com/{}/commit/{}\">on GitHub</a>",
            repository,
            origin.head
        )
    });
    let changed = run
        .uncommitted
        .then(|| html!(" with changes that no commit has"));
    html!("{}{}{}", from.said(), changed, link)
}

fn lasted(run: &Run) -> Option<Html> {
    let ended = run.ended.as_deref()?;
    Some(html!("Took {}.", took(Some(&run.created), Some(ended))))
}

/// Why it isn't getting on, or didn't.
async fn held_up(platform: &Platform, run: &Run) -> Result<Option<Html>> {
    if let Some(by) = &run.cancelled_by {
        return Ok(Some(html!("<p class=\"note\">Cancelled by {}.</p>", by)));
    }
    let Some(group) = run
        .group
        .as_ref()
        .filter(|_| run.status == RunStatus::Active)
    else {
        return Ok(None);
    };
    let first = platform.group(group).await?.into_iter().next();
    let first = first.filter(|first| *first != run.id);
    Ok(first.map(|first| {
        html!(
            "<p class=\"note\">Waiting for <a href=\"/view/{}\">a run</a> that it mustn't overlap.</p>",
            first
        )
    }))
}

/// Jobs in columns, each after all it waits for. Nothing, if none waits for
/// another.
fn graph(run: &str, pipeline: &Pipeline, jobs: &BTreeMap<Id, Job>) -> Option<Html> {
    const HIGH: usize = 34;
    const DOWN: usize = 48;
    const BETWEEN: usize = 56;
    let mut column: BTreeMap<&Id, usize> = BTreeMap::new();
    let order = pipeline.order().ok()?;
    for id in &order {
        let before = pipeline.jobs[*id].dependencies();
        let before = before.filter_map(|d| column.get(d)).map(|c| c + 1);
        column.insert(id, before.max().unwrap_or(0));
    }
    let columns = column.values().max()? + 1;
    if columns < 2 {
        return None;
    }
    // A line that passes a column has a row there, or it would go
    // behind another job and seem to end at it.
    let mut rows = vec![0; columns];
    let mut places: BTreeMap<(&Id, usize), usize> = BTreeMap::new();
    let mut place = |id, column: usize| {
        places.insert((id, column), rows[column]);
        rows[column] += 1;
    };
    for id in &order {
        place(id, column[id]);
    }
    for id in &order {
        let after = order.iter().filter(|other| {
            let mut before = pipeline.jobs[**other].dependencies();
            before.any(|d| d == *id)
        });
        let furthest = after.map(|other| column[other]).max().unwrap_or(0);
        for passed in column[id] + 1..furthest {
            place(id, passed);
        }
    }
    let longest = pipeline.jobs.keys().map(|id| id.as_str().len()).max()?;
    let wide = longest * 8 + 44;
    let at = |id: &Id, column: usize| {
        let row = places[&(id, column)];
        (column * (wide + BETWEEN) + 1, row * DOWN + 1)
    };
    let mut lines = Vec::new();
    let mut boxes = Vec::new();
    for (id, job) in &pipeline.jobs {
        let (x, y) = at(id, column[id]);
        let mut before: Vec<&Id> = job.dependencies().collect();
        before.sort();
        before.dedup();
        for other in before {
            let (from_x, from_y) = at(other, column[other]);
            let (mut x, mut y) = (from_x + wide, from_y + HIGH / 2);
            let mut path = format!("M{x} {y}");
            for next in column[other] + 1..=column[id] {
                let on_the_way = if next == column[id] { id } else { other };
                let (to_x, to_y) = at(on_the_way, next);
                let (half, to_y) = (x + BETWEEN / 2, to_y + HIGH / 2);
                path += &format!("C{half} {y} {half} {to_y} {to_x} {to_y}");
                if next < column[id] {
                    path += &format!("H{}", to_x + wide);
                }
                (x, y) = (to_x + wide, to_y);
            }
            lines.push(html!("<path d=\"{}\"/>", path));
        }
        let status = jobs
            .get(id)
            .map(|job| name(&job.status))
            .unwrap_or_default();
        let sizes = format!("x=\"{x}\" y=\"{y}\" width=\"{wide}\" height=\"{HIGH}\" rx=\"6\"");
        boxes.push(html!(
            "<a href=\"/view/{}/{}\"><title>{}</title><g class=\"{}\"><rect {}/>\
             <text x=\"{}\" y=\"{}\">{} {}</text></g></a>",
            run,
            id.as_str(),
            words(&status),
            status,
            Html(sizes),
            (x + 12) as u64,
            (y + 22) as u64,
            sign(&status),
            id.as_str()
        ));
    }
    let width = columns * (wide + BETWEEN) - BETWEEN + 2;
    let height = rows.iter().max()? * DOWN - (DOWN - HIGH) + 2;
    Some(html!(
        "<div class=\"graph\"><svg width=\"{}\" height=\"{}\" role=\"img\" \
         aria-label=\"Which jobs wait for which\">{}{}</svg></div>",
        width as u64,
        height as u64,
        lines,
        boxes
    ))
}

/// The end of what a job printed, or what came `before` that.
pub async fn job(
    platform: &Platform,
    viewer: &Viewer<'_>,
    run: &str,
    id: &Id,
    before: Option<&str>,
    asked: bool,
) -> Result<Option<Html>> {
    let Some((run, mut jobs)) = platform.run(run).await? else {
        return Ok(None);
    };
    let Some(job) = jobs.remove(id) else {
        return Ok(None);
    };
    let Some((lines, earlier)) = log(platform, &run, id, before).await? else {
        return Ok(None);
    };
    let link = |to: &str| format!("/view/{}/{}{to}", run.id, id.as_str());
    let earlier = earlier.map(|token| {
        let to = link(&format!("?before={}", encoded(&token)));
        html!("<a href=\"{}\">Earlier</a> ", to)
    });
    let newest = before.map(|_| html!("<a href=\"{}\">Newest</a>", link("")));
    let log = match (lines.is_empty(), before) {
        (true, Some(_)) => html!("<p>There is nothing earlier.</p>"),
        (true, None) => html!("<p>It hasn't printed anything.</p>"),
        (false, _) => html!("<div class=\"log\"><pre>{}</pre></div>", plain(&lines)),
    };
    let going = job.status.ended().is_none();
    let attempt = job.attempt.filter(|n| *n > 1);
    let attempt = attempt.map(|n| html!("Attempt {}. ", n));
    let started = job.started.as_deref().map(|at| {
        html!(
            "Started {}, took {}. ",
            ago(at),
            took(Some(at), job.ended.as_deref())
        )
    });
    let reason = job.reason.as_deref().filter(|why| !why.is_empty());
    let reason = reason.map(|why| html!("<p class=\"note\">{}</p>", plain(why)));
    let place = link("");
    let press = match going {
        true if run.cancelled_by.is_none() => button(viewer, &place, "cancel", "Cancel this job"),
        false if stopped_short(&job) && can_run_again(&run) => {
            button(viewer, &place, "again", "Run again, and what needed it")
        }
        _ => None,
    };
    let main = html!(
        "{}<p><a href=\"/view/{}\">{}</a></p><h1>{} {}</h1><p>{}{}{}</p>{}<div class=\"buttons\">{}</div>\
         <h2>Log</h2>{}<p>{}{}</p>",
        asked_for(asked),
        run.id,
        run.pipeline,
        id.as_str(),
        mark(&name(&job.status)),
        started,
        attempt,
        machine(&job),
        reason,
        press,
        log,
        earlier,
        newest
    );
    // Someone reading an earlier part is best left alone.
    let again = (asked || going && before.is_none()).then(|| again(OFTEN, asked, &place));
    let title = format!("{} / {}", run.pipeline, id.as_str());
    Ok(Some(page(&title, Some(viewer), again, &main)))
}

/// The repositories to start something from.
pub async fn start(platform: &Platform, viewer: &Viewer<'_>) -> Result<Html> {
    let mut rows = Vec::new();
    for repository in platform.repositories().await? {
        if !platform.repository(repository.id).await?.enabled {
            continue;
        }
        rows.push(html!(
            "<form method=\"post\" action=\"/start\" class=\"wide\"><h2>{}</h2>\
             <input type=\"hidden\" name=\"token\" value=\"{}\">\
             <input type=\"hidden\" name=\"repository\" value=\"{}\">\
             <label>Branch <input name=\"branch\" maxlength=\"255\" placeholder=\"the default one\">\
             </label> <button>See its pipelines</button></form>",
            repository.full_name,
            viewer.token,
            repository.id
        ));
    }
    let none = rows.is_empty();
    let none = none.then(|| html!("<p>No repository is connected and turned on.</p>"));
    let main = html!("<h1>Start a pipeline</h1>{}{}", none, rows);
    Ok(page("Start a pipeline", Some(viewer), None, &main))
}

pub enum Offered {
    Page(Html),
    /// This one has started.
    Run(String),
}

/// What a branch has to start, or what became of starting it.
pub async fn offer(
    platform: &Platform,
    viewer: &Viewer<'_>,
    request: &Request,
) -> Result<Option<Offered>> {
    let Some(repository) = ours(platform, request.part("repository")).await? else {
        return Ok(None);
    };
    let id = request.part("offer");
    let offer = platform.offer(repository, id).await?;
    let show = |again: Option<Html>, main: &Html| {
        let whole = html!(
            "<p><a href=\"/start\">Choose another branch</a></p>{}",
            main
        );
        let page = page("Start a pipeline", Some(viewer), again, &whole);
        Ok(Some(Offered::Page(page)))
    };
    let soon = |what: Html| show(Some(again(2, false, "")), &what);
    let Some(offer) = offer else {
        return soon(html!("<h1>Asking GitHub…</h1>"));
    };
    let commit: String = offer
        .commit
        .iter()
        .flat_map(|c| c.chars().take(7))
        .collect();
    let title = html!("<h1>{} <code>{}</code></h1>", offer.branch, commit);
    if let Some(run) = request.given("run") {
        if platform.run(run).await?.is_some() {
            return Ok(Some(Offered::Run(run.into())));
        }
        return match offer.refused.get(run) {
            Some(why) => {
                let why: Vec<Html> = why.iter().map(|why| html!("<li>{}", why)).collect();
                show(
                    None,
                    &html!("{}<p>It can't be started:</p><ul>{}</ul>", title, why),
                )
            }
            None => soon(html!("{}<p>Starting…</p>", title)),
        };
    }
    let see = |run: &Option<String>| {
        run.as_ref()
            .map(|run| html!(" <a href=\"/view/{}\">See how</a>", run))
    };
    match &offer.stage {
        Stage::Looking(run) => {
            let what = html!("{}<p>Working out its pipelines.{}</p>", title, see(run));
            soon(what)
        }
        Stage::Trouble(why, run) => show(
            None,
            &html!("{}<p class=\"note\">{}{}</p>", title, plain(why), see(run)),
        ),
        Stage::Ready { pipelines, .. } => {
            let mut forms = Vec::new();
            let place = format!("/start/{repository}/{id}");
            for (name, digest) in pipelines {
                let pipeline = platform.load_pipeline(digest).await?;
                let fields = pipeline.parameters.iter();
                let fields: Vec<Html> = fields.map(|(id, p)| field(id, p)).collect();
                let outside = pipeline.jobs.values().any(|job| job.external_effects);
                let outside = outside.then(|| {
                    html!("<p class=\"note\">This changes something outside, such as a deployment.</p>")
                });
                forms.push(html!(
                    "<form method=\"post\" action=\"{}\" class=\"wide\"><h2>{}</h2>{}\
                     <input type=\"hidden\" name=\"token\" value=\"{}\">\
                     <input type=\"hidden\" name=\"pipeline\" value=\"{}\">{}\
                     <button>Start {}</button></form>",
                    place,
                    name,
                    outside,
                    viewer.token,
                    name,
                    fields,
                    name
                ));
            }
            show(None, &html!("{}{}", title, forms))
        }
    }
}

/// Where to give one of a pipeline's parameters.
fn field(id: &Id, parameter: &Parameter) -> Html {
    let name = format!("{PARAMETER}{}", id.as_str());
    let choose = |choices: Vec<String>, default: Option<String>| {
        // Nobody should start something with a choice they didn't make.
        let none = default.is_none();
        let none = none.then(|| html!("<option value=\"\">choose one</option>"));
        let choices = choices
            .iter()
            .map(|choice| match Some(choice) == default.as_ref() {
                true => html!("<option selected>{}</option>", choice),
                false => html!("<option>{}</option>", choice),
            });
        let choices: Vec<Html> = choices.collect();
        html!("<select name=\"{}\">{}{}</select>", name, none, choices)
    };
    let (about, input) = match parameter {
        Parameter::String {
            description,
            default,
            choices,
        } => (
            description,
            match choices {
                Some(choices) => choose(choices.clone(), default.clone()),
                None => html!("<input name=\"{}\" value=\"{}\">", name, default),
            },
        ),
        Parameter::Integer {
            description,
            default,
            ..
        } => {
            let default = default.map(|n| n.to_string());
            let input = html!(
                "<input type=\"number\" name=\"{}\" value=\"{}\">",
                name,
                default
            );
            (description, input)
        }
        Parameter::Boolean {
            description,
            default,
        } => {
            let both = ["true", "false"].map(String::from).to_vec();
            (description, choose(both, default.map(|b| b.to_string())))
        }
    };
    html!(
        "<label>{} {} <small>{}</small></label>",
        id.as_str(),
        input,
        about
    )
}

/// Some of a log, and how to ask for what is before it. Nothing at all, if
/// `before` isn't from an earlier answer.
async fn log(
    platform: &Platform,
    run: &Run,
    job: &Id,
    before: Option<&str>,
) -> Result<Option<(String, Option<String>)>> {
    let get = platform.logs.get_log_events().start_from_head(false);
    let got = get
        .log_group_name(&platform.settings.job_logs)
        .log_stream_name(stream(&run.id, job))
        .set_next_token(before.map(String::from))
        .limit(MOST_LINES)
        .send()
        .await;
    let got = match got {
        Ok(got) => got,
        Err(e) => match e.as_service_error() {
            Some(GetLogEventsError::ResourceNotFoundException(_)) => {
                return Ok(Some((String::new(), None)));
            }
            Some(GetLogEventsError::InvalidParameterException(_)) => return Ok(None),
            _ => return Err(aws(e)),
        },
    };
    let mut lines = String::new();
    for line in got.events().iter().filter_map(|e| e.message()) {
        lines += line.trim_end_matches('\n');
        lines.push('\n');
    }
    // AWS says that it's at the start only by giving the same token again.
    let earlier = got.next_backward_token().filter(|_| !lines.is_empty());
    let earlier = earlier.filter(|token| Some(*token) != before);
    let earlier = earlier.map(String::from);
    Ok(Some((lines, earlier)))
}

fn machine(job: &Job) -> Option<Html> {
    let (kind, market) = (job.machine.as_deref()?, job.market.as_deref());
    Some(html!("{} <small>{}</small>", kind, market))
}

/// A status as it's stored, which is also its class in the style.
fn name(status: &impl serde::Serialize) -> String {
    match serde_json::to_value(status) {
        Ok(serde_json::Value::String(name)) => name,
        _ => String::new(),
    }
}

fn words(status: &str) -> &str {
    match status {
        "active" => "running",
        "pending" => "waiting",
        "dispatched" => "starting a machine",
        other => other,
    }
}

/// As well as a colour, which not everyone can see.
fn sign(status: &str) -> &'static str {
    match status {
        "succeeded" => "✓",
        "failed" => "✗",
        "active" | "running" | "dispatched" => "●",
        "pending" => "○",
        _ => "–",
    }
}

fn mark(status: &str) -> Html {
    let words = words(status);
    html!(
        "<span class=\"mark {}\">{} {}</span>",
        status,
        sign(status),
        words
    )
}

fn seconds(time: &str) -> Option<i64> {
    let time = DateTime::from_str(time, DateTimeFormat::DateTime).ok()?;
    Some(time.secs())
}

fn now() -> i64 {
    let since = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    since.unwrap_or_default().as_secs() as i64
}

/// When something was, with the time itself for whoever points at it.
fn ago(time: &str) -> Html {
    let past = seconds(time).map_or(0, |then| (now() - then).max(0));
    let said = match past {
        0..60 => "just now".into(),
        60..3600 => format!("{} min ago", past / 60),
        3600..86400 => format!("{} h ago", past / 3600),
        _ => time.chars().take(10).collect(),
    };
    html!("<time title=\"{}\">{}</time>", time, said)
}

/// How long something lasted, or has so far.
fn took(from: Option<&str>, to: Option<&str>) -> Option<String> {
    let from = seconds(from?)?;
    let to = match to {
        Some(to) => seconds(to)?,
        None => now(),
    };
    let all = (to - from).max(0);
    Some(match all {
        0..60 => format!("{all} s"),
        60..3600 => format!("{} min {} s", all / 60, all % 60),
        _ => format!("{} h {} min", all / 3600, all % 3600 / 60),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_never_goes_behind_a_job() {
        let made = pipeline_api::Pipelines::new().add("test", |p| {
            p.on_request();
            let job = |name: &str| {
                let machine = pipeline_api::Machine::linux(pipeline_api::Arch::Any);
                let job = p.job(name, machine);
                job.run("a", "true");
                job
            };
            let (build, lint) = (job("build"), job("lint"));
            let test = job("test");
            test.needs(&build);
            job("deploy").needs(&test).needs(&lint);
        });
        let document = made.evaluate().pipelines.remove(0).document.unwrap();
        let pipeline = pipeline_ir::parse(&document.to_string()).unwrap();
        let svg = graph("run", &pipeline, &BTreeMap::new())
            .unwrap()
            .to_string();
        let lines: Vec<&str> = svg.split("<path d=\"").skip(1).collect();
        let lines: Vec<&str> = lines.iter().map(|l| l.split('"').next().unwrap()).collect();
        assert_eq!(lines.len(), 3);
        // `lint` to `deploy` passes `test`, a row below it.
        let long = lines.iter().find(|line| line.contains('H')).unwrap();
        assert!(long.contains(" 66H"), "{long}");
        let test = svg.split("/view/run/test\"").nth(1).unwrap();
        assert!(test.contains("y=\"1\""), "{test}");
    }

    #[test]
    fn times_are_said_in_a_few_words() {
        let at = |text: &'static str| Some(text);
        let from = at("2026-12-26T07:27:43Z");
        assert_eq!(took(from, at("2026-12-26T07:27:50Z")).unwrap(), "7 s");
        assert_eq!(
            took(from, at("2026-12-26T07:30:56Z")).unwrap(),
            "3 min 13 s"
        );
        assert_eq!(took(from, at("2026-12-26T09:30:56Z")).unwrap(), "2 h 3 min");
        assert_eq!(took(None, None), None);
        assert_eq!(took(at("nonsense"), None), None);
        assert!(
            ago("2020-01-02T03:04:05Z")
                .to_string()
                .contains(">2020-01-02<")
        );
        assert!(ago(&crate::store::now()).to_string().contains("just now"));
    }
}
