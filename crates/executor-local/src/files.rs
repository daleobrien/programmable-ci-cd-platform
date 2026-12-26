//! Moving folders about.

use std::fs::{self, File, Permissions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::time::SystemTime;

/// Says which file an error is about.
pub fn at<T>(path: &Path, result: io::Result<T>) -> Result<T, String> {
    result.map_err(|e| format!("{}: {e}", path.display()))
}

/// Copies a file, link or folder, adding to a folder that's already there.
/// Permissions, times and links come out the same. Where the disk can, files
/// share their contents until one is changed.
pub fn copy(from: &Path, to: &Path) -> Result<(), String> {
    copy_with(from, to, false)
}

/// The same, for a folder that something is still writing to. What goes away
/// meanwhile is left out.
pub fn copy_changing(from: &Path, to: &Path) -> Result<(), String> {
    copy_with(from, to, true)
}

fn copy_with(from: &Path, to: &Path, changing: bool) -> Result<(), String> {
    let meta = at(from, fs::symlink_metadata(from))?;
    if meta.is_dir() {
        // A link in the way would send the files somewhere else.
        if !fs::symlink_metadata(to).is_ok_and(|m| m.is_dir()) {
            remove(to)?;
            at(to, fs::create_dir_all(to))?;
        }
        for entry in at(from, fs::read_dir(from))? {
            let name = at(from, entry)?.file_name();
            let inside = from.join(&name);
            let copied = copy_with(&inside, &to.join(&name), changing);
            let gone = || {
                let meta = fs::symlink_metadata(&inside);
                meta.is_err_and(|e| e.kind() == ErrorKind::NotFound)
            };
            if copied.is_err() && !(changing && gone()) {
                return copied;
            }
        }
        // Last, as a read-only folder can't be added to.
        at(to, fs::set_permissions(to, meta.permissions()))?;
        return Ok(());
    }
    if let Some(parent) = to.parent() {
        at(parent, fs::create_dir_all(parent))?;
    }
    remove(to)?;
    if meta.is_symlink() {
        let target = at(from, fs::read_link(from))?;
        return at(to, symlink(target, to));
    }
    if !meta.is_file() {
        return Err(format!("{}: not a file, folder or link", from.display()));
    }
    at(from, fs::copy(from, to))?;
    let modified = at(from, meta.modified())?;
    set_modified(to, modified)
}

pub fn set_modified(path: &Path, time: SystemTime) -> Result<(), String> {
    match File::open(path) {
        Ok(file) => at(path, file.set_modified(time)),
        // Not even its owner may read it, so nothing will compare its time.
        Err(e) if e.kind() == ErrorKind::PermissionDenied => Ok(()),
        Err(e) => at(path, Err(e)),
    }
}

/// Removes whatever is there, if anything is.
pub fn remove(path: &Path) -> Result<(), String> {
    let meta = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        other => at(path, other)?,
    };
    if !meta.is_dir() {
        return at(path, fs::remove_file(path));
    }
    if fs::remove_dir_all(path).is_ok() {
        return Ok(());
    }
    // Some tools, such as Go, make the folders they download read-only.
    unlock(path)?;
    at(path, fs::remove_dir_all(path))
}

fn unlock(folder: &Path) -> Result<(), String> {
    at(
        folder,
        fs::set_permissions(folder, Permissions::from_mode(0o700)),
    )?;
    for entry in at(folder, fs::read_dir(folder))? {
        let entry = at(folder, entry)?;
        if at(folder, entry.file_type())?.is_dir() {
            unlock(&entry.path())?;
        }
    }
    Ok(())
}

/// Moves something within the state folder, making the folder it goes in.
pub fn rename(from: &Path, to: &Path) -> Result<(), String> {
    if let Some(parent) = to.parent() {
        at(parent, fs::create_dir_all(parent))?;
    }
    at(from, fs::rename(from, to))
}
