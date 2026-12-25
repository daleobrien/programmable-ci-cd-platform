//! Packing files to send to another machine: a `tar.gz` that keeps
//! permissions, links and empty folders.

use std::fs::File;
use std::path::Path;

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;

use crate::files::at;

/// Packs a file or folder under its own name.
pub fn pack(from: &Path, archive: &Path) -> Result<(), String> {
    let name = from.file_name().ok_or("there is no name to pack under")?;
    let mut tar = create(archive)?;
    let added = if at(from, std::fs::symlink_metadata(from))?.is_dir() {
        tar.append_dir_all(name, from)
    } else {
        tar.append_path_with_name(from, name)
    };
    at(from, added)?;
    finish(tar, archive)
}

/// Packs what is in a folder, without the folder.
pub fn pack_contents(folder: &Path, archive: &Path) -> Result<(), String> {
    let mut tar = create(archive)?;
    at(folder, tar.append_dir_all("", folder))?;
    finish(tar, archive)
}

/// Unpacks into a folder. Files that are `new` get the current time: with an
/// older one, Cargo could take what it built from an earlier version as up
/// to date.
pub fn unpack(archive: &Path, folder: &Path, new: bool) -> Result<(), String> {
    at(folder, std::fs::create_dir_all(folder))?;
    let mut tar = tar::Archive::new(GzDecoder::new(at(archive, File::open(archive))?));
    tar.set_preserve_permissions(true);
    tar.set_preserve_mtime(!new);
    // This refuses to write outside the folder.
    at(folder, tar.unpack(folder))
}

/// Packs a cache. They can be large, so this uses every CPU, and a format
/// that is quicker both ways.
pub fn pack_cache(folder: &Path, archive: &Path) -> Result<(), String> {
    let file = at(archive, File::create(archive))?;
    let mut zip = at(archive, zstd::Encoder::new(file, 1))?;
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    at(archive, zip.multithread(cpus as u32))?;
    let mut tar = tar::Builder::new(zip);
    tar.follow_symlinks(false);
    at(folder, tar.append_dir_all("", folder))?;
    let zip = at(archive, tar.into_inner())?;
    at(archive, zip.finish()).map(drop)
}

/// Unpacks a cache with the times it had, to the second.
pub fn unpack_cache(archive: &Path, folder: &Path) -> Result<(), String> {
    at(folder, std::fs::create_dir_all(folder))?;
    let zip = at(
        archive,
        zstd::Decoder::new(at(archive, File::open(archive))?),
    )?;
    let mut tar = tar::Archive::new(zip);
    tar.set_preserve_permissions(true);
    at(folder, tar.unpack(folder))
}

type Tar = tar::Builder<GzEncoder<File>>;

fn create(archive: &Path) -> Result<Tar, String> {
    let file = at(archive, File::create(archive))?;
    // The network is quicker than squeezing harder.
    let mut tar = tar::Builder::new(GzEncoder::new(file, Compression::fast()));
    tar.follow_symlinks(false);
    Ok(tar)
}

fn finish(tar: Tar, archive: &Path) -> Result<(), String> {
    let zip = at(archive, tar.into_inner())?;
    at(archive, zip.finish()).map(drop)
}

/// The SHA-256 of a file.
pub fn hash(path: &Path) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    at(
        path,
        std::io::copy(&mut at(path, File::open(path))?, &mut hash),
    )?;
    Ok(hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
}
