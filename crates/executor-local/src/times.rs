//! Giving inputs times that go with what caches were built from.
//!
//! Cargo, Make and others build again if a source is newer than what they
//! built from it. Every input is new to a job, so all of it would be built
//! again each time. An input is therefore given the time it had when a cache
//! was kept, but only if it has the same contents as then. Any other gets a
//! time after everything in the cache, so that it is always built again.
//!
//! Times are in whole seconds, as archives keep no more than that.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustix::fs::{AtFlags, CWD, Timespec, Timestamps, utimensat};
use sha2::{Digest, Sha256};

use crate::files;

/// Inputs by path, each with a digest of its path and what is there.
pub type Inputs = BTreeMap<PathBuf, String>;

/// What a cache remembers of the inputs that it was built from.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Times {
    /// The same in every cache that a job kept at one time.
    pub stamp: String,
    /// When it was first empty.
    pub begun: u64,
    /// After everything in it was made.
    pub saved: u64,
    /// By digest.
    files: BTreeMap<String, u64>,
}

impl Times {
    pub fn read(file: &Path) -> Option<Self> {
        let text = fs::read_to_string(file).ok()?;
        let mut lines = text.lines().map(|line| line.split_once(' '));
        let mut next = |name: &str| match lines.next()?? {
            (found, value) if found == name => Some(value),
            _ => None,
        };
        let stamp = next("stamp")?.to_string();
        let begun = next("begun")?.parse().ok()?;
        let saved = next("saved")?.parse().ok()?;
        let files = lines.map(|line| {
            let (digest, time) = line?;
            Some((digest.to_string(), time.parse().ok()?))
        });
        Some(Self {
            stamp,
            begun,
            saved,
            files: files.collect::<Option<_>>()?,
        })
    }

    pub fn write(&self, file: &Path) -> Result<(), String> {
        let Self {
            stamp,
            begun,
            saved,
            files,
        } = self;
        let mut text = format!("stamp {stamp}\nbegun {begun}\nsaved {saved}\n");
        for (digest, time) in files {
            text += &format!("{digest} {time}\n");
        }
        files::at(file, fs::write(file, text))
    }
}

/// How long ago the cache in a folder was first empty, if it says.
pub fn age(cache: &Path) -> Option<Duration> {
    let times = Times::read(&cache.join("times"))?;
    Some(Duration::from_secs(now().saturating_sub(times.begun)))
}

/// The inputs of a job, as they are and with the times they were given.
pub struct Given {
    inputs: Inputs,
    times: BTreeMap<String, u64>,
    begun: u64,
}

pub fn now() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.unwrap_or_default().as_secs()
}

/// Everything in a workspace, but for Git's own folders and `except`.
pub fn inputs(workspace: &Path, except: Option<&Path>) -> Result<Inputs, String> {
    let mut found = Inputs::new();
    let mut folders = vec![PathBuf::new()];
    while let Some(folder) = folders.pop() {
        let path = workspace.join(&folder);
        for entry in files::at(&path, fs::read_dir(&path))? {
            let entry = files::at(&path, entry)?;
            let inside = folder.join(entry.file_name());
            if entry.file_name() == ".git" || except == Some(&entry.path()) {
                continue;
            }
            if files::at(&entry.path(), entry.file_type())?.is_dir() {
                folders.push(inside.clone());
            }
            // One that can't be read is always new.
            if let Ok(digest) = digest(workspace, &inside) {
                found.insert(inside, digest);
            }
        }
    }
    Ok(found)
}

fn digest(workspace: &Path, inside: &Path) -> io::Result<String> {
    let path = workspace.join(inside);
    let meta = fs::symlink_metadata(&path)?;
    let mut hash = Sha256::new();
    let mut part = |bytes: &[u8]| {
        hash.update((bytes.len() as u64).to_be_bytes());
        hash.update(bytes);
    };
    part(inside.as_os_str().as_bytes());
    if meta.is_symlink() {
        part(b"link");
        part(fs::read_link(&path)?.as_os_str().as_bytes());
    } else if meta.is_dir() {
        // A folder changes when something is added to it or taken away.
        part(b"folder");
        let names = fs::read_dir(&path)?.map(|entry| Ok(entry?.file_name()));
        let mut names = names.collect::<io::Result<Vec<_>>>()?;
        names.sort();
        names.iter().for_each(|name| part(name.as_bytes()));
    } else {
        part(b"file");
        part(&meta.permissions().mode().to_be_bytes());
        io::copy(&mut File::open(&path)?, &mut hash)?;
    }
    Ok(hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Gives every input its time: an old one if `cache` was built from the same.
pub fn give(workspace: &Path, inputs: Inputs, cache: Option<&Times>) -> Result<Given, String> {
    // The clock of the machine that kept the cache may be ahead of this one.
    let new = now().max(cache.map_or(0, |c| c.saved));
    let mut times = BTreeMap::new();
    for (inside, digest) in &inputs {
        let old = cache.and_then(|c| c.files.get(digest));
        let time = *old.unwrap_or(&new);
        let path = workspace.join(inside);
        let second = Timespec {
            tv_sec: time as _,
            tv_nsec: 0,
        };
        let both = Timestamps {
            last_access: second,
            last_modification: second,
        };
        let set = utimensat(CWD, &path, &both, AtFlags::SYMLINK_NOFOLLOW);
        files::at(&path, set.map_err(io::Error::from))?;
        times.insert(digest.clone(), time);
    }
    Ok(Given {
        inputs,
        times,
        begun: cache.map_or(new, |c| c.begun),
    })
}

impl Given {
    /// What to remember now that the job is over.
    ///
    /// A job may have changed an input and then built from it, and may not
    /// do that the next time. So one that isn't as it was given is left out,
    /// and is new next time. Its time shows a change that was undone, and its
    /// digest one that kept the time.
    pub fn untouched(self, workspace: &Path, stamp: &str) -> Times {
        let mut files = self.times;
        for (inside, given) in self.inputs {
            let meta = fs::symlink_metadata(workspace.join(&inside));
            let same = meta.is_ok_and(|m| {
                m.mtime_nsec() == 0 && files.get(&given).is_some_and(|t| *t as i64 == m.mtime())
            }) && digest(workspace, &inside).is_ok_and(|d| d == given);
            if !same {
                files.remove(&given);
            }
        }
        Times {
            stamp: stamp.into(),
            begun: self.begun,
            saved: now() + 1,
            files,
        }
    }
}
