//! The phone's inbox: what the phone did away from home, on its way to the
//! database.
//!
//! The phone plays from a read-only snapshot ([`crate::trip`]) and sends home
//! only two things: the episodes it watched and where it stopped in one it
//! didn't finish. Each send is one file of JSON lines in the NAS inbox folder,
//! written under a `.part` name and renamed when complete. Every desktop applies
//! the folder oldest file first and deletes a file once all its good lines have
//! committed. A watched line lands exactly as a pending watch does
//! ([`PendingWatch::commit`]), so a file applied twice, by a crash or by two
//! desktops, changes nothing the second time (I3). See "Inbox" under Database
//! outages in `docs/feature-contracts/round-and-advance.md`.

use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::pending::PendingWatch;
use crate::replica::{DbResult, Replica};

/// A complete inbox file's extension. Anything else in the folder is not
/// applied, a file still being written (`.jsonl.part`) included.
pub const FILE_EXTENSION: &str = "jsonl";

/// Appended to a file's name while it is being written; the writer renames
/// the file to its final name once the last line is in.
pub const PART_SUFFIX: &str = ".part";

/// One line of an inbox file, tagged by `kind`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Entry {
    /// The episode was watched to its end, or skipped (I7), at `watched_at`.
    Watched {
        show_id: String,
        episode_id: String,
        playlist: String,
        /// RFC 3339.
        watched_at: String,
        /// The spot a skip was pressed at, in seconds (I7); none for a
        /// natural end.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume_pos: Option<f64>,
    },
    /// Playback of the episode stopped `position` seconds in, at `stopped_at`.
    Stopped {
        show_id: String,
        episode_id: String,
        playlist: String,
        position: f64,
        /// RFC 3339.
        stopped_at: String,
    },
}

/// Why a line is not an [`Entry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MalformedLine {
    pub reason: String,
}

impl MalformedLine {
    fn new(reason: impl Into<String>) -> MalformedLine {
        MalformedLine {
            reason: reason.into(),
        }
    }
}

impl fmt::Display for MalformedLine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for MalformedLine {}

/// Write `entry` as one line. An entry [`parse`] would refuse is refused here
/// too, so a writer can't send a line every desktop would skip.
pub fn write_line(out: &mut impl Write, entry: &Entry) -> io::Result<()> {
    check(entry).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let mut line = serde_json::to_string(entry).map_err(io::Error::other)?;
    line.push('\n');
    out.write_all(line.as_bytes())
}

/// Read one line. Surrounding whitespace is ignored.
pub fn parse(line: &str) -> Result<Entry, MalformedLine> {
    read_line(line).map(|(entry, _)| entry)
}

/// The name of a file sent at `sent_at`: `phone-<yyyyMMddTHHmmssZ>-<id>.jsonl`.
/// Names sort by the time they were sent, which is the order they apply in.
pub fn file_name(sent_at: DateTime<Utc>, id: Uuid) -> String {
    format!(
        "phone-{}-{id}.{FILE_EXTENSION}",
        sent_at.format("%Y%m%dT%H%M%SZ")
    )
}

/// The name for a file sent now.
pub fn new_file_name() -> String {
    file_name(Utc::now(), Uuid::new_v4())
}

/// The entry and the time it carries, in UTC.
fn read_line(line: &str) -> Result<(Entry, DateTime<Utc>), MalformedLine> {
    let entry: Entry =
        serde_json::from_str(line.trim()).map_err(|e| MalformedLine::new(e.to_string()))?;
    let at = check(&entry)?;
    Ok((entry, at))
}

/// Check what serde can't, returning the entry's time.
fn check(entry: &Entry) -> Result<DateTime<Utc>, MalformedLine> {
    let (show_id, episode_id, at) = match entry {
        Entry::Watched {
            show_id,
            episode_id,
            watched_at,
            resume_pos,
            ..
        } => {
            if let Some(spot) = resume_pos {
                check_position(*spot)?;
            }
            (show_id, episode_id, watched_at)
        }
        Entry::Stopped {
            show_id,
            episode_id,
            position,
            stopped_at,
            ..
        } => {
            check_position(*position)?;
            (show_id, episode_id, stopped_at)
        }
    };
    if show_id.is_empty() || episode_id.is_empty() {
        return Err(MalformedLine::new("show_id and episode_id must be set"));
    }
    DateTime::parse_from_rfc3339(at)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|e| MalformedLine::new(format!("{at:?} is not an RFC 3339 time: {e}")))
}

