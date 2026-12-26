//! What is known of each repository on GitHub, in DynamoDB.
//!
//! ```text
//! pk          sk              
//! REPO#<id>   SETTINGS        what whoever runs the platform allows it
//! REPO#<id>   USE             jobs and CPUs in use, in `store.rs`
//! REPO#<id>   LOOKED          there once it has first been looked at
//! REPO#<id>   REF#<name>      a branch or pull request, as last seen
//! REPO#<id>   COMMIT#<c>#<r>  a run for a commit, and the checks that show it
//! REPO#<id>   OPEN#<run>      there while those checks have more to say
//! REPO#<id>   PRESS#<t>#<id>  a button that was pressed, and dealt with
//! ```
//!
//! Only the function for GitHub writes these, but for the first two, and one
//! at a time for a repository.

use aws_sdk_dynamodb::types::AttributeValue;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::store::{get, text};
use crate::{Platform, Result, aws};

/// What a repository may do here. Anyone who can push to it can use all of it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Repository {
    /// Whether pushes and pull requests start anything.
    pub enabled: bool,
    /// Jobs at once.
    pub jobs: u64,
    /// CPUs at once, so also the most that one job can have.
    pub cpus: u64,
    /// The longest timeout that a job may have.
    pub job_hours: u64,
    /// Jobs that aren't to run here, each as `pipeline.job`.
    pub leave_out: Vec<String>,
}

impl Default for Repository {
    fn default() -> Self {
        Self {
            enabled: true,
            jobs: 4,
            cpus: 16,
            job_hours: 2,
            leave_out: Vec::new(),
        }
    }
}

/// Where a repository's items are.
pub fn repository_key(id: u64) -> String {
    format!("REPO#{id}")
}

impl Platform {
    pub(crate) async fn repository(&self, id: u64) -> Result<Repository> {
        let there = self.notes(id, "SETTINGS").await?.pop();
        Ok(there.map(|(_, settings)| settings).unwrap_or_default())
    }

    /// What is noted about a repository under names that start with this, each
    /// with the rest of its name.
    pub(crate) async fn notes<T: DeserializeOwned>(
        &self,
        id: u64,
        prefix: &str,
    ) -> Result<Vec<(String, T)>> {
        let query = self.db.query().table_name(&self.settings.table);
        let mut pages = query
            .key_condition_expression("pk = :pk AND begins_with(sk, :prefix)")
            .expression_attribute_values(":pk", text(repository_key(id)))
            .expression_attribute_values(":prefix", text(prefix))
            .consistent_read(true)
            .into_paginator()
            .items()
            .send();
        let mut notes = Vec::new();
        while let Some(item) = pages.next().await {
            let item = item.map_err(aws)?;
            let name = get(&item, "sk").unwrap_or_default();
            let name = name.strip_prefix(prefix).unwrap_or_default().into();
            let note = get(&item, "note").ok_or("a note has nothing in it")?;
            notes.push((name, serde_json::from_str(&note)?));
        }
        Ok(notes)
    }

    pub(crate) async fn note(&self, id: u64, name: &str, note: &impl Serialize) -> Result<()> {
        let put = self.db.put_item().table_name(&self.settings.table);
        let put = put
            .item("pk", text(repository_key(id)))
            .item("sk", text(name))
            .item("note", text(serde_json::to_string(note)?));
        put.send().await.map(drop).map_err(aws)
    }

    pub(crate) async fn forget(&self, id: u64, name: &str) -> Result<()> {
        let delete = self.db.delete_item().table_name(&self.settings.table);
        let delete = delete
            .key("pk", text(repository_key(id)))
            .key("sk", text(name));
        delete.send().await.map(drop).map_err(aws)
    }

    pub(crate) async fn is_paused(&self) -> Result<bool> {
        let query = self.db.query().table_name(&self.settings.table);
        let query = query
            .key_condition_expression("pk = :pk")
            .expression_attribute_values(":pk", text("PLATFORM"))
            .consistent_read(true);
        let found = query.send().await.map_err(aws)?;
        let paused = found.items().first().and_then(|item| item.get("paused"));
        Ok(paused == Some(&AttributeValue::Bool(true)))
    }
}
