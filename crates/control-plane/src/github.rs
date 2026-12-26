//! What comes from GitHub: the source of a commit, and through that the
//! pipelines it has.
//!
//! The only function that can read the App's key. It can't be reached from
//! the internet, and a job's machine never has a credential for GitHub.
//!
//! It is told to look at a repository, never what is there. So a message that
//! is lost, late or repeated does no harm: every few minutes it's told to look
//! at them all.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ::github::{App, Installed, Kept, Repository, Token};
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_secretsmanager::operation::get_secret_value::GetSecretValueError;
use links::Refused;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::by_hand::{self, ByHand};
use crate::evaluate::{Answer, evaluate};
use crate::files::source_key;
use crate::look::{self, look};
use crate::presses::{self, Press};
use crate::show;
use crate::store::{Happened, Origin};
use crate::{GitHub, Platform, Result, RunStatus, aws};

#[derive(Deserialize)]
#[serde(untagged)]
enum Event {
    /// From the queue.
    Told {
        #[serde(rename = "Records")]
        records: Vec<Record>,
    },
    /// By the clock.
    Every { look: Everything },
    /// By hand.
    Asked(Asked),
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Everything {
    Everywhere,
}

#[derive(Deserialize)]
struct Record {
    body: String,
}

#[derive(Deserialize)]
struct Message {
    repository: u64,
    /// A run of its that may have changed.
    #[serde(default)]
    run: Option<String>,
    #[serde(default)]
    press: Option<Press>,
    #[serde(default)]
    by_hand: Option<ByHand>,
}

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

pub async fn handle(platform: &Platform, event: Value) -> Result<Value> {
    let hub = Hub::open(platform).await?;
    match serde_json::from_value(event)? {
        // Until there is an App, there is nothing to do.
        Event::Every {
            look: Everything::Everywhere,
        } => {
            if let Some(hub) = &hub {
                let all = &hub.installed.repositories;
                platform.note_repositories(all).await?;
                presses::missed(platform, hub).await?;
                for repository in all {
                    platform.tell_github(repository.id, None).await?;
                }
            }
            Ok(Value::Null)
        }
        Event::Told { records } => {
            let Some(hub) = hub else {
                return Ok(Value::Null);
            };
            for record in records {
                told(platform, &hub, serde_json::from_str(&record.body)?).await?;
            }
            Ok(Value::Null)
        }
        Event::Asked(asked) => {
            let hub = hub.ok_or("there is no App, or it isn't installed yet")?;
            answer(platform, &hub, asked).await
        }
    }
}

async fn told(platform: &Platform, hub: &Hub, message: Message) -> Result<()> {
    let mut ours = hub.installed.repositories.iter();
    // It may have been taken out since.
    let Some(repository) = ours.find(|r| r.id == message.repository) else {
        return Ok(());
    };
    if let Some(press) = message.press {
        return presses::act(platform, hub, repository, press).await;
    }
    if let Some(asked) = message.by_hand {
        return by_hand::act(platform, hub, repository, asked).await;
    }
    if let Some(id) = &message.run {
        let Some((run, jobs)) = platform.run(id).await? else {
            return Ok(());
        };
        let evaluates = run.origin.as_ref().map(|o| o.event) == Some(Happened::Evaluate);
        if !evaluates {
            return show::run(platform, hub, repository, &run, &jobs).await;
        }
        // Those that it left in trouble, before someone had it run again.
        let its = |seen: &look::Seen| seen.evaluation.as_deref() == Some(id);
        let again = look::reopen(platform, repository.id, its).await?;
        if run.status == RunStatus::Active && !again {
            return Ok(());
        }
    }
    look(platform, hub, repository).await
}

/// Says which pipelines a commit has. The first time, a machine works that
/// out, so ask again until it isn't `waiting`.
async fn answer(platform: &Platform, hub: &Hub, asked: Asked) -> Result<Value> {
    let Asked { repository, commit } = asked;
    if !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("commit: must be a full commit ID".into());
    }
    let commit = commit.to_ascii_lowercase();
    let mut ours = hub.installed.repositories.iter();
    let named = ours.find(|r| r.full_name.eq_ignore_ascii_case(&repository));
    let named = named.ok_or_else(|| format!("{repository} isn't one of ours"))?;
    let fetched = hub.fetch(platform, named, &commit).await?;
    let fetched = fetched.map_err(|why| format!("GitHub: {}", String::from(why)))?;
    let Some(pipe) = &fetched.pipe else {
        return Ok(json!({ "state": "no_pipelines", "source": fetched.source }));
    };
    let origin = Origin {
        repository: named.id,
        head: commit.clone(),
        event: Happened::Evaluate,
        pull_request: None,
        trusted: false,
    };
    let answer = match evaluate(platform, origin, &project(named), &commit, pipe).await? {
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

/// As `pipe run --aws` would name it, from the repository's address.
pub(crate) fn project(repository: &Repository) -> String {
    format!("github.com/{}", repository.full_name)
}

/// The App, and what it's installed on.
pub(crate) struct Hub {
    pub app: Arc<App>,
    pub installed: Installed,
    pub settings: GitHub,
}

impl Hub {
    /// Nothing, if there is no App yet or nobody has approved it.
    async fn open(platform: &Platform) -> Result<Option<Self>> {
        let settings = platform.settings.github.clone();
        let settings = settings.ok_or("this function has no key for GitHub")?;
        let get = platform.secrets.get_secret_value().secret_id(&settings.key);
        let secret = match get.send().await {
            Ok(secret) => secret,
            Err(e) => match e.as_service_error() {
                // It's there from when the platform is installed, but empty.
                Some(GetSecretValueError::ResourceNotFoundException(_)) => return Ok(None),
                _ => return Err(aws(e)),
            },
        };
        let secret = secret.secret_string().ok_or("the App's secret is empty")?;
        // The reason could have some of the key in it.
        let kept: Kept =
            serde_json::from_str(secret).map_err(|_| "the App's secret can't be read")?;
        let Some(installed) = kept.installed else {
            return Ok(None);
        };
        Ok(Some(Self {
            app: Arc::new(App::new(&settings.api, kept.app, &kept.key)?),
            installed,
            settings,
        }))
    }

    /// Leave to ask about one repository.
    pub async fn token(&self, repository: &Repository) -> Result<::github::Result<Token>> {
        let (app, id, repository) = (self.app.clone(), self.installed.id, repository.clone());
        blocking(move || app.token(id, &repository)).await
    }

    /// Puts a commit's source in the bucket, if it isn't there.
    pub async fn fetch(
        &self,
        platform: &Platform,
        repository: &Repository,
        commit: &str,
    ) -> Result<::github::Result<Fetched>> {
        // By number, as another repository can take its name.
        let note = format!("sources/commits/{}/{commit}.json", repository.id);
        if let Some(text) = platform.read_file(&note, 10_000).await? {
            let fetched: Fetched = serde_json::from_slice(&text)?;
            let mut there = platform.is_there(source_key(&fetched.source)).await?;
            if let Some(pipe) = &fetched.pipe {
                there &= platform.is_there(source_key(pipe)).await?;
            }
            if there {
                return Ok(Ok(fetched));
            }
        }

        let token = match self.token(repository).await? {
            Ok(token) => token,
            Err(why) => return Ok(Err(why)),
        };
        let folder = Temporary::new()?;
        let (commit, to) = (commit.to_string(), folder.0.clone());
        let got = blocking(move || {
            token.source(&commit, &to.join("source"))?;
            has_pipe(&to).map_err(|e| Refused::Final(format!("the source: {e}")))
        });
        let has_pipe = match got.await? {
            Ok(has_pipe) => has_pipe,
            Err(why) => return Ok(Err(why)),
        };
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
        Ok(Ok(fetched))
    }
}

/// The client waits for each answer, and mustn't hold up anything else.
pub(crate) async fn blocking<T: Send + 'static>(
    ask: impl FnOnce() -> ::github::Result<T> + Send + 'static,
) -> Result<::github::Result<T>> {
    Ok(tokio::task::spawn_blocking(ask).await?)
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
