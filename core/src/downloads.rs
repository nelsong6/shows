//! Which episodes this PC has downloaded, on disk, so a downloaded file that
//! is gone is told from one that was never here (contract C13). Shows takes a
//! file off the record before deleting it itself, so whatever is recorded and
//! gone was deleted by something else, also while Shows was closed.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub struct Downloads {
    file: PathBuf,
    known: Mutex<BTreeSet<PathBuf>>,
}

impl Downloads {
    /// The record kept in `file`: one path a line, as JSON.
    pub fn open(file: PathBuf) -> Arc<Downloads> {
        let known = match fs::read_to_string(&file) {
            Ok(text) => text
                .lines()
                .filter_map(|line| match serde_json::from_str(line) {
                    Ok(path) => Some(path),
                    Err(e) => {
                        log::error!("a line of {file:?} can't be read: {e}: {line}");
                        None
                    }
                })
                .collect(),
            Err(e) => {
                if e.kind() != io::ErrorKind::NotFound {
                    log::error!("the record of downloaded episodes can't be read: {file:?}: {e}");
                }
                BTreeSet::new()
            }
        };
        Arc::new(Downloads {
            file,
            known: Mutex::new(known),
        })
    }

    /// `path` is here, whole.
    pub fn add(&self, path: &Path) {
        let mut known = self.known.lock().unwrap();
        if known.insert(path.to_path_buf()) {
            self.save(&known);
        }
    }

    /// Forget every recorded file `which` picks: Shows is deleting it, or a
    /// person was told it is gone and went on.
    pub fn forget(&self, which: impl Fn(&Path) -> bool) {
        let mut known = self.known.lock().unwrap();
        let before = known.len();
        known.retain(|path| !which(path));
        if known.len() != before {
            self.save(&known);
        }
    }

    /// Whether `path` was downloaded and something other than Shows deleted it.
    pub fn lost(&self, path: &Path) -> bool {
        self.known.lock().unwrap().contains(path) && matches!(path.try_exists(), Ok(false))
    }

    fn save(&self, known: &BTreeSet<PathBuf>) {
        let written = || -> io::Result<()> {
            if let Some(dir) = self.file.parent() {
                fs::create_dir_all(dir)?;
            }
            let temporary = self.file.with_extension("tmp");
            let mut out = fs::File::create(&temporary)?;
            for path in known {
                writeln!(out, "{}", serde_json::to_string(path)?)?;
            }
            out.sync_all()?;
            fs::rename(&temporary, &self.file)
        };
        if let Err(e) = written() {
            log::error!(
                "the record of downloaded episodes can't be written: {:?}: {e}",
                self.file
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_download_deleted_while_shows_was_closed_is_known_at_the_next_start() {
        let dir = tempfile::tempdir().unwrap();
        let (record, episode) = (dir.path().join("downloads"), dir.path().join("e.mkv"));
        fs::write(&episode, "x").unwrap();
        Downloads::open(record.clone()).add(&episode);
        assert!(!Downloads::open(record.clone()).lost(&episode));
        fs::remove_file(&episode).unwrap();
        let next = Downloads::open(record.clone());
        assert!(next.lost(&episode));
        assert!(!next.lost(&dir.path().join("never-here.mkv")));
        next.forget(|p| p == episode);
        assert!(!Downloads::open(record).lost(&episode));
    }
}
