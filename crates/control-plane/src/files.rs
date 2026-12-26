//! Files in the bucket, and links that let someone else read or write one.

use std::collections::BTreeMap;
use std::time::Duration;

use aws_sdk_s3::presigning::{PresignedRequest, PresigningConfig};
use pipeline_ir::{Id, Output};
use serde_json::{Value, json};

use crate::store::Run;
use crate::{Platform, Result, aws, hash};

/// How long outputs can be kept. The bucket has a rule for each.
pub const KEPT_DAYS: [u64; 5] = [7, 14, 30, 90, 365];

/// Long enough to move 5 GB, the most that one upload can be.
const LINK_LASTS: Duration = Duration::from_secs(3600);

/// The shortest that is at least as long as asked.
pub fn kept_days(asked: u64) -> Option<u64> {
    KEPT_DAYS.into_iter().find(|days| *days >= asked)
}

pub fn source_key(hash: &str) -> String {
    format!("sources/{hash}.tar.gz")
}

pub fn output_key(run: &str, job: &Id, name: &Id, output: &Output) -> Result<String> {
    let days = kept_days(output.retention_days).ok_or("an output is kept too long")?;
    Ok(format!("outputs/{days}/{run}/{job}/{name}.tar.gz"))
}

/// Each attempt has its own, so that a machine taken for lost can't replace
/// what a later one saved.
pub fn checkpoint_key(run: &str, job: &Id, attempt: u64) -> String {
    format!("checkpoints/{run}/{job}/{attempt}.tar.zst")
}

/// The branch whose caches every other can start with.
const MAIN: &str = "main";

/// Why a run leaves no caches, if it doesn't.
pub fn keeps_no_caches(run: &Run) -> Option<&'static str> {
    if run.project.is_empty() {
        return Some("its repository has no address to know it by");
    }
    if run.uncommitted {
        return Some("it has uncommitted changes");
    }
    run.branch.is_empty().then_some("it has no branch")
}

/// Whose caches a job can start with, the best first. A branch reads what
/// `main` left, and never the other way round.
pub fn branches(run: &Run) -> Vec<&str> {
    let mut branches = vec![run.branch.as_str(), MAIN];
    branches.dedup();
    branches.retain(|branch| !branch.is_empty() && !run.project.is_empty());
    branches
}

/// `key` is the worker's hash of what the cache depends on. The rest is only
/// ours to say, so a job can't reach any cache but its own.
pub fn cache_key(run: &Run, job: &Id, image: &str, cache: &Id, branch: &str, key: &str) -> String {
    let of = hash(&[
        &run.project,
        &run.pipeline,
        job.as_str(),
        cache.as_str(),
        // Another image can have another compiler or library.
        image,
        branch,
    ]);
    format!("caches/{of}/{key}.tar.zst")
}

/// A link, with the headers that have to be sent to it.
fn link(request: &PresignedRequest) -> Value {
    let headers: BTreeMap<&str, &str> = request.headers().collect();
    json!({ "url": request.uri(), "headers": headers })
}

impl Platform {
    pub(crate) async fn link_to_read(&self, key: String) -> Result<Value> {
        let get = self.s3.get_object().bucket(&self.settings.bucket).key(key);
        let lasts = PresigningConfig::expires_in(LINK_LASTS)?;
        Ok(link(&get.presigned(lasts).await.map_err(aws)?))
    }

    /// If its SHA-256 is given, S3 takes only a file that has it.
    pub(crate) async fn link_to_write(&self, key: String, hash: Option<&str>) -> Result<Value> {
        let hash = hash.map(|hash| {
            let digits = hash.as_bytes().chunks(2);
            let byte = |two: &[u8]| {
                let text = std::str::from_utf8(two).unwrap_or_default();
                u8::from_str_radix(text, 16).unwrap_or_default()
            };
            aws_smithy_types::base64::encode(digits.map(byte).collect::<Vec<u8>>())
        });
        let put = self.s3.put_object().bucket(&self.settings.bucket).key(key);
        let put = put.set_checksum_sha256(hash);
        let lasts = PresigningConfig::expires_in(LINK_LASTS)?;
        Ok(link(&put.presigned(lasts).await.map_err(aws)?))
    }

    /// Whether there is such a file. Without leave to list the bucket, S3
    /// says that a missing one is forbidden.
    pub(crate) async fn is_there(&self, key: String) -> Result<bool> {
        let head = self.s3.head_object().bucket(&self.settings.bucket).key(key);
        match head.send().await {
            Ok(_) => Ok(true),
            Err(e) => match e.raw_response().map(|r| r.status().as_u16()) {
                Some(403 | 404) => Ok(false),
                _ => Err(aws(e)),
            },
        }
    }
}
