//! What a device keeps for when it can't reach the service, and offline mode.
//!
//! Three files, all in the device's own folder:
//!
//! - `said.json`: home's place and its version when the service was last heard
//!   from, and this device's own spot if it was cut off since.
//! - `note.json`: the round the service last gave, and what comes next.
//! - `offline.db`: there only in offline mode, made from the note. Everything
//!   done offline is in it, so a restart carries on, and nothing in it goes home
//!   until the person asks ([`crate::runner::Runner::check_home`]).
//!
//! None of this is the library: the note is replaced by whatever the service says
//! next, and is never sent back.

use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::engine::{Show, resume_index};
use crate::leader::Place;
use crate::leaves::PlaybackLeave;
use crate::pending::PendingWatch;
use crate::replica::{DbError, DbResult, Replica, RoundQueueRow};

/// How many episodes of each show past the round the note carries.
const AHEAD: usize = 2;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Said {
    /// None until the service has been heard from once.
    pub version: Option<u64>,
    pub place: Option<Place>,
    /// Where this device was when it last failed to report.
    pub mine: Option<Place>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Note {
    pub playlist: String,
    pub shows: Vec<Show>,
    pub queue: Vec<RoundQueueRow>,
}

impl Note {
    /// The round of `playlist` as `library` has it now, with the few episodes
    /// after it.
    pub fn take(library: &Replica, playlist: &str) -> DbResult<Note> {
        let queue: Vec<_> = library
            .get_round_queue()?
            .into_iter()
            .filter(|row| row.4 == playlist)
            .collect();
        let queued: HashSet<&str> = queue.iter().map(|row| row.0.as_str()).collect();
        let mut shows = library.active_shows(playlist)?;
        for show in &mut shows {
            let mut ahead = 0;
            show.episodes.retain(|e| {
                if queued.contains(e.id.as_str()) {
                    return true;
                }
                ahead += usize::from(e.watched_at.is_none());
                e.watched_at.is_none() && ahead <= AHEAD
            });
        }
        shows.retain(|s| !s.episodes.is_empty());
        Ok(Note {
            playlist: playlist.to_string(),
            shows,
            queue,
        })
    }
}

/// How an offline spell began; kept inside `offline.db`.
#[derive(Debug, Serialize, Deserialize)]
struct Began {
    version: Option<u64>,
    note: Note,
    /// What was already waiting to be sent when it began.
    watched: Vec<PendingWatch>,
    leaves: Vec<PlaybackLeave>,
}

/// Everything a device did on its own, to be taken home or not.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Alone {
    /// Home's version when this device last knew it.
    pub version: Option<u64>,
    pub watched: Vec<PendingWatch>,
    /// Unfinished episodes and the spots they were left at.
    pub stopped: Vec<(String, f64)>,
    pub leaves: Vec<PlaybackLeave>,
    pub place: Option<Place>,
    /// The round it went on to, if that isn't the one it left home with.
    pub round: Option<Vec<(String, String, i32, String)>>,
}

pub struct Kept {
    dir: PathBuf,
    said: Mutex<Said>,
}

fn read<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        Err(e) => {
            log::error!("could not read {}: {e}", path.display());
            return None;
        }
    };
    serde_json::from_str(&text)
        .map_err(|e| log::error!("{} is unreadable: {e}", path.display()))
        .ok()
}

/// Replace `path` whole, so a crash leaves the old file or the new one.
fn write(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let temporary = path.with_extension("tmp");
    let mut file = std::fs::File::create(&temporary)?;
    file.write_all(&serde_json::to_vec(value)?)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temporary, path)
}

fn corrupt(why: impl std::fmt::Display) -> DbError {
    DbError::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
        Some(why.to_string()),
    )
}

