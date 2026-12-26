//! Working out which pipelines a `.pipe` folder has.
//!
//! That means building and running code from a repository, so a machine does
//! it, as a run with one job. What that says isn't trusted: it's checked here
//! as any pipeline is.
//!
//! The answer is kept under a hash of all it can depend on: what is in
//! `.pipe`, the machine's image, and the job. The job has nothing else.

use std::collections::BTreeMap;
use std::io::Read;

use aws_sdk_s3::primitives::ByteStream;
use flate2::read::GzDecoder;
use pipeline_api::{Arch, Machine, Pipelines, minutes};
use pipeline_ir::{Id, Pipeline};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::files::output_key;
use crate::store::{Origin, now};
use crate::{Platform, Priority, Result, Run, RunStatus, aws, hash};

/// As packed, and then as text.
const MOST_PACKED: u64 = 8 << 20;
const MOST_WRITTEN: u64 = 32 << 20;

/// It gets nothing from us but its own files and where to write. An empty
/// environment is what `pipe` gives it too, and so is running it twice.
const BUILD: &str = "\
cargo build --quiet --locked --message-format=json-render-diagnostics >../../built.json";
const EVALUATE: &str = r#"
program=$(jq -r '.executable // empty' ../../built.json)
if [ -z "$program" ] || [ ! -f "$program" ]; then
  echo "the pipeline crate must have one program"
  exit 1
fi
for n in 1 2; do
  env -i PIPE_OUTPUT="$PWD/../../$n.json" "$program"
  if [ ! -f "../../$n.json" ]; then
    echo "the pipeline crate wrote nothing; main must end with Pipelines::write"
    exit 1
  fi
done
if ! cmp ../../1.json ../../2.json; then
  echo "the pipelines aren't the same every time"
  exit 1
fi
mv ../../1.json ../../evaluation.json"#;

pub(crate) const JOB: &str = "evaluate";
const OUTPUT: &str = "evaluation";

pub(crate) enum Answer {
    /// A machine is working it out, in this run.
    Waiting(String),
    /// It didn't build, or didn't run. Its log says why.
    Failed {
        run: String,
        reason: String,
    },
    /// It ran, and what it describes is wrong.
    Mistakes(String),
    Known(Vec<Pipeline>),
}

/// An answer that is kept.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kept {
    Pipelines(Vec<Value>),
    Mistakes(String),
}

fn pipeline() -> Result<Pipeline> {
    let evaluation = Pipelines::new().add("evaluate-pipe", |p| {
        p.on_request();
        let pipe = p.source("pipe");
        let job = p.job(JOB, Machine::linux(Arch::Aarch64).cpus(2));
        job.input(&pipe, "project")
            .working_directory("project/.pipe")
            .timeout(minutes(10))
            .retry_lost_machine(3);
        job.run("build", BUILD);
        job.run("evaluate", EVALUATE);
        job.file(OUTPUT, "evaluation.json");
    });
    let written = serde_json::to_string(&evaluation.evaluate())?;
    let mut read = pipeline_api::read(&written, "")?;
    Ok(read.remove(0))
}

