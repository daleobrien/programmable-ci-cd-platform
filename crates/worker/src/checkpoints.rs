//! Saving what a job has done so far, for another machine to go on from if
//! this one is lost.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use executor_local::{CHECKPOINT, Single, Stop, archive, copy_changing, remove};
use links::{download, upload_once};
use serde_json::json;

use crate::api::Api;
use crate::caches::{Files, LONGEST, list, megabytes};
use crate::logs::Logs;
use crate::{MOST_BYTES, Notices};

const POLL: Duration = Duration::from_millis(100);

fn packed(state: &Path) -> PathBuf {
    state.join("checkpoint.tar.zst")
}

/// Brings what the last attempt that saved anything left, and says so. An
/// error means that there is something, but not here.
pub fn bring(api: &Api, single: &Single) -> Result<Option<String>, String> {
    if single.attempt == 1 || single.checkpoint_path().is_none() {
        return Ok(None);
    }
    let began = Instant::now();
    let found = api.post("link", &json!("read_checkpoint"))?;
    if found["link"].is_null() {
        return Ok(Some("starts from nothing: none was saved".into()));
    }
    let file = packed(&single.state);
    download(&found["link"], &file)?;
    let size = fs::metadata(&file).map_err(|e| e.to_string())?.len();
    let folder = single.job_folder();
    let unpacked = archive::unpack_cache(&file, &folder);
    let _ = fs::remove_file(&file);
    if let Err(why) = unpacked {
        // It would be as bad on another machine. What there is of it may be
        // only part.
        remove(&folder.join(CHECKPOINT))?;
        let why = format!("starts from nothing: it couldn't be unpacked: {why}");
        return Ok(Some(why));
    }
    let (from, size) = (&found["attempt"], megabytes(size));
    let took = began.elapsed();
    Ok(Some(format!(
        "came from attempt {from}: {size} in {took:.1?}"
    )))
}

pub struct Checkpoints {
    api: Api,
    path: PathBuf,
    every: Duration,
    state: PathBuf,
    begun: Arc<AtomicBool>,
    /// What there was when it was last saved.
    saved: Option<Files>,
    say: Box<dyn Fn(&str) + Send>,
}

impl Checkpoints {
    pub fn of(api: &Api, single: &Single, logs: &Logs) -> Option<Self> {
        let checkpoint = single.pipeline.jobs[&single.job].checkpoint.as_ref()?;
        Some(Self {
            api: api.clone(),
            path: single.checkpoint_path()?,
            every: Duration::from_secs(checkpoint.interval_seconds),
            state: single.state.clone(),
            begun: single.begun.clone(),
            saved: None,
            say: Box::new(logs.listener()),
        })
    }

    /// Saves as often as the job asked, and at once when AWS gives notice:
    /// the job may take all the time that is left to stop.
    pub(crate) fn keep_saving(&mut self, stop: &Stop, notices: &Notices, over: &AtomicBool) {
        let (mut last, mut noticed) = (Instant::now(), 0);
        while !over.load(Ordering::Relaxed) {
            let count = notices.count();
            let due = last.elapsed() >= self.every && !stop.asked();
            if due || count > noticed {
                self.save();
                (last, noticed) = (Instant::now(), count);
            }
            thread::sleep(POLL);
        }
    }

    /// If it can't, the job goes on, and the last one stands.
    pub fn save(&mut self) {
        // Until then, what is there may be only part of the last one.
        if !self.begun.load(Ordering::Acquire) {
            return;
        }
        let copy = self.state.join("saving");
        let what = self.send(&copy);
        let _ = (remove(&copy), remove(&packed(&self.state)));
        match what {
            Ok(None) => {}
            Ok(Some(what)) => (self.say)(&format!("== checkpoint is saved: {what}")),
            Err(why) => (self.say)(&format!("== checkpoint isn't saved: {why}")),
        }
    }

    fn send(&mut self, copy: &Path) -> Result<Option<String>, String> {
        let began = Instant::now();
        if fs::symlink_metadata(&self.path).is_err() {
            return Ok(None);
        }
        // A file that grew while it was packed would spoil the archive.
        remove(copy)?;
        fs::create_dir_all(copy).map_err(|e| e.to_string())?;
        copy_changing(&self.path, &copy.join(CHECKPOINT))?;
        let files = list(copy).map_err(|e| e.to_string())?;
        if self.saved.as_ref() == Some(&files) {
            return Ok(None);
        }
        let file = packed(&self.state);
        archive::pack_cache(copy, &file)?;
        let size = fs::metadata(&file).map_err(|e| e.to_string())?.len();
        if size > MOST_BYTES {
            return Err("it is over 5 GB, even packed".into());
        }
        let wanted = json!({ "write_checkpoint": { "sha256": archive::hash(&file)? } });
        let link = self.api.try_post("link", &wanted)?;
        upload_once(&link, &file, Some(LONGEST))?;
        self.saved = Some(files);
        let took = began.elapsed();
        Ok(Some(format!("{} in {took:.1?}", megabytes(size))))
    }
}
