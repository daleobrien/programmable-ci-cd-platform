//! Packing GitHub's archives again.
//!
//! The same files always make the same archive: it has no times or owners in
//! it. So its hash says what is in it, whichever commit that came from.

use std::io::{Error, Read, Result, Write};
use std::path::{Component, Path, PathBuf};

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use tar::{Archive, Builder, EntryType, Header};

/// The most that a source may be once it's unpacked.
const MOST_UNPACKED: u64 = 8 << 30;

/// Leaves out the one folder that everything is in.
pub fn without_top(from: impl Read, to: impl Write) -> Result<()> {
    let kept = pack(from, to, |path| {
        let mut parts = path.components();
        parts.next();
        Some(parts.as_path().to_path_buf())
    })?;
    match kept {
        0 => Err(Error::other("there is nothing in it")),
        _ => Ok(()),
    }
}

/// Keeps one folder, by the same name. Gives how many things were in it.
pub fn part(from: impl Read, folder: &Path, to: impl Write) -> Result<usize> {
    pack(from, to, |path| {
        path.starts_with(folder).then(|| path.to_path_buf())
    })
}

fn pack(
    from: impl Read,
    to: impl Write,
    place: impl Fn(&Path) -> Option<PathBuf>,
) -> Result<usize> {
    let mut from = Archive::new(GzDecoder::new(from).take(MOST_UNPACKED));
    let mut to = Builder::new(GzEncoder::new(to, Compression::fast()));
    let mut kept = 0;
    for entry in from.entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        // What Git tells `tar` about the commit.
        if matches!(kind, EntryType::XGlobalHeader) {
            continue;
        }
        let path = entry.path()?.into_owned();
        let plain = |part| matches!(part, Component::Normal(_));
        if !path.components().all(plain) {
            return Err(Error::other(format!("a bad path: {}", path.display())));
        }
        let Some(path) = place(&path).filter(|p| !p.as_os_str().is_empty()) else {
            continue;
        };
        let mut header = Header::new_gnu();
        header.set_entry_type(kind);
        header.set_mtime(0);
        header.set_size(0);
        match kind {
            EntryType::Regular => {
                let runs = entry.header().mode()? & 0o100 != 0;
                header.set_mode(if runs { 0o755 } else { 0o644 });
                header.set_size(entry.size());
                to.append_data(&mut header, path, &mut entry)?;
            }
            EntryType::Directory => {
                header.set_mode(0o755);
                to.append_data(&mut header, path, std::io::empty())?;
            }
            EntryType::Symlink => {
                let link = entry
                    .link_name()?
                    .ok_or(Error::other("a link to nothing"))?;
                header.set_mode(0o777);
                to.append_link(&mut header, path, link)?;
            }
            _ => return Err(Error::other(format!("{} isn't a file", path.display()))),
        }
        kept += 1;
    }
    to.into_inner()?.finish()?.flush()?;
    Ok(kept)
}