fn check_position(position: f64) -> Result<(), MalformedLine> {
    if position.is_finite() && position >= 0.0 {
        return Ok(());
    }
    Err(MalformedLine::new(format!(
        "position {position} is not a time into the episode"
    )))
}

/// What one applied file did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileReport {
    pub name: String,
    /// Episodes newly marked watched.
    pub watched: usize,
    /// Watched lines that changed nothing: the episode was already watched
    /// (I3), or the database has no such episode.
    pub already_watched: usize,
    /// Stop points set as an episode's resume position.
    pub stopped: usize,
    /// Stop points dropped: the episode is watched, or unknown.
    pub stops_dropped: usize,
    /// Lines skipped because they aren't entries.
    pub malformed: usize,
}

/// What one pass over the inbox did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApplyReport {
    /// The files applied and deleted, oldest first.
    pub files: Vec<FileReport>,
    /// Episodes newly watched, across every file.
    pub advanced_count: usize,
    /// Shows tombstoned because a watched line emptied them.
    pub removed_shows: Vec<String>,
    /// Complete files left in the folder: those a failure stopped at.
    pub waiting: usize,
    /// Why the pass stopped early, if it did.
    pub error: Option<String>,
}

/// Apply every complete file in `dir`, oldest first by name. A missing folder
/// holds nothing. The first failure stops the pass and leaves that file and
/// every later one for the next; whatever already committed stays committed,
/// and applying it again changes nothing.
pub fn apply(replica: &Replica, dir: &Path) -> ApplyReport {
    let mut report = ApplyReport::default();
    let names = match inbox_files(dir) {
        Ok(names) => names,
        Err(e) => {
            report.error = Some(format!(
                "the inbox {} could not be read: {e}",
                dir.display()
            ));
            return report;
        }
    };
    for (i, name) in names.iter().enumerate() {
        match apply_file(replica, &dir.join(name), name, &mut report) {
            Ok(Some(file)) => {
                log::info!(
                    "inbox {name} applied: {} newly watched, {} already watched, \
                     {} stop points set, {} stop points dropped, {} malformed lines skipped",
                    file.watched,
                    file.already_watched,
                    file.stopped,
                    file.stops_dropped,
                    file.malformed
                );
                report.files.push(file);
            }
            // Another computer applied and deleted it first.
            Ok(None) => {}
            Err(e) => {
                report.error = Some(e);
                report.waiting = names.len() - i;
                return report;
            }
        }
    }
    report
}

/// The complete files in `dir`, sorted by name.
fn inbox_files(dir: &Path) -> io::Result<Vec<String>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if Path::new(&name)
            .extension()
            .is_some_and(|x| x == FILE_EXTENSION)
        {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

/// Apply one file's lines in order, then delete it. `None` when the file is
/// already gone. A database failure stops at that line and keeps the file.
fn apply_file(
    replica: &Replica,
    path: &Path,
    name: &str,
    totals: &mut ApplyReport,
) -> Result<Option<FileReport>, String> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{name} could not be read: {e}")),
    };
    let mut file = FileReport {
        name: name.to_string(),
        ..FileReport::default()
    };
    for (number, line) in bytes.split(|b| *b == b'\n').enumerate() {
        let number = number + 1;
        let parsed = std::str::from_utf8(line)
            .map_err(|e| MalformedLine::new(format!("not UTF-8: {e}")))
            .and_then(|line| {
                if line.trim().is_empty() {
                    Ok(None)
                } else {
                    read_line(line).map(Some)
                }
            });
        let (entry, at) = match parsed {
            Ok(Some(parsed)) => parsed,
            Ok(None) => continue,
            Err(e) => {
                log::warn!("inbox {name} line {number} skipped, malformed: {e}");
                file.malformed += 1;
                continue;
            }
        };
        apply_entry(replica, name, entry, at, &mut file, totals)
            .map_err(|e| format!("{name} line {number} could not be applied: {e}"))?;
    }
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{name} was applied but could not be deleted: {e}")),
    }
    Ok(Some(file))
}

