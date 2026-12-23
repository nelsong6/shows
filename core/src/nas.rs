//! Where the library's `S:\` paths are on this computer. The database holds Windows
//! paths, and the round order hashes them, so they stay as they are everywhere; only
//! the moment a file or folder is opened goes through [`local`], and a folder found on
//! disk goes back through [`shown`]. On Windows both change nothing.

use std::path::{Path, PathBuf};

/// The share's folder on a computer without drive letters, or `SHOWS_NAS_ROOT`.
pub const DEFAULT_ROOT: &str = "/mnt/files";

pub fn root() -> PathBuf {
    std::env::var_os("SHOWS_NAS_ROOT")
        .filter(|s| !s.is_empty())
        .map_or_else(|| DEFAULT_ROOT.into(), PathBuf::from)
}

/// The path to open for a library path.
pub fn local(path: &str) -> PathBuf {
    if cfg!(windows) {
        return path.into();
    }
    under(&root(), path)
}

/// The library path of a path found on disk.
pub fn shown(path: &Path) -> String {
    if cfg!(windows) {
        return path.to_string_lossy().into_owned();
    }
    above(&root(), path)
}

/// Whether the share answers, so a file not found on it is really not there.
/// An unmounted share is an empty folder, which exists.
pub fn answers() -> bool {
    std::fs::read_dir(root()).is_ok_and(|mut entries| entries.next().is_some())
}

fn under(root: &Path, path: &str) -> PathBuf {
    match path.get(..2) {
        Some(drive) if drive.eq_ignore_ascii_case("s:") => path[2..]
            .split(['\\', '/'])
            .filter(|part| !part.is_empty())
            .fold(root.to_path_buf(), |at, part| at.join(part)),
        _ => path.into(),
    }
}

fn above(root: &Path, path: &Path) -> String {
    match path.strip_prefix(root) {
        Ok(rest) => format!("S:\\{}", rest.to_string_lossy().replace('/', "\\")),
        Err(_) => path.to_string_lossy().into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_library_path_goes_to_the_share_and_back() {
        let root = Path::new("/mnt/files");
        let library = r"S:\Jellyfin\Shows\Fallout (2024)\Fallout - Season 2";
        let there = root
            .join("Jellyfin")
            .join("Shows")
            .join("Fallout (2024)")
            .join("Fallout - Season 2");
        assert_eq!(under(root, library), there);
        assert_eq!(under(root, r"s:\shows.db"), root.join("shows.db"));
        assert_eq!(above(root, &there), library);
    }

    #[test]
    fn a_path_off_the_share_stays_as_it_is() {
        let root = Path::new("/mnt/files");
        assert_eq!(under(root, "/tmp/show"), Path::new("/tmp/show"));
        assert_eq!(above(root, Path::new("/tmp/show")), "/tmp/show");
    }
}
