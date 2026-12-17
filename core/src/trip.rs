//! The phone's rounds: the coming rounds of a playlist, worked out from a
//! read-only snapshot of the database and the phone's own marks.
//!
//! Away from home the phone can't reach the database, so it carries a copy
//! taken at home and asks this module what to play. There is one engine: the
//! rounds come from [`crate::engine`], as the desktop's do. Nothing here
//! writes; the phone's marks go home through [`crate::inbox`]. See "Trip" in
//! `docs/feature-contracts/round-and-advance.md`.

use std::collections::{BTreeSet, HashSet};

use serde::{Deserialize, Serialize};

use crate::engine::{self, Show};
use crate::ordering::join_path;
use crate::replica::{DbResult, Replica};

/// The time a simulated watch carries. It never leaves this module.
const SIMULATED: &str = "simulated";

/// One episode to play, with what the phone needs to fetch, show and mark it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TripEntry {
    pub show_id: String,
    pub show_name: String,
    pub episode_id: String,
    pub playlist: String,
    pub relative_path: String,
    /// Where the file is on the NAS, as the database names it.
    pub nas_path: String,
    /// Where playback last stopped in it when the snapshot was taken, seconds.
    pub resume_pos: Option<f64>,
}

impl TripEntry {
    fn new(show: &Show, episode: &engine::Episode) -> TripEntry {
        TripEntry {
            show_id: show.id.clone(),
            show_name: show.name.clone(),
            episode_id: episode.id.clone(),
            playlist: show.playlist.clone(),
            relative_path: episode.relative_path.clone(),
            nas_path: join_path(&show.root_path, &episode.relative_path),
            resume_pos: episode.resume_pos,
        }
    }
}

/// One entry of the snapshot's saved rounds, in play order.
struct Queued {
    episode_id: String,
    show_id: String,
    state: String,
    playlist: String,
}

/// A snapshot read into memory: the active shows and the saved rounds.
pub struct Trip {
    shows: Vec<Show>,
    queue: Vec<Queued>,
}

impl Trip {
    /// Read the snapshot at `path` (T1). A missing file, or one that isn't a
    /// shows database, is an error; the file is never written.
    pub fn open(path: &str) -> DbResult<Trip> {
        let snapshot = Replica::open_read_only(path)?;
        let queue = snapshot
            .get_round_queue()?
            .into_iter()
            .map(|(episode_id, show_id, _, state, playlist, _, _)| Queued {
                episode_id,
                show_id,
                state,
                playlist,
            })
            .collect();
        Ok(Trip {
            shows: snapshot.all_shows()?,
            queue,
        })
    }

    /// Whether the copy at `path` is a whole shows database (T1): a copy taken
    /// while a desktop wrote can open and still be damaged.
    pub fn check(path: &str) -> DbResult<()> {
        Replica::open_read_only(path)?.quick_check()
    }

    /// Every playlist holding an active show, by name.
    pub fn playlists(&self) -> Vec<String> {
        let names: BTreeSet<&str> = self.shows.iter().map(|s| s.playlist.as_str()).collect();
        names.into_iter().map(String::from).collect()
    }

    /// The coming rounds of `playlist`, at most `max_rounds`, each in play
    /// order and never empty. `watched` is every episode the phone has marked,
    /// landed or not (T4). Fewer come back when the playlist runs out (T5).
    pub fn rounds(
        &self,
        playlist: &str,
        watched: &HashSet<String>,
        max_rounds: usize,
    ) -> Vec<Vec<TripEntry>> {
        let mut shows: Vec<Show> = self
            .shows
            .iter()
            .filter(|s| s.playlist == playlist)
            .cloned()
            .collect();
        watch(&mut shows, watched);

        let mut rounds = Vec::new();
        let mut next = self.saved_round(playlist, &shows);
        while rounds.len() < max_rounds {
            if next.is_empty() {
                next = engine_round(&shows);
            }
            if next.is_empty() {
                break;
            }
            let played: HashSet<String> = next.iter().map(|e| e.episode_id.clone()).collect();
            watch(&mut shows, &played);
            rounds.push(std::mem::take(&mut next));
        }
        rounds
    }