fn apply_entry(
    replica: &Replica,
    name: &str,
    entry: Entry,
    at: DateTime<Utc>,
    file: &mut FileReport,
    totals: &mut ApplyReport,
) -> DbResult<()> {
    match entry {
        Entry::Watched {
            show_id,
            episode_id,
            playlist,
            resume_pos,
            ..
        } => {
            let watch = PendingWatch {
                show_id,
                episode_id,
                playlist,
                // The desktop's own form, so the column reads one way.
                watched_at: at.to_rfc3339(),
                resume_pos,
            };
            let (advanced, removed) = watch.commit(replica)?;
            if advanced == 0 {
                file.already_watched += 1;
            }
            file.watched += advanced;
            totals.advanced_count += advanced;
            totals.removed_shows.extend(removed);
        }
        Entry::Stopped {
            episode_id,
            position,
            ..
        } => {
            if replica.set_resume_if_unwatched(&episode_id, position)? {
                file.stopped += 1;
            } else {
                log::info!(
                    "inbox {name}: stop point for {episode_id} dropped: the episode is watched or unknown"
                );
                file.stops_dropped += 1;
            }
        }
    }
    Ok(())
}

/// Commit marks that came straight to the service rather than as a file (S1), in
/// order. Each is checked first, so a malformed one refuses them all. Applying
/// them again changes nothing (N5).
pub fn commit(replica: &Replica, entries: &[Entry]) -> Result<FileReport, String> {
    let mut read = Vec::new();
    for entry in entries {
        let line = serde_json::to_string(entry).map_err(|e| e.to_string())?;
        read.push(read_line(&line).map_err(|e| e.to_string())?);
    }
    let mut report = FileReport::default();
    for (entry, at) in read {
        apply_entry(replica, "marks", entry, at, &mut report, &mut ApplyReport::default())
            .map_err(|e| e.to_string())?;
    }
    Ok(report)
}

/// The inbox as the status feed shows it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct InboxStatus {
    /// Complete files waiting in the folder after the last pass.
    pub waiting: usize,
    /// When this computer last applied a file, RFC 3339.
    pub last_applied_at: Option<String>,
    /// Why the last pass stopped early, if it did.
    pub last_error: Option<String>,
}

