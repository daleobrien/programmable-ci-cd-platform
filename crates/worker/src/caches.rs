//! Bringing a job the caches that earlier runs left, and keeping its own.
//!
//! A job must do the same without them, so nothing that goes wrong here
//! fails it. It is only said in the job's log.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use executor_local::{Bring, Stop, age, archive, remove};
use links::{download_once, upload_once};
use pipeline_ir::Id;
use serde_json::json;

use crate::api::Api;
use crate::logs::Logs;

/// Past this, building again is likely to be as quick. It is also less than
/// the notice AWS gives before it takes a machine back.
pub const LONGEST: Duration = Duration::from_secs(60);

/// Nothing takes old builds out of a cache, so it is started again after a
/// while.
const OLDEST: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Packed, and before that.
const MOST: u64 = 2_000_000_000;
const MOST_UNPACKED: u64 = 10_000_000_000;

/// Cargo writes this every time. It says what the compiler is, which Cargo
/// can find out again at once.
const ALWAYS_WRITTEN: &str = ".rustc_info.json";

/// What is in a folder, each with what changes when it is written.
pub type Files = BTreeMap<PathBuf, (u32, u64, i64, i64)>;

/// How each cache was when it came.
pub type Brought = Arc<Mutex<BTreeMap<Id, Files>>>;

pub fn bring(
    api: Api,
    state: &Path,
    brought: Brought,
    say: impl Fn(&str) + Send + Sync + 'static,
) -> Bring {
    let file = state.join("cache.tar.zst");
    Box::new(move |id, key, to| {
        let what = fetch(&api, &file, id, key, to).unwrap_or_else(|why| {
            // What there is of it may be only part.
            let left = remove(to).err().unwrap_or_default();
            format!("starts empty, as it couldn't be brought: {why}{left}")
        });
        // Without the list, it only counts as changed.
        if to.exists()
            && let Ok(files) = files(to)
        {
            brought.lock().unwrap().insert(id.clone(), files);
        }
        let _ = fs::remove_file(&file);
        say(&format!("== cache '{id}' {what}"));
    })
}

fn fetch(api: &Api, file: &Path, id: &Id, key: &str, to: &Path) -> Result<String, String> {
    let began = Instant::now();
    let wanted = json!({ "read_cache": { "cache": id, "key": key } });
    let found = api.try_post("link", &wanted)?;
    if found["link"].is_null() {
        return Ok("starts empty: there is none yet".into());
    }
    download_once(&found["link"], file, Some(LONGEST))?;
    let size = megabytes(fs::metadata(file).map_err(|e| e.to_string())?.len());
    archive::unpack_cache(file, to)?;
    if age(to).is_none_or(|age| age > OLDEST) {
        remove(to)?;
        return Ok("starts empty: the last one had grown for 7 days".into());
    }
    let branch = found["branch"].as_str().unwrap_or_default();
    let took = began.elapsed();
    Ok(format!("came from '{branch}': {size} in {took:.1?}"))
}

pub fn keep(
    api: &Api,
    caches: &[(Id, PathBuf)],
    brought: &Brought,
    state: &Path,
    stop: &Stop,
    logs: &Logs,
) {
    // All or none, as files get their times back only if every cache is from
    // the same run.
    let brought = brought.lock().unwrap();
    let same = |(id, folder): &(Id, PathBuf)| {
        let before = brought.get(id);
        before.is_some_and(|before| files(folder).is_ok_and(|now| now == *before))
    };
    if caches.iter().all(same) {
        for (id, _) in caches {
            logs.say(&format!("== cache '{id}' is as it came, so it isn't sent"));
        }
        return;
    }
    let file = state.join("cache.tar.zst");
    for (id, folder) in caches {
        // The machine may be about to go.
        if stop.asked() {
            return;
        }
        // Without one, the job never got as far as using it.
        let Ok(key) = fs::read_to_string(folder.join("key")) else {
            continue;
        };
        let what = send(api, &file, id, &key, folder);
        let what = what.unwrap_or_else(|why| format!("isn't kept: {why}"));
        let _ = fs::remove_file(&file);
        logs.say(&format!("== cache '{id}' {what}"));
    }
}

fn files(folder: &Path) -> std::io::Result<Files> {
    let mut all = list(folder)?;
    // The list of inputs is new each time, and is only good with its cache.
    all.remove(&folder.join("times"));
    all.retain(|path, _| !path.ends_with(ALWAYS_WRITTEN));
    Ok(all)
}

/// Everything in a folder.
pub fn list(folder: &Path) -> std::io::Result<Files> {
    let mut all = Files::new();
    let mut folders = vec![folder.to_path_buf()];
    while let Some(next) = folders.pop() {
        for entry in fs::read_dir(&next)? {
            let entry = entry?;
            let (path, meta) = (entry.path(), entry.metadata()?);
            let mut what = (meta.mode(), meta.len(), meta.mtime(), meta.mtime_nsec());
            if meta.is_dir() {
                folders.push(path.clone());
                // Its own time changes with what is in it, listed anyway.
                what = (meta.mode(), 0, 0, 0);
            }
            all.insert(path, what);
        }
    }
    Ok(all)
}

fn send(api: &Api, file: &Path, id: &Id, key: &str, folder: &Path) -> Result<String, String> {
    let began = Instant::now();
    let unpacked = size(folder).map_err(|e| e.to_string())?;
    if unpacked > MOST_UNPACKED {
        return Err(format!("it has {}", megabytes(unpacked)));
    }
    archive::pack_cache(folder, file)?;
    let size = fs::metadata(file).map_err(|e| e.to_string())?.len();
    if size > MOST {
        return Err(format!("it has {}, even packed", megabytes(size)));
    }
    let sha256 = archive::hash(file)?;
    let wanted = json!({ "write_cache": { "cache": id, "key": key, "sha256": sha256 } });
    let link = api.try_post("link", &wanted)?;
    upload_once(&link, file, Some(LONGEST))?;
    let took = began.elapsed();
    Ok(format!("is kept: {} in {took:.1?}", megabytes(size)))
}

pub fn megabytes(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1e6)
}

fn size(folder: &Path) -> std::io::Result<u64> {
    let mut total = 0;
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        total += match meta.is_dir() {
            true => size(&entry.path())?,
            false => meta.len(),
        };
    }
    Ok(total)
}