    /// What is left of the playlist's saved round from where a desktop would
    /// resume it (T3); empty when that round is finished.
    fn saved_round(&self, playlist: &str, shows: &[Show]) -> Vec<TripEntry> {
        // An entry whose show has left the playlist has left the round (L5).
        // One whose show the phone's marks finished stays until the resume
        // place is found, as a desktop's loaded round keeps it.
        let entries: Vec<(&str, &Show, &engine::Episode)> = self
            .queue
            .iter()
            .filter(|q| q.playlist == playlist)
            .filter_map(|q| {
                let show = shows.iter().find(|s| s.id == q.show_id)?;
                let episode = show.episodes.iter().find(|e| e.id == q.episode_id)?;
                Some((q.state.as_str(), show, episode))
            })
            .collect();
        let Some(start) = engine::resume_index(entries.iter().map(|(state, _, _)| *state)) else {
            return Vec::new();
        };
        entries[start..]
            .iter()
            .filter(|(_, _, episode)| episode.watched_at.is_none())
            .map(|(_, show, episode)| TripEntry::new(show, episode))
            .collect()
    }
}

/// Mark `episodes` watched on whichever of `shows` holds them, through the
/// engine, so a show that empties is tombstoned as it would be at home (I4).
fn watch(shows: &mut [Show], episodes: &HashSet<String>) {
    for show in shows {
        let ids: Vec<String> = show
            .episodes
            .iter()
            .filter(|e| episodes.contains(&e.id))
            .map(|e| e.id.clone())
            .collect();
        engine::advance(show, &ids, SIMULATED);
    }
}

