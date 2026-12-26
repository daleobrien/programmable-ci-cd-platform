//! What comes from GitHub: the source of a commit, and through that the
//! pipelines it has.
//!
//! The only function that can read the App's key. It can't be reached from
//! the internet, and a job's machine never has a credential for GitHub.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use ::github::{App, Kept};
use aws_sdk_s3::primitives::ByteStream;
use links::Refused;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::evaluate::{Answer, evaluate};
use crate::files::source_key;
use crate::{Platform, Result, aws};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Asked {
    /// Such as `someone/thing`.
    repository: String,
    commit: String,
}

/// The archives of a commit, by their SHA-256.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Fetched {
    pub source: String,
    /// Only what is in `.pipe`, if there is a pipeline crate there.
    pub pipe: Option<String>,
}

/// Says which pipelines a commit has. The first time, a machine works that
/// out, so ask again until it isn't `waiting`.
pub async fn handle(platform: &Platform, event: Value) -> Result<Value> {
    let Asked { repository, commit } = serde_json::from_value(event)?;
    if !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("commit: must be a full commit ID".into());
    }
    let commit = commit.to_ascii_lowercase();
    let fetched = fetch(platform, &repository, &commit).await?;
    let Some(pipe) = &fetched.pipe else {
        return Ok(json!({ "state": "no_pipelines", "source": fetched.source }));
    };
    let project = format!("github.com/{repository}");
    let answer = match evaluate(platform, &project, &commit, pipe).await? {
        Answer::Waiting(run) => json!({ "state": "waiting", "run": run }),
        Answer::Failed { run, reason } => {
            json!({ "state": "failed", "run": run, "reason": reason })
        }
        Answer::Mistakes(why) => json!({ "state": "mistakes", "reason": why }),
        Answer::Known(pipelines) => {
            let names: Vec<&str> = pipelines.iter().map(|p| p.name.as_str()).collect();
            json!({ "state": "known", "pipelines": names, "source": fetched.source })
        }
    };
    Ok(answer)
}

/// Puts a commit's source in the bucket, if it isn't there.
async fn fetch(platform: &Platform, repository: &str, commit: &str) -> Result<Fetched> {
    let settings = platform.settings.github.as_ref();
    let settings = settings.ok_or("this function has no key for GitHub")?;
    let get = platform.secrets.get_secret_value().secret_id(&settings.key);
    let secret = get.send().await.map_err(aws)?;
    let secret = secret.secret_string().ok_or("the App's secret is empty")?;
    // The reason could have some of the key in it.
    let kept: Kept = serde_json::from_str(secret).map_err(|_| "the App's secret can't be read")?;
    let installed = kept.installed.ok_or("the App isn't installed yet")?;
    let mut ours = installed.repositories.into_iter();
    let named = ours.find(|r| r.full_name.eq_ignore_ascii_case(repository));
    let named = named.ok_or_else(|| format!("{repository} isn't one of ours"))?;

    // By number, as another repository can take its name.
    let note = format!("sources/commits/{}/{commit}.json", named.id);
    if let Some(text) = platform.read_file(&note, 10_000).await? {
        let fetched: Fetched = serde_json::from_slice(&text)?;
        let mut there = platform.is_there(source_key(&fetched.source)).await?;
        if let Some(pipe) = &fetched.pipe {
            there &= platform.is_there(source_key(pipe)).await?;
        }
        if there {
            return Ok(fetched);
        }
    }

    let folder = Temporary::new()?;
    let (api, commit, to) = (settings.api.clone(), commit.to_string(), folder.0.clone());
    let got = tokio::task::spawn_blocking(move || -> std::result::Result<_, String> {
        let app = App::new(&api, kept.app, &kept.key)?;
        let token = app.token(installed.id, &named).map_err(why)?;
        token.source(&commit, &to.join("source")).map_err(why)?;
        has_pipe(&to).map_err(|e| format!("the source: {e}"))
    });
    let has_pipe = got.await??;
    let source = platform.upload(&folder.0.join("source")).await?;
    let pipe = match has_pipe {
        true => Some(platform.upload(&folder.0.join("pipe")).await?),
        false => None,
    };
    let fetched = Fetched { source, pipe };
    // Last, so that it's only there if they are.
    let put = platform.s3.put_object().bucket(&platform.settings.bucket);
    let body = ByteStream::from(serde_json::to_vec(&fetched)?);
    put.key(note).body(body).send().await.map_err(aws)?;
    Ok(fetched)
}

fn why(refused: Refused) -> String {
    format!("GitHub: {}", String::from(refused))
}

/// Packs `.pipe` by itself, as a machine that evaluates it gets nothing else.
fn has_pipe(folder: &Path) -> std::io::Result<bool> {
    let from = File::open(folder.join("source"))?;
    let to = File::create(folder.join("pipe"))?;
    Ok(::github::part(from, Path::new(".pipe"), to)? > 0)
}

/// A folder that goes when this does, as a function's next call can have the
/// same disk.
struct Temporary(PathBuf);

impl Temporary {
    fn new() -> Result<Self> {
        let name = format!("pipe-{}", crate::secret()?);
        let folder = std::env::temp_dir().join(name);
        std::fs::create_dir(&folder)?;
        Ok(Self(folder))
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Platform {
    /// Puts an archive among the sources. Gives its SHA-256.
    async fn upload(&self, file: &Path) -> Result<String> {
        let mut hash = Sha256::new();
        let mut from = File::open(file)?;
        let mut some = vec![0; 1 << 20];
        loop {
            match from.read(&mut some)? {
                0 => break,
                n => hash.update(&some[..n]),
            }
        }
        let hash: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
        let put = self.s3.put_object().bucket(&self.settings.bucket);
        let body = ByteStream::from_path(file).await?;
        let put = put.key(source_key(&hash)).body(body).send();
        put.await.map_err(aws)?;
        Ok(hash)
    }
}
