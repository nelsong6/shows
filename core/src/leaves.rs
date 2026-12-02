//! Where playback left each episode: one row in the shared database's
//! `playback_leaves` table every time a loaded episode is left, kept for
//! troubleshooting and for recovering a place a bug lost. The table is
//! append-only. See "Leaves" in `docs/feature-contracts/round-and-advance.md`.
//!
//! A leave goes through its own pending list ([`crate::pending`]) on its way to
//! the database, like a watched mark, so a leave during a NAS outage lands when
//! the database returns, with the time it happened.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::pending::{Pending, PendingList};

/// Why playback left an episode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaveReason {
    /// It played to its end (A1).
    NaturalEnd,
    /// The `n` skip (I7).
    Skip,
    /// The `p` step back to the round's previous entry.
    Previous,
    /// Play Show moved to another show in the round (M2).
    PlayShow,
    /// Defer moved it to the back of its show (D1-D3).
    Defer,
    /// Another playlist was chosen (L2).
    PlaylistSwitch,
    /// Catch up reread the round from the database.
    RoundReload,
    /// The window closed, an update's close included.
    Close,
    /// mpv ended the playing file with an error.
    PlayerError,
}

impl LeaveReason {
    pub const ALL: [LeaveReason; 9] = [
        LeaveReason::NaturalEnd,
        LeaveReason::Skip,
        LeaveReason::Previous,
        LeaveReason::PlayShow,
        LeaveReason::Defer,
        LeaveReason::PlaylistSwitch,
        LeaveReason::RoundReload,
        LeaveReason::Close,
        LeaveReason::PlayerError,
    ];

    /// The `reason` column's value.
    pub fn as_str(self) -> &'static str {
        match self {
            LeaveReason::NaturalEnd => "natural_end",
            LeaveReason::Skip => "skip",
            LeaveReason::Previous => "previous",
            LeaveReason::PlayShow => "play_show",
            LeaveReason::Defer => "defer",
            LeaveReason::PlaylistSwitch => "playlist_switch",
            LeaveReason::RoundReload => "round_reload",
            LeaveReason::Close => "close",
            LeaveReason::PlayerError => "player_error",
        }
    }

    pub fn parse(text: &str) -> Option<LeaveReason> {
        LeaveReason::ALL.into_iter().find(|r| r.as_str() == text)
    }
}

/// One departure from an episode: a `playback_leaves` row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlaybackLeave {
    /// Its own id, so landing it twice from the pending list adds one row.
    pub id: String,
    pub episode_id: String,
    pub show_id: String,
    /// The episode's file within its show when it was left.
    pub relative_path: String,
    /// The playlist whose round it was playing in.
    pub playlist: String,
    /// Seconds into the episode it was left at, if the player knew.
    pub position: Option<f64>,
    /// The episode's length in seconds, if the player knew.
    pub duration: Option<f64>,
    pub reason: LeaveReason,
    /// The computer it was playing on (`COMPUTERNAME`).
    pub computer: String,
    pub left_at: String,
}

impl Pending for PlaybackLeave {
    const FILE_PREFIX: &'static str = "pending-leaves";
}

/// This computer's leaves on their way to the database, and its name.
pub struct LeaveLog {
    pending: PendingList<PlaybackLeave>,
    computer: String,
}

impl LeaveLog {
    pub fn new(pending: PendingList<PlaybackLeave>, computer: impl Into<String>) -> LeaveLog {
        LeaveLog {
            pending,
            computer: computer.into(),
        }
    }

    /// The list belonging to one database (`pending-leaves-<hash>.jsonl`).
    pub fn for_database(dir: &Path, database_path: &str, computer: impl Into<String>) -> LeaveLog {
        LeaveLog::new(PendingList::for_database(dir, database_path), computer)
    }

    pub fn computer(&self) -> &str {
        &self.computer
    }

    /// Leaves waiting for the database.
    pub fn count(&self) -> usize {
        self.pending.count()
    }

    pub fn pending(&self) -> &PendingList<PlaybackLeave> {
        &self.pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_reason_reads_back_from_its_column_value() {
        for reason in LeaveReason::ALL {
            assert_eq!(LeaveReason::parse(reason.as_str()), Some(reason));
            let json = serde_json::to_string(&reason).unwrap();
            assert_eq!(json, format!("\"{}\"", reason.as_str()));
        }
        assert_eq!(LeaveReason::parse("unknown"), None);
    }

    #[test]
    fn a_leave_waits_in_its_own_list_per_database() {
        let dir = tempfile::tempdir().unwrap();
        let log = LeaveLog::for_database(dir.path(), "S:\\shows.db", "NELSONPC");
        log.pending()
            .add(&PlaybackLeave {
                id: "l1".into(),
                episode_id: "e1".into(),
                show_id: "s1".into(),
                relative_path: "e1.mkv".into(),
                playlist: "nelson".into(),
                position: Some(612.5),
                duration: Some(1320.0),
                reason: LeaveReason::Skip,
                computer: log.computer().into(),
                left_at: "2026-12-01T00:00:00Z".into(),
            })
            .unwrap();
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 1);
        assert!(names[0].starts_with("pending-leaves-"), "{names:?}");
        assert_eq!(
            LeaveLog::for_database(dir.path(), "S:\\shows.db", "NELSONPC").count(),
            1
        );
        assert_eq!(
            LeaveLog::for_database(dir.path(), "D:\\preview.db", "NELSONPC").count(),
            0
        );
    }
}