/// `pipe` is the SHA-256 of an archive among the sources that has only
/// `.pipe`.
///
/// A failure stands for its commit, as asking again would do the same. Another
/// commit gets another try, in case it was the network.
pub(crate) async fn evaluate(
    platform: &Platform,
    origin: Origin,
    project: &str,
    commit: &str,
    pipe: &str,
) -> Result<Answer> {
    let settings = platform.settings.github.as_ref();
    let image = &settings.ok_or("this function can't evaluate")?.image;
    let pipeline = pipeline()?;
    let digest = pipeline_ir::digest(&pipeline);
    let key = hash(&[pipe, image, &digest]);
    let kept_at = format!("pipelines/evaluated/{key}.json");
    if let Some(kept) = platform.read_file(&kept_at, MOST_WRITTEN).await? {
        return known(serde_json::from_slice(&kept)?);
    }

    // Another only if the one before succeeded, and what it wrote has gone.
    for number in 0..10 {
        let number = number.to_string();
        let run = Run {
            id: hash(&["evaluate", &key, project, commit, &number])[..32].into(),
            status: RunStatus::Active,
            pipeline: pipeline.name.to_string(),
            digest: digest.clone(),
            request: key.clone(),
            commit: commit.into(),
            branch: String::new(),
            project: project.into(),
            uncommitted: false,
            use_caches: false,
            // Everything else that the commit starts is waiting for it.
            priority: Priority::High,
            source: pipe.into(),
            parameters: BTreeMap::new(),
            submitted_by: "github".into(),
            created: now(),
            group: None,
            cancelled_by: None,
            ended: None,
            origin: Some(origin.clone()),
            left_out: Vec::new(),
        };
        let (there, jobs) = match platform.run(&run.id).await? {
            Some(there) => there,
            None => {
                let (_, there, jobs) = platform.begin(&run, &pipeline).await?;
                (there, jobs)
            }
        };
        match there.status {
            RunStatus::Active => return Ok(Answer::Waiting(there.id)),
            RunStatus::Failed | RunStatus::Cancelled => {
                let why = jobs.values().find_map(|job| job.reason.clone());
                let reason = why.unwrap_or_else(|| "it was cancelled".into());
                return Ok(Answer::Failed {
                    run: there.id,
                    reason,
                });
            }
            RunStatus::Succeeded => {}
        }
        let (job, output) = (
            Id::try_from(JOB.to_string())?,
            Id::try_from(OUTPUT.to_string())?,
        );
        let at = output_key(
            &there.id,
            &job,
            &output,
            &pipeline.jobs[&job].outputs[&output],
        )?;
        let Some(packed) = platform.read_file(&at, MOST_PACKED).await? else {
            continue;
        };
        let read = match unpack(&packed) {
            Ok(written) => pipeline_api::read(&written, ".pipe"),
            Err(why) => Err(format!(
                "error: can't read what the pipeline crate wrote: {why}"
            )),
        };
        let kept = match read {
            Ok(pipelines) => {
                let all = pipelines.iter().map(serde_json::to_value);
                Kept::Pipelines(all.collect::<std::result::Result<_, _>>()?)
            }
            Err(why) => Kept::Mistakes(why.chars().take(20_000).collect()),
        };
        let put = platform.s3.put_object().bucket(&platform.settings.bucket);
        let body = ByteStream::from(serde_json::to_vec(&kept)?);
        put.key(kept_at).body(body).send().await.map_err(aws)?;
        return known(kept);
    }
    Err("what evaluating wrote keeps going missing".into())
}

fn known(kept: Kept) -> Result<Answer> {
    Ok(match kept {
        Kept::Mistakes(why) => Answer::Mistakes(why),
        Kept::Pipelines(all) => {
            let all = all.iter().map(|p| pipeline_ir::parse(&p.to_string()));
            Answer::Known(all.collect::<std::result::Result<_, _>>()?)
        }
    })
}

/// The one file in an output. The machine wrote it, so it can be anything.
fn unpack(packed: &[u8]) -> std::result::Result<String, String> {
    let why = |e: std::io::Error| e.to_string();
    let mut tar = tar::Archive::new(GzDecoder::new(packed).take(MOST_WRITTEN));
    let file = tar.entries().map_err(why)?.next();
    let file = file.ok_or("there is nothing in it")?.map_err(why)?;
    let mut text = String::new();
    file.take(MOST_WRITTEN)
        .read_to_string(&mut text)
        .map_err(why)?;
    Ok(text)
}

impl Platform {
    /// A small file in the bucket, if it's there.
    pub(crate) async fn read_file(&self, key: &str, most: u64) -> Result<Option<Vec<u8>>> {
        if !self.is_there(key.into()).await? {
            return Ok(None);
        }
        let get = self.s3.get_object().bucket(&self.settings.bucket).key(key);
        let object = get.send().await.map_err(aws)?;
        if object.content_length().unwrap_or(0).unsigned_abs() > most {
            return Err(format!("{key} is too big").into());
        }
        let bytes = object.body.collect().await.map_err(aws)?.into_bytes();
        Ok(Some(bytes.to_vec()))
    }
}