/// The engine's next round over `shows` (I1).
fn engine_round(shows: &[Show]) -> Vec<TripEntry> {
    engine::next_round(shows)
        .iter()
        .filter_map(|picked| {
            let show = shows.iter().find(|s| s.id == picked.show_id)?;
            let episode = show.episodes.iter().find(|e| e.id == picked.episode_id)?;
            Some(TripEntry::new(show, episode))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Episode;

    fn show(id: &str, playlist: &str, episodes: &[&str]) -> Show {
        Show {
            id: id.into(),
            playlist: playlist.into(),
            name: id.to_uppercase(),
            root_path: format!("S:\\{id}"),
            episodes: episodes
                .iter()
                .enumerate()
                .map(|(i, e)| Episode {
                    id: (*e).into(),
                    relative_path: format!("{e}.mkv"),
                    position: i as i64,
                    watched_at: None,
                    resume_pos: None,
                })
                .collect(),
            removed_at: None,
            date_added: None,
            kept_when_finished: false,
        }
    }

    struct Home {
        dir: tempfile::TempDir,
        replica: Replica,
    }

    impl Home {
        fn new(shows: &[Show]) -> Home {
            let dir = tempfile::tempdir().unwrap();
            let replica = Replica::new(dir.path().join("shows.db").to_str().unwrap());
            replica.seed_test_shows(shows);
            Home { dir, replica }
        }
        /// Save a round of `(episode, show, state)`.
        fn save_round(&self, playlist: &str, entries: &[(&str, &str, &str)]) {
            let rows: Vec<(String, String, i32, String)> = entries
                .iter()
                .enumerate()
                .map(|(i, (e, s, state))| {
                    ((*e).into(), (*s).into(), i as i32, (*state).to_string())
                })
                .collect();
            self.replica
                .save_round_queue(playlist, &rows, "2026-12-16T00:00:00Z")
                .unwrap();
        }
        fn trip(&self) -> Trip {
            let copy = self.dir.path().join("snapshot.db");
            std::fs::copy(self.dir.path().join("shows.db"), &copy).unwrap();
            Trip::open(copy.to_str().unwrap()).unwrap()
        }
    }

    fn marks(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|s| (*s).to_string()).collect()
    }

    fn ids(rounds: &[Vec<TripEntry>]) -> Vec<Vec<&str>> {
        rounds
            .iter()
            .map(|r| r.iter().map(|e| e.episode_id.as_str()).collect())
            .collect()
    }

    fn sorted(round: &[TripEntry]) -> Vec<&str> {
        let mut ids: Vec<&str> = round.iter().map(|e| e.episode_id.as_str()).collect();
        ids.sort_unstable();
        ids
    }

    #[test]
    fn round_0_is_what_is_left_of_the_saved_round() {
        let home = Home::new(&[
            show("s1", "nelson", &["a1", "a2"]),
            show("s2", "nelson", &["b1", "b2"]),
            show("s3", "nelson", &["c1", "c2"]),
        ]);
        home.replica.advance(&[("s1".into(), "a1".into())]).unwrap();
        home.save_round(
            "nelson",
            &[
                ("a1", "s1", "watched"),
                ("c1", "s3", "playing"),
                ("b1", "s2", "pending"),
            ],
        );

        let rounds = home.trip().rounds("nelson", &marks(&[]), 2);

        assert_eq!(ids(&rounds)[0], ["c1", "b1"]);
        assert_eq!(sorted(&rounds[1]), ["a2", "b2", "c2"]);
    }

    #[test]
    fn a_phone_mark_leaves_round_0_without_bringing_the_shows_next_episode_in() {
        let home = Home::new(&[
            show("s1", "nelson", &["a1", "a2"]),
            show("s2", "nelson", &["b1", "b2"]),
        ]);
        home.save_round(
            "nelson",
            &[("a1", "s1", "playing"), ("b1", "s2", "pending")],
        );
        let trip = home.trip();

        assert_eq!(ids(&trip.rounds("nelson", &marks(&["a1"]), 1)), [["b1"]]);
        // Marks that finish the round make round 0 the round after it.
        let after = trip.rounds("nelson", &marks(&["a1", "b1"]), 1);
        assert_eq!(sorted(&after[0]), ["a2", "b2"]);
    }

    #[test]
    fn a_finished_or_missing_round_starts_at_the_engines_next_one() {
        let library = [
            show("s1", "nelson", &["a1", "a2"]),
            show("s2", "nelson", &["b1"]),
        ];
        let home = Home::new(&library);
        let expected: Vec<String> = engine::next_round(&library)
            .into_iter()
            .map(|o| o.episode_id)
            .collect();
        assert_eq!(
            ids(&home.trip().rounds("nelson", &marks(&[]), 1)),
            [expected]
        );

        home.replica.advance(&[("s1".into(), "a1".into())]).unwrap();
        home.save_round("nelson", &[("a1", "s1", "watched")]);
        let rounds = home.trip().rounds("nelson", &marks(&[]), 1);
        assert_eq!(sorted(&rounds[0]), ["a2", "b1"]);
    }

    #[test]
    fn rounds_stop_when_the_playlist_runs_out() {
        let home = Home::new(&[
            show("s1", "nelson", &["a1", "a2", "a3"]),
            show("s2", "nelson", &["b1"]),
        ]);
        let trip = home.trip();

        let rounds = trip.rounds("nelson", &marks(&[]), 10);
        assert_eq!(rounds.len(), 3);
        assert_eq!(sorted(&rounds[0]), ["a1", "b1"]);
        assert_eq!(ids(&rounds)[1..], [["a2"], ["a3"]]);

        assert_eq!(trip.rounds("nelson", &marks(&[]), 2).len(), 2);
        assert!(trip.rounds("nelson", &marks(&[]), 0).is_empty());
        assert!(trip.rounds("nobody", &marks(&[]), 5).is_empty());
        assert!(
            trip.rounds("nelson", &marks(&["a1", "a2", "a3", "b1"]), 5)
                .is_empty()
        );
    }

    #[test]
    fn playlists_are_kept_apart_and_a_moved_show_leaves_the_saved_round() {
        let home = Home::new(&[show("s1", "nelson", &["a1"]), show("s2", "couple", &["b1"])]);
        home.save_round(
            "nelson",
            &[("b1", "s2", "playing"), ("a1", "s1", "pending")],
        );
        let trip = home.trip();

        assert_eq!(trip.playlists(), ["couple", "nelson"]);
        assert_eq!(ids(&trip.rounds("nelson", &marks(&[]), 5)), [["a1"]]);
        assert_eq!(ids(&trip.rounds("couple", &marks(&[]), 5)), [["b1"]]);
    }

    #[test]
    fn an_entry_carries_its_file_and_where_it_was_stopped() {
        let home = Home::new(&[show("s1", "nelson", &["a1"])]);
        home.replica.set_resume("a1", Some(612.5)).unwrap();

        let rounds = home.trip().rounds("nelson", &marks(&[]), 1);

        assert_eq!(
            rounds[0][0],
            TripEntry {
                show_id: "s1".into(),
                show_name: "S1".into(),
                episode_id: "a1".into(),
                playlist: "nelson".into(),
                relative_path: "a1.mkv".into(),
                nas_path: "S:\\s1\\a1.mkv".into(),
                resume_pos: Some(612.5),
            }
        );
    }

    #[test]
    fn a_damaged_copy_is_told_from_a_whole_one() {
        let home = Home::new(&[show("s1", "nelson", &["a1", "a2"])]);
        home.trip();
        let copy = home.dir.path().join("snapshot.db");
        let path = copy.to_str().unwrap().to_string();
        assert!(Trip::check(&path).is_ok());

        // The header and first page survive; what follows was cut off mid-copy.
        let whole = std::fs::read(&copy).unwrap();
        std::fs::write(&copy, &whole[..whole.len() / 2]).unwrap();
        assert!(Trip::check(&path).is_err());
    }

    #[test]
    fn a_missing_snapshot_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Trip::open(dir.path().join("none.db").to_str().unwrap()).is_err());
    }
}
