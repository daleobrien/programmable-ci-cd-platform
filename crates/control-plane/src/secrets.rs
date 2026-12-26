//! A secret that a function reads as it runs, as it can change or not be there
//! yet.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use aws_sdk_secretsmanager::operation::get_secret_value::GetSecretValueError;

use crate::{Platform, Result, aws};

/// When it was read, and what it was. No function has more than one.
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
        let get = self.secrets.get_secret_value().secret_id(name);
        let secret = match get.send().await {
            // An empty one would let anyone sign.
            Ok(secret) => secret
                .secret_string()
                .filter(|s| !s.is_empty())
                .map(String::from),
            Err(e) => match e.as_service_error() {
                Some(GetSecretValueError::ResourceNotFoundException(_)) => None,
                _ => return Err(aws(e)),
            },
        };
        *remembered.lock().map_err(|e| e.to_string())? = Some((Instant::now(), secret.clone()));
        Ok(secret)
    }
}