impl Kept {
    pub fn open(dir: PathBuf) -> Kept {
        let said = read(&dir.join("said.json")).unwrap_or_default();
        Kept {
            dir,
            said: Mutex::new(said),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Said> {
        self.said.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn said(&self) -> Said {
        self.lock().clone()
    }

    pub fn set_said(&self, said: Said) {
        let mut held = self.lock();
        if *held == said {
            return;
        }
        if let Err(e) = write(&self.dir.join("said.json"), &said) {
            log::error!("where home is could not be kept: {e}");
        }
        *held = said;
    }

    /// This device's own spot, while it can't report it.
    pub fn set_mine(&self, mine: Place) {
        let mut said = self.said();
        said.mine = Some(mine);
        self.set_said(said);
    }

    pub fn note(&self) -> Option<Note> {
        read(&self.dir.join("note.json"))
    }

    pub fn set_note(&self, note: &Note) {
        if let Err(e) = write(&self.dir.join("note.json"), note) {
            log::error!("the round could not be kept for offline: {e}");
        }
    }

    fn offline_path(&self) -> PathBuf {
        self.dir.join("offline.db")
    }

    /// The offline spell this device is in the middle of, if any.
    pub fn offline(&self) -> Option<Replica> {
        let path = self.offline_path();
        path.is_file()
            .then(|| Replica::connect(&path.to_string_lossy()))
    }

    /// Begin offline mode from `note`, at this device's own spot if it has one
    /// and home's otherwise, with what was already waiting counted as done.
    pub fn begin_offline(
        &self,
        note: Note,
        watched: Vec<PendingWatch>,
        leaves: Vec<PlaybackLeave>,
    ) -> DbResult<Replica> {
        let making = self.dir.join("offline.new");
        let failed = |e: io::Error| corrupt(format!("offline mode could not be saved: {e}"));
        match std::fs::remove_file(&making) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(failed(e)),
            _ => {}
        }
        let said = self.said();
        {
            let db = Replica::connect(&making.to_string_lossy());
            db.add_shows(&note.shows)?;
            let queue: Vec<_> = note
                .queue
                .iter()
                .map(|(e, s, n, state, ..)| (e.clone(), s.clone(), *n, state.clone()))
                .collect();
            db.save_round_queue(&note.playlist, &queue, "")?;
            for watch in &watched {
                watch.commit(&db)?;
            }
            db.forget_history()?;
            let place = said.mine.or(said.place);
            // An episode finished since is not where to carry on from: its spot
            // would make it the one playing again.
            let finished: HashSet<String> = db
                .get_round_queue()?
                .into_iter()
                .filter(|row| row.3 == "watched")
                .map(|row| row.0)
                .collect();
            if let Some(p) = place
                .filter(|p| p.playlist == note.playlist && !finished.contains(&p.episode_id))
            {
                db.save_place(&p.episode_id, &p.playlist, p.position)?;
            }
            db.set_meta(
                "offline_began",
                &Began {
                    version: said.version,
                    note,
                    watched,
                    leaves,
                },
            )?;
        }
        // Under its own name only once whole: a crash above leaves no half of it.
        std::fs::rename(&making, self.offline_path()).map_err(failed)?;
        Ok(Replica::connect(&self.offline_path().to_string_lossy()))
    }

    /// Offline mode is over. Its file is set aside, not deleted, until the next.
    pub fn end_offline(&self) -> io::Result<()> {
        std::fs::rename(self.offline_path(), self.dir.join("offline-last.db"))
    }
}

/// What was done in the offline spell `db` holds.
pub fn done_offline(db: &Replica) -> DbResult<Alone> {
    let began: Began = db
        .meta("offline_began")?
        .ok_or_else(|| corrupt("the offline file doesn't say how it began"))?;
    let playlist = &began.note.playlist;
    let mut watched = began.watched;
    watched.extend(db.watched_here()?);
    let mut leaves = began.leaves;
    leaves.extend(db.all_leaves()?);

    let before: HashMap<&str, Option<f64>> = began
        .note
        .shows
        .iter()
        .flat_map(|s| &s.episodes)
        .map(|e| (e.id.as_str(), e.resume_pos))
        .collect();
    let mut stopped = Vec::new();
    for episode in db.all_shows()?.iter().flat_map(|s| &s.episodes) {
        if let Some(spot) = episode.resume_pos
            && episode.watched_at.is_none()
            && before.get(episode.id.as_str()) != Some(&Some(spot))
        {
            stopped.push((episode.id.clone(), spot));
        }
    }

    let queue: Vec<_> = db
        .get_round_queue()?
        .into_iter()
        .filter(|row| row.4 == *playlist)
        .collect();
    let place = match resume_index(queue.iter().map(|row| row.3.as_str())) {
        Some(at) => Some(Place {
            playlist: playlist.clone(),
            episode_id: queue[at].0.clone(),
            position: db.resume_pos(&queue[at].0)?.unwrap_or_default(),
        }),
        None => None,
    };
    let same_round = queue
        .iter()
        .map(|row| &row.0)
        .eq(began.note.queue.iter().map(|row| &row.0));
    Ok(Alone {
        version: began.version,
        watched,
        stopped,
        leaves,
        place,
        round: (!same_round).then(|| {
            queue
                .into_iter()
                .map(|(e, s, n, state, ..)| (e, s, n, state))
                .collect()
        }),
    })
}