/// A computer's inbox folder: one pass at a time, with the outcome kept for
/// the status feed.
pub struct Inbox {
    dir: PathBuf,
    applying: Mutex<()>,
    status: Mutex<InboxStatus>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Inbox {
    pub fn new(dir: PathBuf) -> Inbox {
        Inbox {
            dir,
            applying: Mutex::new(()),
            status: Mutex::new(InboxStatus::default()),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn status(&self) -> InboxStatus {
        lock(&self.status).clone()
    }

    /// One pass ([`apply`]). A new failure is logged once, not on every pass.
    pub fn apply(&self, replica: &Replica) -> ApplyReport {
        let _one_at_a_time = lock(&self.applying);
        let report = apply(replica, &self.dir);
        let mut status = lock(&self.status);
        status.waiting = report.waiting;
        if !report.files.is_empty() {
            status.last_applied_at = Some(Utc::now().to_rfc3339());
        }
        if status.last_error != report.error {
            match &report.error {
                Some(e) => log::warn!("inbox not applied: {e}"),
                None => log::info!("inbox {} applies again", self.dir.display()),
            }
            status.last_error = report.error.clone();
        }
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{Episode, Show};

    const SENT: &str = "2026-11-29T18:30:00Z";

    fn show(id: &str, episodes: &[&str]) -> Show {
        Show {
            id: id.into(),
            playlist: "nelson".into(),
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

    struct Nas {
        dir: tempfile::TempDir,
        replica: Replica,
    }

    impl Nas {
        fn new() -> Nas {
            let dir = tempfile::tempdir().unwrap();
            let replica = Replica::new(dir.path().join("shows.db").to_str().unwrap());
            replica.seed_test_shows(&[show("s1", &["a", "b"]), show("s2", &["c"])]);
            fs::create_dir_all(dir.path().join("inbox")).unwrap();
            Nas { dir, replica }
        }
        fn inbox(&self) -> PathBuf {
            self.dir.path().join("inbox")
        }
        fn send(&self, name: &str, lines: &[Entry]) {
            let mut text = Vec::new();
            for line in lines {
                write_line(&mut text, line).unwrap();
            }
            fs::write(self.inbox().join(name), text).unwrap();
        }
        fn apply(&self) -> ApplyReport {
            apply(&self.replica, &self.inbox())
        }
        fn files(&self) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(self.inbox())
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        }
        fn episode(&self, show: &str, id: &str) -> Episode {
            self.replica
                .show(show)
                .unwrap()
                .unwrap()
                .episodes
                .into_iter()
                .find(|e| e.id == id)
                .unwrap()
        }
        fn history(&self, show: &str) -> usize {
            self.replica.show_history(show).unwrap().len()
        }
    }

    fn watched(show: &str, episode: &str, at: &str) -> Entry {
        Entry::Watched {
            show_id: show.into(),
            episode_id: episode.into(),
            playlist: "nelson".into(),
            watched_at: at.into(),
            resume_pos: None,
        }
    }

    fn stopped(show: &str, episode: &str, position: f64) -> Entry {
        Entry::Stopped {
            show_id: show.into(),
            episode_id: episode.into(),
            playlist: "nelson".into(),
            position,
            stopped_at: SENT.into(),
        }
    }

    // ── the line format ──────────────────────────────────────────────
    #[test]
    fn lines_are_tagged_by_kind_and_read_back() {
        let mut out = Vec::new();
        write_line(&mut out, &watched("s1", "a", SENT)).unwrap();
        write_line(&mut out, &stopped("s1", "b", 1234.5)).unwrap();
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();

        assert_eq!(
            serde_json::from_str::<serde_json::Value>(lines[0]).unwrap(),
            serde_json::json!({"kind": "watched", "show_id": "s1", "episode_id": "a",
                               "playlist": "nelson", "watched_at": SENT})
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(lines[1]).unwrap(),
            serde_json::json!({"kind": "stopped", "show_id": "s1", "episode_id": "b",
                               "playlist": "nelson", "position": 1234.5, "stopped_at": SENT})
        );
        assert_eq!(parse(lines[0]), Ok(watched("s1", "a", SENT)));
        assert_eq!(parse(lines[1]), Ok(stopped("s1", "b", 1234.5)));
    }

    #[test]
    fn malformed_lines_are_refused_with_a_reason() {
        for line in [
            "not json",
            r#"{"kind":"deferred","show_id":"s1","episode_id":"a","playlist":"nelson"}"#,
            r#"{"kind":"watched","show_id":"s1","episode_id":"a","playlist":"nelson"}"#,
            r#"{"kind":"watched","show_id":"s1","episode_id":"a","playlist":"nelson","watched_at":"yesterday"}"#,
            r#"{"kind":"watched","show_id":"","episode_id":"a","playlist":"nelson","watched_at":"2026-11-29T18:30:00Z"}"#,
            r#"{"kind":"stopped","show_id":"s1","episode_id":"a","playlist":"nelson","position":-3,"stopped_at":"2026-11-29T18:30:00Z"}"#,
        ] {
            let refused = parse(line);
            assert!(refused.is_err(), "{line}");
            assert!(!refused.unwrap_err().reason.is_empty());
        }
    }

    #[test]
    fn a_line_every_desktop_would_skip_is_not_written() {
        let mut out = Vec::new();
        assert!(write_line(&mut out, &watched("s1", "a", "soon")).is_err());
        assert!(write_line(&mut out, &stopped("s1", "a", f64::NAN)).is_err());
        assert!(out.is_empty());
    }

    #[test]
    fn file_names_sort_by_when_they_were_sent() {
        let at = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc);
        let earlier = file_name(at("2026-11-29T09:05:00Z"), Uuid::nil());
        let later = file_name(at("2026-11-29T18:30:00Z"), Uuid::nil());

        assert_eq!(
            earlier,
            "phone-20261129T090500Z-00000000-0000-0000-0000-000000000000.jsonl"
        );
        assert!(earlier < later);
        assert!(new_file_name().starts_with("phone-"));
    }

    // ── applying ─────────────────────────────────────────────────────
    #[test]
    fn a_watched_line_lands_as_a_pending_watch_with_its_own_time() {
        let nas = Nas::new();
        nas.replica
            .save_round_queue(
                "nelson",
                &[("a".into(), "s1".into(), 0, "pending".into())],
                SENT,
            )
            .unwrap();
        nas.send(
            "phone-20261129T183000Z-1.jsonl",
            &[watched("s1", "a", "2026-11-29T10:30:00-08:00")],
        );

        let report = nas.apply();

        assert_eq!(report.error, None);
        assert_eq!(report.advanced_count, 1);
        assert_eq!(report.files.len(), 1);
        assert_eq!(report.files[0].watched, 1);
        assert_eq!(
            nas.episode("s1", "a").watched_at.as_deref(),
            Some("2026-11-29T18:30:00+00:00")
        );
        assert_eq!(nas.history("s1"), 1);
        assert_eq!(nas.replica.get_round_queue().unwrap()[0].3, "watched");
        assert!(nas.files().is_empty(), "an applied file is deleted");
    }

    #[test]
    fn a_skip_on_the_phone_keeps_its_spot() {
        let nas = Nas::new();
        let mut skip = watched("s1", "a", SENT);
        if let Entry::Watched { resume_pos, .. } = &mut skip {
            *resume_pos = Some(812.5);
        }
        nas.send("phone-1.jsonl", &[skip]);

        nas.apply();

        let episode = nas.episode("s1", "a");
        assert!(episode.watched_at.is_some());
        assert_eq!(episode.resume_pos, Some(812.5));
    }

    #[test]
    fn a_watched_line_that_empties_a_show_tombstones_it() {
        let nas = Nas::new();
        nas.send("phone-1.jsonl", &[watched("s2", "c", SENT)]);

        let report = nas.apply();

        assert_eq!(report.removed_shows, ["s2"]);
        assert!(
            nas.replica
                .show("s2")
                .unwrap()
                .unwrap()
                .removed_at
                .is_some()
        );
    }

    #[test]
    fn an_episode_already_watched_is_left_as_it_was() {
        let nas = Nas::new();
        nas.replica
            .advance_at(&[("s1".into(), "a".into())], "2026-11-01T00:00:00Z", None)
            .unwrap();
        nas.send("phone-1.jsonl", &[watched("s1", "a", SENT)]);

        let report = nas.apply();

        assert_eq!(report.advanced_count, 0);
        assert_eq!(report.files[0].already_watched, 1);
        assert_eq!(
            nas.episode("s1", "a").watched_at.as_deref(),
            Some("2026-11-01T00:00:00Z")
        );
        assert_eq!(nas.history("s1"), 1);
    }

    #[test]
    fn a_stop_point_sets_resume_only_while_the_episode_is_unwatched() {
        let nas = Nas::new();
        nas.send(
            "phone-1.jsonl",
            &[
                stopped("s1", "b", 754.0),
                watched("s1", "a", SENT),
                stopped("s1", "a", 300.0),
            ],
        );

        let report = nas.apply();

        assert_eq!(report.files[0].stopped, 1);
        assert_eq!(report.files[0].stops_dropped, 1);
        assert_eq!(nas.episode("s1", "b").resume_pos, Some(754.0));
        assert_eq!(nas.episode("s1", "a").resume_pos, None);
    }

    #[test]
    fn a_malformed_line_is_skipped_and_the_rest_of_the_file_applies() {
        let nas = Nas::new();
        let mut text = Vec::new();
        write_line(&mut text, &watched("s1", "a", SENT)).unwrap();
        text.extend_from_slice(b"{\"kind\":\"watched\",\"show_id\":\n");
        text.extend_from_slice(&[0xff, 0xfe, b'\n']);
        write_line(&mut text, &watched("s2", "c", SENT)).unwrap();
        fs::write(nas.inbox().join("phone-1.jsonl"), text).unwrap();

        let report = nas.apply();

        assert_eq!(report.error, None);
        assert_eq!(report.files[0].malformed, 2);
        assert_eq!(report.advanced_count, 2);
        assert!(nas.files().is_empty());
    }

    #[test]
    fn files_apply_oldest_first() {
        let nas = Nas::new();
        nas.send(
            "phone-20261129T183000Z-b.jsonl",
            &[stopped("s1", "a", 900.0)],
        );
        nas.send(
            "phone-20261128T090000Z-a.jsonl",
            &[stopped("s1", "a", 100.0)],
        );

        let report = nas.apply();

        let names: Vec<&str> = report.files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "phone-20261128T090000Z-a.jsonl",
                "phone-20261129T183000Z-b.jsonl"
            ]
        );
        assert_eq!(nas.episode("s1", "a").resume_pos, Some(900.0));
    }

    #[test]
    fn a_file_still_being_written_is_left_alone() {
        let nas = Nas::new();
        let part = format!("phone-1.jsonl{PART_SUFFIX}");
        nas.send(&part, &[watched("s1", "a", SENT)]);
        fs::write(nas.inbox().join("notes.txt"), "not an inbox file").unwrap();

        let report = nas.apply();

        assert_eq!(report, ApplyReport::default());
        assert!(nas.episode("s1", "a").watched_at.is_none());
        assert_eq!(nas.files(), ["notes.txt".to_string(), part]);
    }

    #[test]
    fn a_missing_inbox_holds_nothing() {
        let nas = Nas::new();
        let report = apply(&nas.replica, &nas.dir.path().join("no-such-folder"));
        assert_eq!(report, ApplyReport::default());
    }

    #[test]
    fn a_file_stays_until_every_good_line_has_committed() {
        let nas = Nas::new();
        nas.send(
            "phone-1.jsonl",
            &[watched("s1", "a", SENT), stopped("s1", "b", 60.0)],
        );
        nas.send("phone-2.jsonl", &[watched("s2", "c", SENT)]);
        nas.replica.drop_connection_for_test();

        let report = nas.apply();

        assert!(
            report
                .error
                .as_deref()
                .unwrap()
                .contains("phone-1.jsonl line 1")
        );
        assert_eq!(report.waiting, 2);
        assert!(report.files.is_empty());
        assert_eq!(nas.files(), ["phone-1.jsonl", "phone-2.jsonl"]);

        nas.replica.revision().unwrap();
        let report = nas.apply();
        assert_eq!(report.error, None);
        assert_eq!(report.advanced_count, 2);
        assert!(nas.files().is_empty());
    }

    #[test]
    fn a_file_replayed_after_a_crash_mid_apply_changes_nothing_twice() {
        // A crash after the first line committed and before the delete leaves
        // the file whole, with that line already in the database.
        let nas = Nas::new();
        let lines = [
            watched("s1", "a", SENT),
            stopped("s1", "b", 60.0),
            watched("s2", "c", SENT),
        ];
        PendingWatch {
            show_id: "s1".into(),
            episode_id: "a".into(),
            playlist: "nelson".into(),
            watched_at: "2026-11-29T18:30:00+00:00".into(),
            resume_pos: None,
        }
        .commit(&nas.replica)
        .unwrap();
        nas.send("phone-1.jsonl", &lines);

        let report = nas.apply();

        assert_eq!(report.error, None);
        assert_eq!(report.files[0].already_watched, 1);
        assert_eq!(report.advanced_count, 1);
        assert_eq!(nas.history("s1"), 1);
        assert_eq!(nas.history("s2"), 1);
        assert_eq!(nas.episode("s1", "b").resume_pos, Some(60.0));

        // And the whole file a second time, as a second desktop would.
        nas.send("phone-1.jsonl", &lines);
        let again = nas.apply();
        assert_eq!(again.advanced_count, 0);
        assert_eq!(nas.history("s1"), 1);
        assert_eq!(nas.history("s2"), 1);
        assert_eq!(nas.episode("s1", "b").resume_pos, Some(60.0));
    }

    #[test]
    fn the_status_shows_what_waits_when_it_last_applied_and_why_it_stopped() {
        let nas = Nas::new();
        let inbox = Inbox::new(nas.inbox());
        nas.send("phone-1.jsonl", &[watched("s1", "a", SENT)]);
        nas.replica.drop_connection_for_test();

        inbox.apply(&nas.replica);
        let down = inbox.status();
        assert_eq!(down.waiting, 1);
        assert_eq!(down.last_applied_at, None);
        assert!(down.last_error.is_some());

        nas.replica.revision().unwrap();
        inbox.apply(&nas.replica);
        let up = inbox.status();
        assert_eq!(up.waiting, 0);
        assert!(up.last_applied_at.is_some());
        assert_eq!(up.last_error, None);
    }
}
