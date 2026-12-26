//! What someone presses. Each is passed on, and whatever deals with it looks
//! again at whether it can be done.

use std::collections::BTreeMap;

use ::github::{Person, SignIn};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use pipeline_ir::Id;
use serde_json::json;

use super::{Answer, Request, cookies, pages};
use crate::by_hand::{ByHand, Stage, run_id};
use crate::{Platform, Result};

/// Far more than any form of ours.
const MOST_BYTES: usize = 100_000;

/// Each parameter's name in a form is after this.
pub const PARAMETER: &str = "parameter.";

fn refused(status: u16, why: &str) -> Result<Answer> {
    Ok(Answer::Page(status, pages::notice("Not done", why, None)))
}

pub async fn act(
    platform: &Platform,
    door: &SignIn,
    person: &Person,
    request: &Request,
) -> Result<Answer> {
    if request.body.len() > MOST_BYTES {
        return refused(400, "That was too long.");
    }
    let Some(form) = read(request) else {
        return refused(400, "That isn't one of our forms.");
    };
    let given = |name: &str| form.get(name).map_or("", |value| value);
    if !cookies::is_token(given("token"), &request.cookies, &door.signs_with) {
        return refused(
            403,
            "That page was from before you signed in. Go back, and load it again.",
        );
    }
    let by = format!("{} on GitHub", person.login);
    let run = request.part("run");
    match (request.route_key.as_str(), given("do")) {
        ("POST /", what @ ("pause" | "resume")) => {
            let pause = json!({ "paused": what == "pause", "by": by });
            platform.tell_scheduler(json!({ "pause": pause })).await?;
            to("/?asked=1".into())
        }
        ("POST /view/{run}", what @ ("cancel" | "again")) => {
            if platform.run(run).await?.is_none() {
                return refused(404, "There is no such run.");
            }
            platform
                .tell_scheduler(json!({ "run": run, what: by }))
                .await?;
            to(format!("/view/{run}?asked=1"))
        }
        ("POST /view/{run}/{job}", what @ ("cancel" | "again")) => {
            let job = Id::try_from(request.part("job").to_string()).ok();
            let there = platform.run(run).await?;
            let Some(job) = job.filter(|job| there.is_some_and(|(_, all)| all.contains_key(job)))
            else {
                return refused(404, "There is no such job.");
            };
            let message = json!({ "run": run, what: by, "job": job });
            platform.tell_scheduler(message).await?;
            to(format!("/view/{run}/{job}?asked=1"))
        }
        ("POST /start", _) => {
            let Some(repository) = ours(platform, given("repository")).await? else {
                return refused(404, "There is no such repository.");
            };
            let branch = given("branch").trim();
            if branch.len() > 255 {
                return refused(400, "No branch has a name that long.");
            }
            let offer = crate::secret()?[..32].to_string();
            let wanted = ByHand::Offer {
                offer: offer.clone(),
                branch: branch.into(),
                by,
            };
            ask(platform, repository, &wanted).await?;
            to(format!("/start/{repository}/{offer}"))
        }
        ("POST /start/{repository}/{offer}", _) => {
            start(platform, person, request, &form, by).await
        }
        _ => refused(400, "That isn't one of our forms."),
    }
}

fn to(place: String) -> Result<Answer> {
    Ok(Answer::To(place, Vec::new()))
}

/// One that the App can see, by its number.
pub async fn ours(platform: &Platform, repository: &str) -> Result<Option<u64>> {
    let Ok(number) = repository.parse::<u64>() else {
        return Ok(None);
    };
    let all = platform.repositories().await?;
    Ok(all.iter().find(|r| r.id == number).map(|r| r.id))
}

async fn ask(platform: &Platform, repository: u64, wanted: &ByHand) -> Result<()> {
    let message = json!({ "repository": repository, "by_hand": wanted });
    platform.queue_look(repository, &message).await
}

/// Starts one of the pipelines that were offered.
async fn start(
    platform: &Platform,
    person: &Person,
    request: &Request,
    form: &BTreeMap<String, String>,
    by: String,
) -> Result<Answer> {
    let id = request.part("offer");
    let Some(repository) = ours(platform, request.part("repository")).await? else {
        return refused(404, "There is no such repository.");
    };
    let offer = platform.offer(repository, id).await?;
    let ready = offer.as_ref().and_then(|offer| match &offer.stage {
        Stage::Ready { pipelines, .. } => Some(pipelines),
        _ => None,
    });
    let name = form.get("pipeline").map_or("", |name| name);
    let Some(digest) = ready.and_then(|pipelines| pipelines.get(name)) else {
        return refused(404, "There is no such pipeline to start.");
    };
    let pipeline = platform.load_pipeline(digest).await?;
    let parameters = given(&pipeline, form);
    // It's looked at again before it starts, but this can say so at once.
    if let Err(why) = pipeline.values(&parameters) {
        return refused(400, &format!("{why}. Go back to change that."));
    }
    let run = run_id(repository, id, name, &parameters);
    println!("{} starts {name} by hand, as {run}", person.login);
    let wanted = ByHand::Start {
        offer: id.into(),
        pipeline: name.into(),
        parameters,
        by,
    };
    ask(platform, repository, &wanted).await?;
    to(format!("/start/{repository}/{id}?run={run}"))
}

/// What a form has for a pipeline's parameters. An empty one is as good as
/// none, but for text that would otherwise not be empty.
fn given(
    pipeline: &pipeline_ir::Pipeline,
    form: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    use pipeline_ir::Parameter;
    let all = form.iter().filter_map(|(name, value)| {
        let name = name.strip_prefix(PARAMETER)?;
        let id = Id::try_from(name.to_string()).ok()?;
        let text = matches!(
            pipeline.parameters.get(&id),
            Some(Parameter::String {
                default: Some(_),
                ..
            })
        );
        (text || !value.is_empty()).then(|| (name.to_string(), value.clone()))
    });
    all.collect()
}

fn read(request: &Request) -> Option<BTreeMap<String, String>> {
    let bytes = match request.is_base64_encoded {
        true => STANDARD.decode(&request.body).ok()?,
        false => request.body.clone().into_bytes(),
    };
    Some(form_urlencoded::parse(&bytes).into_owned().collect())
}
