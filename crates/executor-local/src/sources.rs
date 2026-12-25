//! Taking a copy of each source when a run starts, so that every job sees the
//! same files whatever is edited meanwhile.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use pipeline_ir::Source;

use crate::files;

/// A folder that a source is taken from.
pub struct Checkout {
    top: PathBuf,
    pub commit: String,
    /// Empty if there isn't one.
    pub branch: String,
    /// Where it's shared, such as `github.com/someone/thing`, or nothing.
    pub project: String,
    pub changed: bool,
}

impl Checkout {
    pub fn open(folder: &Path) -> Result<Self, String> {
        let top = git(folder, &["rev-parse", "--show-toplevel"])
            .map_err(|_| format!("{} is not in a Git repository", folder.display()))?;
        let top = PathBuf::from(OsStr::from_bytes(top.trim_ascii_end()));
        let line = |args: &[&str]| {
            let text = git(&top, args).unwrap_or_default();
            String::from_utf8_lossy(text.trim_ascii()).into_owned()
        };
        Ok(Self {
            // Neither exists before the first commit, or the branch in the
            // middle of a rebase.
            commit: line(&["rev-parse", "--verify", "--quiet", "HEAD"]),
            branch: line(&["symbolic-ref", "--quiet", "--short", "HEAD"]),
            project: project(&line(&["remote", "get-url", "origin"])),
            changed: !git(&top, &["status", "--porcelain"])?.is_empty(),
            top,
        })
    }
}

/// The part of a remote's address that names the project, however it's
/// written. That leaves out any password. A folder on this machine isn't one.
fn project(url: &str) -> String {
    let rest = match url.split_once("://") {
        Some(("https" | "http" | "ssh" | "git", rest)) => rest.to_string(),
        Some(_) => return String::new(),
        // As in `git@github.com:someone/thing`.
        None => match url.split_once(':') {
            Some((host, path)) if !host.contains('/') => format!("{host}/{path}"),
            _ => return String::new(),
        },
    };
    let rest = rest.split(['?', '#']).next().unwrap_or_default();
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = host.rsplit('@').next().unwrap_or_default();
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    match host.is_empty() || path.is_empty() {
        true => String::new(),
        false => format!("{}/{path}", host.to_lowercase()),
    }
}

#[test]
fn a_project_is_the_same_however_its_address_is_written() {
    for url in [
        "https://github.com/a/b.git",
        "https://GitHub.com/a/b/",
        "https://me:secret@github.com/a/b",
        "https://github.com/a/b.git?token=secret",
        "ssh://git@github.com/a/b.git",
        "git@github.com:a/b.git",
    ] {
        assert_eq!(project(url), "github.com/a/b", "{url}");
    }
    for url in [
        "",
        "/some/folder",
        "../b",
        "file:///some/folder",
        "https://github.com/",
    ] {
        assert_eq!(project(url), "", "{url}");
    }
}

impl std::fmt::Display for Checkout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let commit = self.commit.get(..12).unwrap_or("no commit");
        write!(f, "{} at {commit}", self.top.display())?;
        if self.changed {
            write!(f, ", with uncommitted changes")?;
        }
        Ok(())
    }
}

/// Puts a source's files in `to`. A checkout's are its working files, less
/// those Git ignores.
pub fn take(source: &Source, checkout: Option<&Checkout>, to: &Path) -> Result<(), String> {
    files::at(to, fs::create_dir_all(to))?;
    let (Source::Triggering { keep_git } | Source::Git { keep_git, .. }) = source;
    match (source, checkout) {
        (_, Some(checkout)) => take_checkout(checkout, *keep_git, to)?,
        (Source::Git { url, commit, .. }, None) => {
            git(to, &["init", "--quiet"])?;
            git(to, &["remote", "add", "origin", url])?;
            git(to, &["fetch", "--quiet", "--depth=1", "origin", commit])?;
            git(to, &["checkout", "--quiet", "--detach", "FETCH_HEAD"])?;
            if !keep_git {
                files::remove(&to.join(".git"))?;
            }
        }
        (Source::Triggering { .. }, None) => return Err("there is no folder to take".into()),
    }
    Ok(())
}

fn take_checkout(checkout: &Checkout, keep_git: bool, to: &Path) -> Result<(), String> {
    let top = &checkout.top;
    if keep_git {
        let from = top.to_str().ok_or("the repository's path isn't text")?;
        git(
            to,
            &[
                "clone",
                "--quiet",
                "--no-checkout",
                "--no-hardlinks",
                from,
                ".",
            ],
        )?;
        if !checkout.commit.is_empty() {
            git(to, &["reset", "--quiet"])?;
        }
    }
    let list = git(
        top,
        &[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ],
    )?;
    let now = SystemTime::now();
    for name in list.split(|b| *b == 0).filter(|name| !name.is_empty()) {
        let name = Path::new(OsStr::from_bytes(name));
        let (from, to) = (top.join(name), to.join(name));
        let Ok(meta) = fs::symlink_metadata(&from) else {
            continue; // deleted, but not yet in a commit
        };
        if meta.is_dir() {
            // A submodule, or a repository inside this one: left empty, as a
            // plain checkout would.
            files::at(&to, fs::create_dir_all(&to))?;
            continue;
        }
        files::copy(&from, &to)?;
        // With an older time, Cargo could take what it built from an earlier
        // version of a file as up to date.
        if meta.is_file() {
            files::set_modified(&to, now)?;
        }
    }
    Ok(())
}

fn git(folder: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let ran = Command::new("git")
        .args(args)
        .current_dir(folder)
        // Set when we're started by a Git hook, and about another repository.
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_PREFIX")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(|e| format!("can't run git: {e}"))?;
    if ran.status.success() {
        Ok(ran.stdout)
    } else {
        let why = String::from_utf8_lossy(&ran.stderr);
        Err(format!("git {} failed: {}", args[0], why.trim()))
    }
}
