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
//! REPO#<id>   OFFER#<id>      what someone can start by hand, in `by_hand.rs`
//! REPOSITORIES                the names of them all
//! ```
//!
//! Only the function for GitHub writes these, but for the first two, and one
//! at a time for a repository.

use ::github::Repository as Named;
use aws_sdk_dynamodb::types::AttributeValue;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::store::{get, text};
use crate::{Platform, Repository, Result, aws, repository_key};

const ALL: &str = "REPOSITORIES";

impl Platform {
    /// Notes which there are, for the pages, which can't ask the App.
    pub(crate) async fn note_repositories(&self, all: &[Named]) -> Result<()> {
        if self.repositories().await? == all {
            return Ok(());
        }
        self.put_note(ALL.into(), ALL, &all).await
    }

    pub(crate) async fn repositories(&self) -> Result<Vec<Named>> {
        let there = self.notes_at(ALL.into(), ALL).await?.pop();
        Ok(there.map(|(_, all)| all).unwrap_or_default())
    }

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
        self.notes_at(repository_key(id), prefix).await
    }

    async fn notes_at<T: DeserializeOwned>(
        &self,
        key: String,
        prefix: &str,
    ) -> Result<Vec<(String, T)>> {
        let query = self.db.query().table_name(&self.settings.table);
        let mut pages = query
            .key_condition_expression("pk = :pk AND begins_with(sk, :prefix)")
            .expression_attribute_values(":pk", text(key))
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
        self.put_note(repository_key(id), name, note).await
    }

    async fn put_note(&self, key: String, name: &str, note: &impl Serialize) -> Result<()> {
        let put = self.db.put_item().table_name(&self.settings.table);
        let put = put
            .item("pk", text(key))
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
