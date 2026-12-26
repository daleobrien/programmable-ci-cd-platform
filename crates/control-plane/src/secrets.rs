//! Secrets that a function reads as it runs, as they can change or not be there
//! yet: the platform's own, and those that jobs ask for.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use aws_sdk_secretsmanager::operation::get_secret_value::GetSecretValueError;

use pipeline_ir::{Id, Job, Value};

use crate::{Platform, Result, Run, aws};

/// When it was read, and what it was. No function has more than one of the
/// platform's own.
#[derive(Default)]
pub struct Remembered(Mutex<Option<(Instant, Option<String>)>>);

impl Platform {
    /// Nothing, if it has nothing in it yet. What it gives may be this old.
    pub(crate) async fn secret(&self, name: &str, age: Duration) -> Result<Option<String>> {
        let remembered = &self.remembered.0;
        let there = remembered.lock().map_err(|e| e.to_string())?.clone();
        if let Some((when, secret)) = there
            && when.elapsed() < age
        {
            return Ok(secret);
        }
        let secret = self.read_secret(name).await?;
        *remembered.lock().map_err(|e| e.to_string())? = Some((Instant::now(), secret.clone()));
        Ok(secret)
    }

    async fn read_secret(&self, name: &str) -> Result<Option<String>> {
        let get = self.secrets.get_secret_value().secret_id(name);
        match get.send().await {
            // An empty one would let anyone sign.
            Ok(secret) => Ok(secret
                .secret_string()
                .filter(|s| !s.is_empty())
                .map(String::from)),
            Err(e) => match e.as_service_error() {
                Some(GetSecretValueError::ResourceNotFoundException(_)) => Ok(None),
                // As when it has been removed, and could still be restored.
                Some(GetSecretValueError::InvalidRequestException(_)) => Ok(None),
                _ => Err(aws(e)),
            },
        }
    }

    /// What a job gets: only the secrets that it names, and only in a run of
    /// the default branch. Or why it can't have them.
    pub(crate) async fn secrets_for(
        &self,
        run: &Run,
        job: &Job,
    ) -> Result<std::result::Result<BTreeMap<Id, String>, String>> {
        let mut found = BTreeMap::new();
        let mut missing = Vec::new();
        for id in named(job) {
            let Some(origin) = run.origin.as_ref().filter(|origin| origin.trusted) else {
                return Ok(Err(NOT_HERE.into()));
            };
            let key = limits::secret_key(origin.repository, id.as_str());
            match self.read_secret(&key).await? {
                Some(secret) => drop(found.insert(id.clone(), secret)),
                None => missing.push(id.as_str()),
            }
        }
        Ok(match &missing[..] {
            [] => Ok(found),
            _ => Err(format!(
                "nobody has given this repository's secret '{}'; pipe-aws secret does that",
                missing.join("', or '")
            )),
        })
    }
}

/// Anyone can propose a change that prints a secret. Only what is on the
/// default branch has been agreed to.
pub(crate) const NOT_HERE: &str =
    "it asks for secrets, which only runs that GitHub started for the default branch get";

/// Whether a job asks for secrets that it can't have in this run.
pub(crate) fn kept_from(run: &Run, job: &Job) -> bool {
    let trusted = run.origin.as_ref().is_some_and(|origin| origin.trusted);
    !trusted && !named(job).is_empty()
}

fn named(job: &Job) -> BTreeSet<&Id> {
    let values = job.actions.iter().flat_map(|action| action.env.values());
    let named = values.filter_map(|value| match value {
        Value::Secret(id) => Some(id),
        _ => None,
    });
    named.collect()
}
