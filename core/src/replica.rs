//! SQLite persistence for the authoritative NAS database.
//!
//! The engine ([`crate::engine`]) holds the domain logic over plain structs;
//! this layer loads rows into those structs, runs the engine, and persists the
//! results. Every desktop opens this same database, so SQLite commit order—not
//! a local dirty-row preference—determines the visible state.
//!
//! Concurrency: one connection behind a `Mutex`, since the runner thread, the
//! control-server thread, and the UI thread all touch it. Volume is tiny.
//!
//! Failure: the database lives on a network share, so every call can fail and
//! returns the error. A connection that dies is replaced, and while none can be
//! had each call fails at once. See `docs/feature-contracts/round-and-advance.md`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rusqlite::{
    Connection, ErrorCode, OpenFlags, OptionalExtension, TransactionBehavior, params,
    params_from_iter,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::calls::{self, HOME_ONLY};
use crate::engine::{self, Episode, Show};
use crate::leader::Leadership;
use crate::leaves::{LeaveReason, PlaybackLeave};
use crate::pending::PendingWatch;
use crate::service::{CallError, Service};

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS shows (
  id         TEXT PRIMARY KEY,
  playlist   TEXT NOT NULL,
  name       TEXT NOT NULL,
  root_path  TEXT NOT NULL,
  date_added TEXT,
  removed_at TEXT,
  updated_at TEXT NOT NULL,
  dirty      INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS episodes (
  id            TEXT PRIMARY KEY,
  show_id       TEXT NOT NULL,
  relative_path TEXT NOT NULL,
  position      INTEGER NOT NULL,
  watched_at    TEXT,
  resume_pos    REAL,
  updated_at    TEXT NOT NULL,
  dirty         INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_episodes_show ON episodes(show_id);
CREATE TABLE IF NOT EXISTS watch_history (
  id            TEXT PRIMARY KEY,
  show_id       TEXT NOT NULL,
  episode_id    TEXT NOT NULL,
  relative_path TEXT,
  played_at     TEXT NOT NULL,
  dirty         INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT);
CREATE TABLE IF NOT EXISTS round_queue (
  episode_id     TEXT PRIMARY KEY,
  show_id        TEXT NOT NULL,
  play_order     INTEGER NOT NULL,
  state          TEXT NOT NULL, -- 'pending', 'playing', 'watched', 'deferred'
  playlist       TEXT NOT NULL,
  updated_at     TEXT NOT NULL,
  dirty          INTEGER NOT NULL DEFAULT 0
);
-- Shows kept on their playlist when every episode is watched; each takes in
-- new files from its folder before a round is drawn (contract K1-K2; Movies).
CREATE TABLE IF NOT EXISTS shows_kept_when_finished (
  show_id    TEXT PRIMARY KEY
);
-- One now-playing entry per playlist (contract M3).
CREATE UNIQUE INDEX IF NOT EXISTS round_queue_one_playing ON round_queue(playlist) WHERE state='playing';
CREATE TABLE IF NOT EXISTS episode_playback_preferences (
  episode_id     TEXT PRIMARY KEY,
  subtitle_track TEXT,
  audio_track    TEXT,
  updated_at     TEXT NOT NULL
);
-- Every time playback left an episode, for troubleshooting and recovering a
-- place a bug lost (round-and-advance.md, Leaves). Append-only: the
-- triggers below refuse every update and every delete but the 3 GB cap's
-- prune of the oldest rows. Not part of the shared revision, since nothing
-- on screen reads it.
CREATE TABLE IF NOT EXISTS playback_leaves (
  id            TEXT PRIMARY KEY,
  episode_id    TEXT NOT NULL,
  show_id       TEXT NOT NULL,
  relative_path TEXT NOT NULL,
  playlist      TEXT NOT NULL,
  position      REAL,
  duration      REAL,
  reason        TEXT NOT NULL,
  computer      TEXT NOT NULL,
  left_at       TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_playback_leaves_episode ON playback_leaves(episode_id, left_at);
CREATE TRIGGER IF NOT EXISTS playback_leaves_append_only_update BEFORE UPDATE ON playback_leaves BEGIN
  SELECT RAISE(ABORT, 'playback_leaves is append-only');
END;
-- The one delete allowed is the size cap's own prune, which holds this meta
-- key for the length of its transaction.
CREATE TRIGGER IF NOT EXISTS playback_leaves_append_only_delete BEFORE DELETE ON playback_leaves
  WHEN NOT EXISTS (SELECT 1 FROM meta WHERE key='playback_leaves_pruning') BEGIN
  SELECT RAISE(ABORT, 'playback_leaves is append-only');
END;
INSERT OR IGNORE INTO meta(key, value) VALUES('revision', '0');
CREATE TRIGGER IF NOT EXISTS shows_revision_insert AFTER INSERT ON shows BEGIN
  UPDATE meta SET value = CAST(value AS INTEGER) + 1 WHERE key = 'revision';
END;
CREATE TRIGGER IF NOT EXISTS shows_revision_update AFTER UPDATE ON shows BEGIN
  UPDATE meta SET value = CAST(value AS INTEGER) + 1 WHERE key = 'revision';
END;
CREATE TRIGGER IF NOT EXISTS shows_revision_delete AFTER DELETE ON shows BEGIN
  UPDATE meta SET value = CAST(value AS INTEGER) + 1 WHERE key = 'revision';
END;
CREATE TRIGGER IF NOT EXISTS episodes_revision_insert AFTER INSERT ON episodes BEGIN
  UPDATE meta SET value = CAST(value AS INTEGER) + 1 WHERE key = 'revision';
END;
CREATE TRIGGER IF NOT EXISTS episodes_revision_update AFTER UPDATE ON episodes BEGIN
  UPDATE meta SET value = CAST(value AS INTEGER) + 1 WHERE key = 'revision';
END;
CREATE TRIGGER IF NOT EXISTS episodes_revision_delete AFTER DELETE ON episodes BEGIN
  UPDATE meta SET value = CAST(value AS INTEGER) + 1 WHERE key = 'revision';
END;
CREATE TRIGGER IF NOT EXISTS history_revision_insert AFTER INSERT ON watch_history BEGIN
  UPDATE meta SET value = CAST(value AS INTEGER) + 1 WHERE key = 'revision';
END;
CREATE TRIGGER IF NOT EXISTS history_revision_delete AFTER DELETE ON watch_history BEGIN
  UPDATE meta SET value = CAST(value AS INTEGER) + 1 WHERE key = 'revision';
END;
CREATE TRIGGER IF NOT EXISTS queue_revision_insert AFTER INSERT ON round_queue BEGIN
  UPDATE meta SET value = CAST(value AS INTEGER) + 1 WHERE key = 'revision';
END;
CREATE TRIGGER IF NOT EXISTS queue_revision_update AFTER UPDATE ON round_queue BEGIN
  UPDATE meta SET value = CAST(value AS INTEGER) + 1 WHERE key = 'revision';
END;
CREATE TRIGGER IF NOT EXISTS queue_revision_delete AFTER DELETE ON round_queue BEGIN
  UPDATE meta SET value = CAST(value AS INTEGER) + 1 WHERE key = 'revision';
END;
CREATE TRIGGER IF NOT EXISTS preferences_revision_insert AFTER INSERT ON episode_playback_preferences BEGIN
  UPDATE meta SET value = CAST(value AS INTEGER) + 1 WHERE key = 'revision';
END;
CREATE TRIGGER IF NOT EXISTS preferences_revision_update AFTER UPDATE ON episode_playback_preferences BEGIN
  UPDATE meta SET value = CAST(value AS INTEGER) + 1 WHERE key = 'revision';
END;
CREATE TRIGGER IF NOT EXISTS preferences_revision_delete AFTER DELETE ON episode_playback_preferences BEGIN
  UPDATE meta SET value = CAST(value AS INTEGER) + 1 WHERE key = 'revision';
END;
CREATE TRIGGER IF NOT EXISTS kept_revision_insert AFTER INSERT ON shows_kept_when_finished BEGIN
  UPDATE meta SET value = CAST(value AS INTEGER) + 1 WHERE key = 'revision';
END;
CREATE TRIGGER IF NOT EXISTS kept_revision_delete AFTER DELETE ON shows_kept_when_finished BEGIN
  UPDATE meta SET value = CAST(value AS INTEGER) + 1 WHERE key = 'revision';
END;
";

/// The state a demoted `playing` entry returns to: the episode's own watched
/// status decides, so a revisited finished episode goes back to `watched`.
const DEMOTED_STATE: &str = "CASE WHEN EXISTS(SELECT 1 FROM episodes e \
     WHERE e.id=round_queue.episode_id AND e.watched_at IS NOT NULL) \
     THEN 'watched' ELSE 'pending' END";

fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpisodePlaybackPreferences {
    pub subtitle_track: Option<String>,
    pub audio_track: Option<String>,
}

pub type DbError = rusqlite::Error;
pub type DbResult<T> = Result<T, DbError>;
/// A round_queue row: episode_id, show_id, play_order, state, playlist, updated_at, dirty.
pub type RoundQueueRow = (String, String, i32, String, String, String, i32);

/// The navigate-away record's size cap (contract "Leaves"): 3 GB, held as a
/// row count so measuring it is two index lookups rather than a scan of the
/// table over the network share.
pub const LEAVES_CAP_BYTES: i64 = 3_000_000_000;

/// What one `playback_leaves` row takes on disk, its two indexes included,
/// rounded up from the measurement in the test
/// `a_leave_row_takes_no_more_than_the_cap_assumes` (dbstat over realistic
/// rows measured 434 bytes), so the 6 million row cap keeps the table under
/// [`LEAVES_CAP_BYTES`].
pub const LEAVE_ROW_BYTES: i64 = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeaveCap {
    /// Rows kept; past it the oldest go first.
    pub max_rows: i64,
    /// The cap is checked when a new row's rowid is a multiple of this, never
    /// on any other write.
    pub check_every: i64,
}

impl Default for LeaveCap {
    fn default() -> LeaveCap {
        LeaveCap {
            max_rows: LEAVES_CAP_BYTES / LEAVE_ROW_BYTES,
            check_every: 1000,
        }
    }
}

/// Where a library that is worked on in memory is kept: the service's Postgres. It is asked at the start
/// and the end of each turn ([`Replica::turn`]).
pub trait Keeper: Send {
    /// Let nobody else change the library until `end`, and bring `db` to what is kept.
    fn begin(&mut self, db: &mut Connection) -> Result<(), String>;
    /// Keep what changed in `db` since `begin`, or with `keep` false take it back. When this fails nothing of
    /// it is kept, and the next `begin` puts `db` right.
    fn end(&mut self, db: &mut Connection, keep: bool) -> Result<(), String>;
}

/// Whose turn it is: one thread's at a time.
#[derive(Default)]
struct Turns {
    keeper: Mutex<Option<Box<dyn Keeper>>>,
    /// Who has it, and since when.
    holder: Mutex<Option<(std::thread::ThreadId, std::time::Instant)>>,
}

/// Gives the turn back, also when what was done in it panics.
struct Held<'a>(&'a Turns);

impl Drop for Held<'_> {
    fn drop(&mut self) {
        *lock(&self.0.holder) = None;
    }
}

pub struct Replica {
    /// Where the library is asked for when a service holds it; `None` for the
    /// file at `path`, which the service itself opens.
    service: Option<Arc<Service>>,
    /// What answers in the service's place in offline mode ([`crate::away`]).
    offline: Mutex<Option<Arc<Replica>>>,
    path: String,
    leave_cap: Mutex<LeaveCap>,
    turns: Turns,
    /// How a connection is opened: read-write normally, read-only for a
    /// snapshot ([`Replica::open_read_only`]).
    flags: OpenFlags,
    /// `None` while the database can't be reached: calls then fail at once
    /// instead of waiting on the network, and [`Replica::revision`] reconnects.
    connection: Mutex<Option<Connection>>,
    reachable: AtomicBool,
    last_failure: Mutex<Option<String>>,
}

/// A connection that hit one of these is finished. Windows gives an open file's
/// handle up for good when its SMB session drops, so the connection keeps
/// failing after the share returns, while a new one works at once.
fn is_connection_failure(error: &DbError) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(
            ErrorCode::SystemIoFailure
                | ErrorCode::CannotOpen
                | ErrorCode::DatabaseBusy
                | ErrorCode::DatabaseLocked
                | ErrorCode::DatabaseCorrupt
                | ErrorCode::NotADatabase
                | ErrorCode::FileLockingProtocolFailed
                | ErrorCode::ReadOnly
                | ErrorCode::DiskFull
        )
    )
}

fn unreachable_error() -> DbError {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
        Some("the database is unreachable".into()),
    )
}

fn refused(why: String) -> DbError {
    DbError::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
        Some(why),
    )
}

/// A read-only connection is a snapshot's: it is read as it is, so the schema
/// is never applied to it.
fn open_connection(path: &str, flags: OpenFlags) -> DbResult<Connection> {
    let conn = Connection::open_with_flags(path, flags)?;
    conn.busy_timeout(std::time::Duration::from_secs(15))?;
    if !flags.contains(OpenFlags::SQLITE_OPEN_READ_ONLY) {
        conn.execute_batch(SCHEMA)?;
    }
    Ok(conn)
}

fn read_only_flags() -> OpenFlags {
    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Replica {
    /// A replica that must work now; for tests and tools.
    pub fn new(path: &str) -> Replica {
        let replica = Self::connect(path);
        assert!(
            replica.is_reachable(),
            "open shows database: {:?}",
            replica.failure()
        );
        replica
    }

    /// Open `path`. An unreachable database still gives a replica: it fails
    /// each call explicitly until [`Replica::revision`] gets a connection.
    pub fn connect(path: &str) -> Replica {
        let flags = OpenFlags::default();
        let opened = open_connection(path, flags);
        let replica = Replica::unconnected(path, flags);
        match opened {
            Ok(conn) => replica.install(conn),
            Err(e) => replica.record_failure(&e),
        }
        replica
    }

    /// The library `keeper` keeps, worked on in memory.
    pub fn kept(keeper: Box<dyn Keeper>) -> DbResult<Replica> {
        let flags = OpenFlags::default();
        let mut replica = Replica::unconnected(":memory:", flags);
        replica.turns.keeper = Mutex::new(Some(keeper));
        replica.install(open_connection(":memory:", flags)?);
        replica.turn(|| Ok(()), refused)?;
        Ok(replica)
    }

    /// Do `work` with nobody else at the library: all of it is kept, or, when it fails, nothing. Calls
    /// within it are part of it. `say` makes its error of why the library couldn't be read or kept.
    pub fn turn<T, E>(
        &self,
        work: impl FnOnce() -> Result<T, E>,
        say: impl Fn(String) -> E,
    ) -> Result<T, E> {
        let me = std::thread::current().id();
        if lock(&self.turns.holder).is_some_and(|(holder, _)| holder == me) {
            return work();
        }
        let mut keeper = lock(&self.turns.keeper);
        *lock(&self.turns.holder) = Some((me, std::time::Instant::now()));
        let _held = Held(&self.turns);
        let mut with = |step: &dyn Fn(&mut Box<dyn Keeper>, &mut Connection) -> Result<(), String>| {
            let mut connection = lock(&self.connection);
            match (keeper.as_mut(), connection.as_mut()) {
                (Some(keeper), Some(db)) => step(keeper, db),
                _ => Ok(()),
            }
        };
        with(&|k, db| k.begin(db)).map_err(&say)?;
        let done = work();
        let ended = with(&|k, db| k.end(db, done.is_ok()));
        let done = done?;
        ended.map_err(say)?;
        Ok(done)
    }

    /// How long the turn that is going on has taken.
    pub fn turn_time(&self) -> std::time::Duration {
        lock(&self.turns.holder).map_or(std::time::Duration::ZERO, |(_, since)| since.elapsed())
    }

    /// Open a snapshot of the database read-only: nothing is written to it,
    /// the schema included. A file that isn't a shows database, or is missing,
    /// is an error, since a snapshot is only ever read (see "Trip" in
    /// `docs/feature-contracts/round-and-advance.md`).
    pub fn open_read_only(path: &str) -> DbResult<Replica> {
        let flags = read_only_flags();
        let conn = open_connection(path, flags)?;
        conn.query_row("SELECT COUNT(*) FROM shows", [], |r| r.get::<_, i64>(0))?;
        let replica = Replica::unconnected(path, flags);
        replica.install(conn);
        Ok(replica)
    }

    /// The library `service` holds. Like [`Replica::connect`], a service that
    /// can't be reached still gives a replica, and [`Replica::revision`] is
    /// what notices it coming back.
    pub fn remote(service: Arc<Service>) -> Replica {
        let mut replica = Replica::unconnected(service.address(), OpenFlags::default());
        replica.service = Some(service);
        let _ = replica.revision();
        replica
    }

    /// The service's answer to the call `name`, or `None` when this replica is
    /// the file and answers for itself. Only [`Replica::revision`] tries a
    /// service known to be away, so other calls fail at once meanwhile.
    fn ask<T: DeserializeOwned>(&self, name: &str, args: impl Serialize) -> Option<DbResult<T>> {
        let service = self.service.as_ref()?;
        if let Some(db) = self.offline() {
            let answer = if HOME_ONLY.contains(&name) {
                Err("that has to wait until this device checks home".to_string())
            } else {
                serde_json::to_value(args)
                    .map_err(|e| e.to_string())
                    .and_then(|args| calls::answer(&db, name, args))
                    .and_then(|v| serde_json::from_value(v).map_err(|e| e.to_string()))
            };
            return Some(answer.map_err(refused));
        }
        if name != "revision" && !self.is_reachable() {
            return Some(Err(unreachable_error()));
        }
        Some(match service.call(name, args) {
            Ok(answer) => {
                *lock(&self.last_failure) = None;
                if !self.reachable.swap(true, Ordering::SeqCst) {
                    log::info!("the Shows service at {} answers", self.path);
                }
                Ok(answer)
            }
            Err(CallError::Unreachable(why)) => {
                let error = DbError::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
                    Some(why),
                );
                self.record_failure(&error);
                Err(error)
            }
            // The service is there and said no: the call failed, not the link.
            Err(CallError::Refused(why)) => Err(refused(why)),
        })
    }

    /// Write a whole, consistent copy of the database to the new file `to`.
    pub fn copy_to(&self, to: &str) -> DbResult<()> {
        self.with_conn(|conn| conn.execute("VACUUM INTO ?1", params![to]).map(|_| ()))
    }

    /// Who leads, as last stored; see [`crate::leader`].
    pub fn leadership(&self) -> DbResult<Leadership> {
        Ok(self.meta("leadership")?.unwrap_or_default())
    }

    pub fn save_leadership(&self, leadership: &Leadership) -> DbResult<()> {
        self.set_meta("leadership", leadership)
    }

    /// An error naming what SQLite found wrong with the file, if anything.
    pub fn quick_check(&self) -> DbResult<()> {
        self.with_conn(|conn| {
            let found: String = conn.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
            if found == "ok" {
                return Ok(());
            }
            Err(DbError::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
                Some(found),
            ))
        })
    }

    fn unconnected(path: &str, flags: OpenFlags) -> Replica {
        Replica {
            service: None,
            offline: Mutex::new(None),
            path: path.to_string(),
            leave_cap: Mutex::new(LeaveCap::default()),
            turns: Turns::default(),
            flags,
            connection: Mutex::new(None),
            reachable: AtomicBool::new(false),
            last_failure: Mutex::new(None),
        }
    }

    /// Reconnections never create the file: a missing database is a failure,
    /// not an empty library.
    fn reopen(&self) -> DbResult<Connection> {
        open_connection(
            &self.path,
            self.flags.difference(OpenFlags::SQLITE_OPEN_CREATE),
        )
    }

    fn install(&self, conn: Connection) {
        *lock(&self.connection) = Some(conn);
        *lock(&self.last_failure) = None;
        self.reachable.store(true, Ordering::SeqCst);
    }

    fn record_failure(&self, error: &DbError) {
        if self.reachable.swap(false, Ordering::SeqCst) {
            log::error!("database {} unreachable: {error}", self.path);
        }
        *lock(&self.last_failure) = Some(error.to_string());
    }

    pub fn is_reachable(&self) -> bool {
        self.reachable.load(Ordering::SeqCst)
    }

    /// Why the database can't be reached, while it can't.
    pub fn failure(&self) -> Option<String> {
        lock(&self.last_failure).clone()
    }

    /// Run `op` on the connection. A connection that fails is replaced once
    /// straight away, since a dropped session often comes right back; if that
    /// fails too the database is unreachable until [`Replica::revision`]
    /// reconnects. `op` may run twice: its uncommitted work rolled back with
    /// the failed connection.
    fn with_conn<T>(&self, mut op: impl FnMut(&mut Connection) -> DbResult<T>) -> DbResult<T> {
        if self.path == ":memory:" {
            // Nothing to connect to anew.
            return self.turn(
                || op(lock(&self.connection).as_mut().ok_or_else(unreachable_error)?),
                refused,
            );
        }
        let mut connection = lock(&self.connection);
        let conn = connection.as_mut().ok_or_else(unreachable_error)?;
        let error = match op(conn) {
            Err(e) if is_connection_failure(&e) => e,
            outcome => return outcome,
        };
        log::warn!("database connection failed: {error}");
        *connection = None;
        let mut fresh = match self.reopen() {
            Ok(fresh) => fresh,
            Err(e) => {
                self.record_failure(&e);
                return Err(e);
            }
        };
        let outcome = op(&mut fresh);
        match &outcome {
            Err(e) if is_connection_failure(e) => self.record_failure(e),
            _ => *connection = Some(fresh),
        }
        outcome
    }

    /// The shared change counter. This is also how an unreachable database is
    /// noticed coming back: it reconnects, outside the lock so other calls keep
    /// failing fast while the network decides.
    pub fn revision(&self) -> DbResult<i64> {
        if let Some(answer) = self.ask("revision", ()) {
            return answer;
        }
        let connected = lock(&self.connection).is_some();
        if !connected {
            match self.reopen() {
                Ok(conn) => {
                    self.install(conn);
                    log::info!("database {} reachable again", self.path);
                }
                Err(e) => {
                    self.record_failure(&e);
                    return Err(e);
                }
            }
        }
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT CAST(value AS INTEGER) FROM meta WHERE key='revision'",
                [],
                |r| r.get(0),
            )
        })
    }

    #[cfg(test)]
    pub fn seed_test_shows(&self, shows: &[Show]) {
        self.add_shows(shows).expect("seed shows");
    }

    /// Add `shows` as they are, their ids and marks included.
    pub(crate) fn add_shows(&self, shows: &[Show]) -> DbResult<()> {
        let updated_at = now();
        self.with_conn(|conn| {
            let tx = conn.transaction()?;
            for show in shows {
                tx.execute(
                    "INSERT INTO shows(id,playlist,name,root_path,date_added,removed_at,updated_at,dirty) VALUES(?1,?2,?3,?4,?5,?6,?7,0)",
                    params![show.id, show.playlist, show.name, show.root_path, show.date_added, show.removed_at, updated_at],
                )?;
                if show.kept_when_finished {
                    tx.execute(
                        "INSERT INTO shows_kept_when_finished(show_id) VALUES(?1)",
                        params![show.id],
                    )?;
                }
                for episode in &show.episodes {
                    tx.execute(
                        "INSERT INTO episodes(id,show_id,relative_path,position,watched_at,resume_pos,updated_at,dirty) VALUES(?1,?2,?3,?4,?5,?6,?7,0)",
                        params![episode.id, show.id, episode.relative_path, episode.position, episode.watched_at, episode.resume_pos, updated_at],
                    )?;
                }
            }
            tx.commit()
        })
    }

    // ── offline mode ─────────────────────────────────────────────────────
    /// Answer from `db` instead of the service until [`Replica::go_home`].
    pub fn go_offline(&self, db: Arc<Replica>) {
        *lock(&self.offline) = Some(db);
        *lock(&self.last_failure) = None;
        self.reachable.store(true, Ordering::SeqCst);
    }

    /// Ask the service again. Returns what offline mode answered from.
    pub fn go_home(&self) -> Option<Arc<Replica>> {
        let db = lock(&self.offline).take();
        if db.is_some() {
            self.reachable.store(false, Ordering::SeqCst);
            let _ = self.revision();
        }
        db
    }

    pub fn offline(&self) -> Option<Arc<Replica>> {
        lock(&self.offline).clone()
    }

    /// The episodes marked watched in this file, oldest first, as marks to land
    /// elsewhere.
    pub(crate) fn watched_here(&self) -> DbResult<Vec<PendingWatch>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT h.show_id, h.episode_id, s.playlist, h.played_at, e.resume_pos \
                 FROM watch_history h JOIN shows s ON s.id=h.show_id \
                 JOIN episodes e ON e.id=h.episode_id ORDER BY h.played_at, h.rowid",
            )?;
            stmt.query_map([], |r| {
                Ok(PendingWatch {
                    show_id: r.get(0)?,
                    episode_id: r.get(1)?,
                    playlist: r.get(2)?,
                    watched_at: r.get(3)?,
                    resume_pos: r.get(4)?,
                })
            })?
            .collect()
        })
    }

    pub(crate) fn forget_history(&self) -> DbResult<()> {
        self.with_conn(|conn| conn.execute("DELETE FROM watch_history", []).map(|_| ()))
    }

    pub(crate) fn all_leaves(&self) -> DbResult<Vec<PlaybackLeave>> {
        let left: Vec<String> = self.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT DISTINCT episode_id FROM playback_leaves")?;
            stmt.query_map([], |r| r.get(0))?.collect()
        })?;
        let mut all = Vec::new();
        for episode in left {
            all.extend(self.leaves(&episode)?);
        }
        Ok(all)
    }

    pub(crate) fn meta<T: DeserializeOwned>(&self, key: &str) -> DbResult<Option<T>> {
        let stored: Option<String> = self.with_conn(|conn| {
            conn.query_row("SELECT value FROM meta WHERE key=?1", params![key], |r| {
                r.get(0)
            })
            .optional()
        })?;
        stored
            .map(|text| serde_json::from_str(&text))
            .transpose()
            .map_err(|e| DbError::ToSqlConversionFailure(Box::new(e)))
    }

    pub(crate) fn set_meta(&self, key: &str, value: &impl Serialize) -> DbResult<()> {
        let text = serde_json::to_string(value)
            .map_err(|e| DbError::ToSqlConversionFailure(Box::new(e)))?;
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO meta(key, value) VALUES(?1, ?2) \
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![key, text],
            )
            .map(|_| ())
        })
    }

    /// Lose the connection the way a dropped share does, for tests.
    #[cfg(test)]
    pub fn drop_connection_for_test(&self) {
        *lock(&self.connection) = None;
        self.record_failure(&unreachable_error());
    }

    // ── reads ───────────────────────────────────────────────────────────
    /// Non-removed shows in `playlist`, with episodes — the input to
    /// [`engine::next_round`].
    pub fn active_shows(&self, playlist: &str) -> DbResult<Vec<Show>> {
        if let Some(answer) = self.ask("active_shows", (playlist,)) {
            return answer;
        }
        self.with_conn(|conn| {
            let mut stmt =
                conn.prepare("SELECT id FROM shows WHERE removed_at IS NULL AND playlist=?1")?;
            let ids = stmt
                .query_map(params![playlist], |r| r.get::<_, String>(0))?
                .collect::<DbResult<Vec<_>>>()?;
            load_shows(conn, &ids)
        })
    }

    /// Every playlist holding a non-removed show, by name.
    pub fn playlists(&self) -> DbResult<Vec<String>> {
        if let Some(answer) = self.ask("playlists", ()) {
            return answer;
        }
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT DISTINCT playlist FROM shows WHERE removed_at IS NULL ORDER BY playlist",
            )?;
            stmt.query_map([], |r| r.get::<_, String>(0))?
                .collect::<DbResult<Vec<_>>>()
        })
    }

    pub fn all_shows(&self) -> DbResult<Vec<Show>> {
        if let Some(answer) = self.ask("all_shows", ()) {
            return answer;
        }
        self.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT id FROM shows WHERE removed_at IS NULL")?;
            let ids = stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<DbResult<Vec<_>>>()?;
            load_shows(conn, &ids)
        })
    }

    pub fn show(&self, show_id: &str) -> DbResult<Option<Show>> {
        if let Some(answer) = self.ask("show", (show_id,)) {
            return answer;
        }
        self.with_conn(|conn| load_show(conn, show_id))
    }

    /// Which of `episode_ids` are watched.
    pub fn watched_among(
        &self,
        episode_ids: &[String],
    ) -> DbResult<std::collections::HashSet<String>> {
        if let Some(answer) = self.ask("watched_among", (episode_ids,)) {
            return answer;
        }
        self.with_conn(|conn| {
            let mut stmt =
                conn.prepare("SELECT 1 FROM episodes WHERE id=?1 AND watched_at IS NOT NULL")?;
            let mut watched = std::collections::HashSet::new();
            for id in episode_ids {
                if stmt.exists(params![id])? {
                    watched.insert(id.clone());
                }
            }
            Ok(watched)
        })
    }

    pub fn resume_pos(&self, episode_id: &str) -> DbResult<Option<f64>> {
        if let Some(answer) = self.ask("resume_pos", (episode_id,)) {
            return answer;
        }
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT resume_pos FROM episodes WHERE id=?1",
                    params![episode_id],
                    |r| r.get::<_, Option<f64>>(0),
                )
                .optional()?
                .flatten())
        })
    }

    /// The track choices an episode plays with. Each, subtitle and audio, is
    /// its own or, until it has one, the latest made on any episode of its
    /// show, so a choice carries on through the show (contract T1).
    pub fn playback_preferences(&self, episode_id: &str) -> DbResult<EpisodePlaybackPreferences> {
        if let Some(answer) = self.ask("playback_preferences", (episode_id,)) {
            return answer;
        }
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT COALESCE(own.subtitle_track, (
                         SELECT p.subtitle_track FROM episodes sibling
                         JOIN episode_playback_preferences p ON p.episode_id=sibling.id
                         WHERE sibling.show_id=e.show_id AND p.subtitle_track IS NOT NULL
                         ORDER BY p.updated_at DESC LIMIT 1
                     )), COALESCE(own.audio_track, (
                         SELECT p.audio_track FROM episodes sibling
                         JOIN episode_playback_preferences p ON p.episode_id=sibling.id
                         WHERE sibling.show_id=e.show_id AND p.audio_track IS NOT NULL
                         ORDER BY p.updated_at DESC LIMIT 1
                     ))
                     FROM episodes e
                     LEFT JOIN episode_playback_preferences own ON own.episode_id=e.id
                     WHERE e.id=?1",
                    params![episode_id],
                    |r| {
                        Ok(EpisodePlaybackPreferences {
                            subtitle_track: r.get(0)?,
                            audio_track: r.get(1)?,
                        })
                    },
                )
                .optional()?
                .unwrap_or_default())
        })
    }

    pub fn get_volume(&self) -> DbResult<Option<f64>> {
        if let Some(answer) = self.ask("get_volume", ()) {
            return answer;
        }
        self.with_conn(|conn| {
            Ok(conn
                .query_row("SELECT value FROM meta WHERE key = 'volume'", [], |r| {
                    r.get::<_, String>(0)
                })
                .optional()?
                .and_then(|s| s.parse().ok()))
        })
    }

    pub fn set_volume(&self, vol: f64) -> DbResult<()> {
        if let Some(answer) = self.ask("set_volume", (vol,)) {
            return answer;
        }
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO meta (key, value) VALUES ('volume', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![vol.to_string()],
            )?;
            Ok(())
        })
    }

    // ── mutations ───────────────────────────────────────────────────────
    /// Mark `(show_id, episode_id)` pairs watched via the engine; persist
    /// watched_at/removed_at, append history. Returns (newly-watched, removed ids).
    #[cfg(test)]
    pub fn advance(&self, entries: &[(String, String)]) -> DbResult<(usize, Vec<String>)> {
        self.advance_at(entries, &now(), None)
    }

    /// Marks episodes watched by their IDs alone, through [`Replica::advance_at`], so a
    /// mark made outside the player (an episode watched on the phone) lands exactly
    /// as one the player made: a history row, its show tombstoned if that emptied it,
    /// and an already-watched episode left as it was (I3). Returns how many were newly
    /// marked and the IDs no episode has.
    pub fn advance_episodes(&self, episode_ids: &[String]) -> DbResult<(usize, Vec<String>)> {
        if let Some(answer) = self.ask("advance_episodes", (episode_ids,)) {
            return answer;
        }
        let mut entries = Vec::new();
        let mut unknown = Vec::new();
        self.with_conn(|conn| {
            // A retry after a dropped connection runs this again from the start.
            entries.clear();
            unknown.clear();
            for eid in episode_ids {
                let show: Option<String> = conn
                    .query_row(
                        "SELECT show_id FROM episodes WHERE id=?1",
                        params![eid],
                        |r| r.get(0),
                    )
                    .optional()?;
                match show {
                    Some(sid) => entries.push((sid, eid.clone())),
                    None => unknown.push(eid.clone()),
                }
            }
            Ok(())
        })?;
        let (n, _) = self.advance_at(&entries, &now(), None)?;
        Ok((n, unknown))
    }

    /// [`Replica::advance`] with the time the episodes were watched, which
    /// differs from now when a mark waited out an outage, and where playback
    /// left them. `left_at` is a skip's spot: it becomes the resume position,
    /// on an episode watched before too, so going back to it carries on from
    /// there. `None` is a natural end (or a mark made away from the player):
    /// a newly watched episode then loses its resume position and replays
    /// from the start (P2), and one watched before is left as it was (I3).
    pub fn advance_at(
        &self,
        entries: &[(String, String)],
        at: &str,
        left_at: Option<f64>,
    ) -> DbResult<(usize, Vec<String>)> {
        if let Some(answer) = self.ask("advance_at", (entries, at, left_at)) {
            return answer;
        }
        let mut by_show: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (sid, eid) in entries {
            by_show.entry(sid.clone()).or_default().push(eid.clone());
        }
        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut advanced_total = 0;
            let mut removed = Vec::new();
            for (sid, eids) in &by_show {
                let Some(mut sh) = load_show(&tx, sid)? else {
                    continue;
                };
                let (history, n, tombstoned) = engine::advance(&mut sh, eids, at);
                if let Some(pos) = left_at {
                    for ep in &sh.episodes {
                        let rewatched = eids.contains(&ep.id)
                            && !history.iter().any(|h| h.episode_id == ep.id);
                        if rewatched {
                            write_resume(&tx, &ep.id, Some(pos), at)?;
                        }
                    }
                }
                if n == 0 {
                    continue;
                }
                for h in &history {
                    tx.execute(
                        "UPDATE episodes SET watched_at=?1, resume_pos=?2, updated_at=?3, dirty=0 WHERE id=?4",
                        params![at, left_at, at, h.episode_id],
                    )?;
                    tx.execute(
                        "INSERT INTO watch_history(id,show_id,episode_id,relative_path,played_at,dirty) VALUES(?1,?2,?3,?4,?5,0)",
                        params![Uuid::new_v4().to_string(), h.show_id, h.episode_id, h.relative_path, h.played_at],
                    )?;
                }
                if tombstoned {
                    tx.execute(
                        "UPDATE shows SET removed_at=?1, updated_at=?2, dirty=0 WHERE id=?3",
                        params![at, at, sid],
                    )?;
                    removed.push(sid.clone());
                }
                advanced_total += n;
            }
            tx.commit()?;
            Ok((advanced_total, removed))
        })
    }

    pub fn defer(&self, show_id: &str, episode_id: &str) -> DbResult<bool> {
        if let Some(answer) = self.ask("defer", (show_id, episode_id)) {
            return answer;
        }
        let now = now();
        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let Some(mut sh) = load_show(&tx, show_id)? else {
                return Ok(false);
            };
            if !engine::defer(&mut sh.episodes, episode_id) {
                return Ok(false);
            }
            let pos = sh
                .episodes
                .iter()
                .find(|e| e.id == episode_id)
                .map(|e| e.position)
                .expect("deferred episode present");
            tx.execute(
                "UPDATE episodes SET position=?1, updated_at=?2, dirty=0 WHERE id=?3",
                params![pos, now, episode_id],
            )?;
            tx.commit()?;
            Ok(true)
        })
    }

    pub fn set_resume(&self, episode_id: &str, pos: Option<f64>) -> DbResult<()> {
        if let Some(answer) = self.ask("set_resume", (episode_id, pos)) {
            return answer;
        }
        let now = now();
        self.with_conn(|conn| write_resume(conn, episode_id, pos, &now))
    }

    /// Set `episode_id`'s resume position only while it is unwatched, checked
    /// and written in one transaction, so a stop point made elsewhere (the
    /// phone's, see "Inbox" in the contract) never puts a position back on an
    /// episode watched meanwhile. Returns whether the episode is unwatched and
    /// now holds `pos`; false for a watched or unknown episode.
    pub fn set_resume_if_unwatched(&self, episode_id: &str, pos: f64) -> DbResult<bool> {
        if let Some(answer) = self.ask("set_resume_if_unwatched", (episode_id, pos)) {
            return answer;
        }
        let now = now();
        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let found = tx
                .query_row(
                    "SELECT watched_at IS NULL, resume_pos FROM episodes WHERE id=?1",
                    params![episode_id],
                    |r| Ok((r.get::<_, bool>(0)?, r.get::<_, Option<f64>>(1)?)),
                )
                .optional()?;
            let Some((true, current)) = found else {
                return Ok(false);
            };
            if !resume_pos_matches(current, Some(pos)) {
                tx.execute(
                    "UPDATE episodes SET resume_pos=?1, updated_at=?2, dirty=0 WHERE id=?3",
                    params![pos, now, episode_id],
                )?;
            }
            tx.commit()?;
            Ok(true)
        })
    }

    pub fn set_subtitle_track(&self, episode_id: &str, sid: &str) -> DbResult<()> {
        if let Some(answer) = self.ask("set_subtitle_track", (episode_id, sid)) {
            return answer;
        }
        self.set_playback_preference(episode_id, "subtitle_track", sid)
    }

    pub fn set_audio_track(&self, episode_id: &str, aid: &str) -> DbResult<()> {
        if let Some(answer) = self.ask("set_audio_track", (episode_id, aid)) {
            return answer;
        }
        self.set_playback_preference(episode_id, "audio_track", aid)
    }

    fn set_playback_preference(&self, episode_id: &str, column: &str, value: &str) -> DbResult<()> {
        debug_assert!(matches!(column, "subtitle_track" | "audio_track"));
        let now = now();
        self.with_conn(|conn| {
            let current: Option<String> = conn
                .query_row(
                    &format!("SELECT {column} FROM episode_playback_preferences WHERE episode_id=?1"),
                    params![episode_id],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten();
            if current.as_deref() == Some(value) {
                return Ok(());
            }
            conn.execute(
                &format!(
                    "INSERT INTO episode_playback_preferences(episode_id,{column},updated_at) VALUES(?1,?2,?3)
                     ON CONFLICT(episode_id) DO UPDATE SET {column}=excluded.{column}, updated_at=excluded.updated_at"
                ),
                params![episode_id, value, now],
            )?;
            Ok(())
        })
    }

    /// Append one leave (contract "Leaves"). Landing the same leave again
    /// changes nothing: its id is already there. Every
    /// [`LeaveCap::check_every`]th row also holds the table to its cap.
    pub fn record_leave(&self, leave: &PlaybackLeave) -> DbResult<()> {
        if let Some(answer) = self.ask("record_leave", (leave,)) {
            return answer;
        }
        let cap = *lock(&self.leave_cap);
        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let added = tx.execute(
                "INSERT OR IGNORE INTO playback_leaves(id,episode_id,show_id,relative_path,playlist,position,duration,reason,computer,left_at) \
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                params![
                    leave.id,
                    leave.episode_id,
                    leave.show_id,
                    leave.relative_path,
                    leave.playlist,
                    leave.position,
                    leave.duration,
                    leave.reason.as_str(),
                    leave.computer,
                    leave.left_at
                ],
            )?;
            if added == 1 && tx.last_insert_rowid() % cap.check_every == 0 {
                prune_leaves(&tx, cap.max_rows)?;
            }
            tx.commit()
        })
    }

    /// Hold `playback_leaves` to a smaller cap, for tests.
    #[cfg(test)]
    pub fn set_leave_cap_for_test(&self, cap: LeaveCap) {
        *lock(&self.leave_cap) = cap;
    }

    /// Every leave of an episode, oldest first.
    pub fn leaves(&self, episode_id: &str) -> DbResult<Vec<PlaybackLeave>> {
        if let Some(answer) = self.ask("leaves", (episode_id,)) {
            return answer;
        }
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id,episode_id,show_id,relative_path,playlist,position,duration,reason,computer,left_at \
                 FROM playback_leaves WHERE episode_id=?1 ORDER BY left_at, rowid",
            )?;
            stmt.query_map(params![episode_id], |r| {
                let reason: String = r.get(7)?;
                Ok(PlaybackLeave {
                    id: r.get(0)?,
                    episode_id: r.get(1)?,
                    show_id: r.get(2)?,
                    relative_path: r.get(3)?,
                    playlist: r.get(4)?,
                    position: r.get(5)?,
                    duration: r.get(6)?,
                    reason: LeaveReason::parse(&reason).ok_or_else(|| {
                        rusqlite::Error::FromSqlConversionFailure(
                            7,
                            rusqlite::types::Type::Text,
                            format!("unknown leave reason {reason:?}").into(),
                        )
                    })?,
                    computer: r.get(8)?,
                    left_at: r.get(9)?,
                })
            })?
            .collect()
        })
    }

    // ── library management ──────────────────────────────────────────────
    pub fn create_show(
        &self,
        playlist: &str,
        name: &str,
        root_path: &str,
        episodes: &[String],
    ) -> DbResult<String> {
        if let Some(answer) = self.ask("create_show", (playlist, name, root_path, episodes)) {
            return answer;
        }
        let now = now();
        let sid = Uuid::new_v4().to_string();
        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "INSERT INTO shows(id,playlist,name,root_path,date_added,removed_at,updated_at,dirty) VALUES(?1,?2,?3,?4,?5,NULL,?6,0)",
                params![sid, playlist, name, root_path, now, now],
            )?;
            for (i, rel) in episodes.iter().enumerate() {
                tx.execute(
                    "INSERT INTO episodes(id,show_id,relative_path,position,watched_at,resume_pos,updated_at,dirty) VALUES(?1,?2,?3,?4,NULL,NULL,?5,0)",
                    params![Uuid::new_v4().to_string(), sid, rel, i as i64, now],
                )?;
            }
            tx.commit()?;
            Ok(sid.clone())
        })
    }

    pub fn update_show(
        &self,
        show_id: &str,
        name: Option<&str>,
        root_path: Option<&str>,
        playlist: Option<&str>,
    ) -> DbResult<bool> {
        if let Some(answer) = self.ask("update_show", (show_id, name, root_path, playlist)) {
            return answer;
        }
        let now = now();
        let mut sets: Vec<&str> = Vec::new();
        let mut vals: Vec<String> = Vec::new();
        if let Some(n) = name {
            sets.push("name=?");
            vals.push(n.to_string());
        }
        if let Some(r) = root_path {
            sets.push("root_path=?");
            vals.push(r.to_string());
        }
        if let Some(p) = playlist {
            sets.push("playlist=?");
            vals.push(p.to_string());
        }
        if sets.is_empty() {
            return Ok(false);
        }
        sets.push("updated_at=?");
        vals.push(now);
        vals.push(show_id.to_string()); // for WHERE id=?
        let sql = format!("UPDATE shows SET {} WHERE id=?", sets.join(", "));
        self.with_conn(|conn| Ok(conn.execute(&sql, params_from_iter(vals.iter()))? > 0))
    }

    /// Tombstone a show (removes it from rotation). Soft-delete — the engine
    /// skips removed shows.
    pub fn remove_show(&self, show_id: &str) -> DbResult<bool> {
        if let Some(answer) = self.ask("remove_show", (show_id,)) {
            return answer;
        }
        let now = now();
        self.with_conn(|conn| {
            let n = conn.execute(
                "UPDATE shows SET removed_at=?1, updated_at=?2, dirty=0 WHERE id=?3",
                params![now, now, show_id],
            )?;
            Ok(n > 0)
        })
    }

    /// Mark all episodes of a show as watched, and tombstone/remove the show.
    pub fn mark_show_watched(&self, show_id: &str) -> DbResult<bool> {
        if let Some(answer) = self.ask("mark_show_watched", (show_id,)) {
            return answer;
        }
        let now = now();
        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let unwatched: Vec<(String, String)> = {
                let mut stmt = tx.prepare(
                    "SELECT id, relative_path FROM episodes WHERE show_id=?1 AND watched_at IS NULL",
                )?;
                stmt.query_map(params![show_id], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<DbResult<_>>()?
            };

            for (eid, rel) in &unwatched {
                tx.execute(
                    "UPDATE episodes SET watched_at=?1, updated_at=?2, dirty=0 WHERE id=?3",
                    params![now, now, eid],
                )?;
                tx.execute(
                    "INSERT INTO watch_history(id,show_id,episode_id,relative_path,played_at,dirty) VALUES(?1,?2,?3,?4,?5,0)",
                    params![Uuid::new_v4().to_string(), show_id, eid, rel, now],
                )?;
            }

            // A show kept when finished stays on its playlist (K1).
            let n = tx.execute(
                "UPDATE shows SET removed_at=?1, updated_at=?2, dirty=0 WHERE id=?3 \
                 AND NOT EXISTS (SELECT 1 FROM shows_kept_when_finished WHERE show_id=?3)",
                params![now, now, show_id],
            )?;
            tx.commit()?;
            Ok(n > 0)
        })
    }

    /// Mark all episodes of a show as unwatched, reset resume positions, and restore the show.
    pub fn mark_show_unwatched(&self, show_id: &str) -> DbResult<()> {
        if let Some(answer) = self.ask("mark_show_unwatched", (show_id,)) {
            return answer;
        }
        let now = now();
        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "UPDATE shows SET removed_at=NULL, updated_at=?1, dirty=0 WHERE id=?2",
                params![now, show_id],
            )?;
            tx.execute(
                "UPDATE episodes SET watched_at=NULL, resume_pos=NULL, updated_at=?1, dirty=0 WHERE show_id=?2",
                params![now, show_id],
            )?;
            tx.execute(
                "DELETE FROM watch_history WHERE show_id=?1",
                params![show_id],
            )?;
            tx.commit()
        })
    }

    /// Every non-removed show's `(id, root_path)`, for keeping one show's
    /// files out of another's scan ([`crate::scan::outside_other_shows`]).
    pub fn show_roots(&self) -> DbResult<Vec<(String, String)>> {
        if let Some(answer) = self.ask("show_roots", ()) {
            return answer;
        }
        self.with_conn(|conn| {
            let mut stmt =
                conn.prepare("SELECT id, root_path FROM shows WHERE removed_at IS NULL")?;
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect()
        })
    }

    /// The roots of every non-removed show but `show_id`: the folders a scan
    /// of `show_id` leaves out ([`crate::scan::scan_show`]).
    pub fn other_show_roots(&self, show_id: &str) -> DbResult<Vec<String>> {
        Ok(self
            .show_roots()?
            .into_iter()
            .filter(|(id, _)| id != show_id)
            .map(|(_, root)| root)
            .collect())
    }

    /// Add the files of `sorted_rels` the show doesn't have yet, after its
    /// last episode in the order given, so new files never jump the queue
    /// (I5, K2). Nothing already stored moves or goes. Returns how many were
    /// added.
    pub fn take_in_new_files(&self, show_id: &str, sorted_rels: &[String]) -> DbResult<usize> {
        if let Some(answer) = self.ask("take_in_new_files", (show_id, sorted_rels)) {
            return answer;
        }
        let now = now();
        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let existing: HashSet<String> = {
                let mut stmt = tx.prepare("SELECT relative_path FROM episodes WHERE show_id=?1")?;
                stmt.query_map(params![show_id], |r| r.get(0))?
                    .collect::<DbResult<_>>()?
            };
            let first: i64 = tx.query_row(
                "SELECT COALESCE(MAX(position), -1) + 1 FROM episodes WHERE show_id=?1",
                params![show_id],
                |r| r.get(0),
            )?;
            let new: Vec<&String> = sorted_rels
                .iter()
                .filter(|rel| !existing.contains(*rel))
                .collect();
            for (i, rel) in new.iter().enumerate() {
                tx.execute(
                    "INSERT INTO episodes(id,show_id,relative_path,position,watched_at,resume_pos,updated_at,dirty) VALUES(?1,?2,?3,?4,NULL,NULL,?5,0)",
                    params![Uuid::new_v4().to_string(), show_id, rel, first + i as i64, now],
                )?;
            }
            tx.commit()?;
            Ok(new.len())
        })
    }

    /// Bring a show's episodes in line with a scan: new files are added and
    /// every file takes its scanned position. Episodes in extras folders
    /// ([`crate::scan::is_extra`]) are removed with their round entries, so a
    /// show added before the scan skipped them stops playing them.
    pub fn rescan_episodes(&self, show_id: &str, sorted_rels: &[String]) -> DbResult<Vec<String>> {
        if let Some(answer) = self.ask("rescan_episodes", (show_id, sorted_rels)) {
            return answer;
        }
        if sorted_rels.is_empty() {
            return Ok(Vec::new());
        }
        let now = now();
        self.with_conn(|conn| {
            let tx = conn.transaction()?;

            let existing: HashSet<String> = {
                let mut stmt = tx.prepare("SELECT relative_path FROM episodes WHERE show_id=?1")?;
                stmt.query_map(params![show_id], |r| r.get(0))?
                    .collect::<DbResult<_>>()?
            };

            let mut added_ids = Vec::new();

            for (i, rel) in sorted_rels.iter().enumerate() {
                if !existing.contains(rel) {
                    let new_id = Uuid::new_v4().to_string();
                    tx.execute(
                        "INSERT INTO episodes(id,show_id,relative_path,position,watched_at,resume_pos,updated_at,dirty) VALUES(?1,?2,?3,?4,NULL,NULL,?5,0)",
                        params![new_id, show_id, rel, i as i64, now],
                    )?;
                    added_ids.push(new_id);
                } else {
                    tx.execute(
                        "UPDATE episodes SET position=?1, updated_at=?2, dirty=0 WHERE show_id=?3 AND relative_path=?4",
                        params![i as i64, now, show_id, rel],
                    )?;
                }
            }

            let extras: Vec<String> = {
                let mut stmt =
                    tx.prepare("SELECT id, relative_path FROM episodes WHERE show_id=?1")?;
                stmt.query_map(params![show_id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?
                .collect::<DbResult<Vec<_>>>()?
                .into_iter()
                .filter(|(_, rel)| crate::scan::is_extra(rel))
                .map(|(id, _)| id)
                .collect()
            };
            for id in &extras {
                tx.execute("DELETE FROM round_queue WHERE episode_id=?1", params![id])?;
                tx.execute("DELETE FROM episodes WHERE id=?1", params![id])?;
            }

            tx.commit()?;
            Ok(added_ids)
        })
    }

    pub fn mark_episodes_watched(&self, show_id: &str, episode_ids: &[String]) -> DbResult<()> {
        if let Some(answer) = self.ask("mark_episodes_watched", (show_id, episode_ids)) {
            return answer;
        }
        if episode_ids.is_empty() {
            return Ok(());
        }
        let now = now();
        self.with_conn(|conn| {
            let tx = conn.transaction()?;
            for eid in episode_ids {
                // Retrieve relative_path to insert into watch_history
                let rel: Option<String> = tx
                    .query_row(
                        "SELECT relative_path FROM episodes WHERE id=?1",
                        params![eid],
                        |r| r.get(0),
                    )
                    .optional()?;
                let Some(rel) = rel.filter(|rel| !rel.is_empty()) else {
                    continue;
                };

                tx.execute(
                    "UPDATE episodes SET watched_at=?1, updated_at=?2, dirty=0 WHERE id=?3",
                    params![now, now, eid],
                )?;
                tx.execute(
                    "INSERT INTO watch_history(id,show_id,episode_id,relative_path,played_at,dirty) VALUES(?1,?2,?3,?4,?5,0)",
                    params![Uuid::new_v4().to_string(), show_id, eid, rel, now],
                )?;
            }
            tx.commit()
        })
    }

    /// Relative paths already known for a show — for diffing a rescan.
    pub fn episode_paths(&self, show_id: &str) -> DbResult<HashSet<String>> {
        if let Some(answer) = self.ask("episode_paths", (show_id,)) {
            return answer;
        }
        self.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT relative_path FROM episodes WHERE show_id=?1")?;
            stmt.query_map(params![show_id], |r| r.get::<_, String>(0))?
                .collect()
        })
    }

    pub fn get_round_queue(&self) -> DbResult<Vec<RoundQueueRow>> {
        if let Some(answer) = self.ask("get_round_queue", ()) {
            return answer;
        }
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT episode_id, show_id, play_order, state, playlist, updated_at, dirty FROM round_queue ORDER BY play_order",
            )?;
            stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i32>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, i32>(6)?,
                ))
            })?
            .collect()
        })
    }

    /// Replace `playlist`'s round with `entries` (episode, show, play order,
    /// state). Other playlists keep their rounds, except entries for a show that
    /// has since moved to another playlist or left the library: those go too.
    pub fn save_round_queue(
        &self,
        playlist: &str,
        entries: &[(String, String, i32, String)],
        updated_at: &str,
    ) -> DbResult<()> {
        if let Some(answer) = self.ask("save_round_queue", (playlist, entries, updated_at)) {
            return answer;
        }
        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "DELETE FROM round_queue WHERE playlist=?1 OR NOT EXISTS \
                 (SELECT 1 FROM shows s WHERE s.id=round_queue.show_id AND s.playlist=round_queue.playlist)",
                params![playlist],
            )?;
            for entry in entries {
                tx.execute(
                    "INSERT INTO round_queue (episode_id, show_id, play_order, state, playlist, updated_at, dirty) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0)",
                    params![entry.0, entry.1, entry.2, entry.3, playlist, updated_at],
                )?;
            }
            tx.execute(
                "INSERT INTO meta(key, value) VALUES(?1, ?2) \
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![format!("queue_updated:{playlist}"), updated_at],
            )?;
            tx.commit()
        })
    }

    pub fn update_round_entry_state(
        &self,
        episode_id: &str,
        state: &str,
        playlist: &str,
    ) -> DbResult<()> {
        if let Some(answer) = self.ask("update_round_entry_state", (episode_id, state, playlist)) {
            return answer;
        }
        let now = now();
        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "UPDATE round_queue SET state=?1, updated_at=?2, dirty=0 WHERE episode_id=?3",
                params![state, now, episode_id],
            )?;
            tx.execute(
                "UPDATE round_queue SET updated_at=?1, dirty=0 WHERE playlist=?2",
                params![now, playlist],
            )?;
            tx.commit()
        })
    }

    /// Make `episode_id` the one `playing` entry (M3): the entry it replaces in
    /// `playlist` returns to `watched` or `pending` by its episode's watched
    /// status, in the same transaction.
    pub fn set_round_playing(&self, episode_id: &str, playlist: &str) -> DbResult<()> {
        if let Some(answer) = self.ask("set_round_playing", (episode_id, playlist)) {
            return answer;
        }
        let now = now();
        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            mark_playing(&tx, episode_id, playlist, &now)?;
            tx.commit()
        })
    }

    /// Record where this computer is, as one fact: `episode_id` is the
    /// `playing` entry of `playlist` (M3) and `pos` its resume position, in
    /// one transaction, so the two never disagree in the database. Writes only
    /// what differs, and leaves the marker alone when the episode has no entry
    /// in that playlist's round.
    pub fn save_place(&self, episode_id: &str, playlist: &str, pos: f64) -> DbResult<()> {
        if let Some(answer) = self.ask("save_place", (episode_id, playlist, pos)) {
            return answer;
        }
        let now = now();
        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let state: Option<String> = tx
                .query_row(
                    "SELECT state FROM round_queue WHERE episode_id=?1 AND playlist=?2",
                    params![episode_id, playlist],
                    |r| r.get(0),
                )
                .optional()?;
            if state.is_some_and(|s| s != "playing") {
                mark_playing(&tx, episode_id, playlist, &now)?;
            }
            write_resume(&tx, episode_id, Some(pos), &now)?;
            tx.commit()
        })
    }

    // ── dashboard payloads ───────────────────────────────────────────────
    /// Active shows for the dashboard sidebar (no episodes).
    pub fn overlay_shows(&self, playlist: &str) -> DbResult<Vec<Value>> {
        Ok(self
            .active_shows(playlist)?
            .into_iter()
            .map(|s| {
                json!({
                    "id": s.id, "playlist": s.playlist, "name": s.name,
                    "root_path": s.root_path, "date_added": s.date_added.unwrap_or_default(),
                    "removed_at": s.removed_at,
                })
            })
            .collect())
    }

    /// Watch-history rows for a show, oldest first.
    pub fn show_history(&self, show_id: &str) -> DbResult<Vec<Value>> {
        if let Some(answer) = self.ask("show_history", (show_id,)) {
            return answer;
        }
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT episode_id, relative_path, played_at FROM watch_history WHERE show_id=?1 ORDER BY played_at",
            )?;
            stmt.query_map(params![show_id], |r| {
                Ok(json!({
                    "episode_id": r.get::<_, String>(0)?,
                    "relative_path": r.get::<_, Option<String>>(1)?,
                    "played_at": r.get::<_, String>(2)?,
                }))
            })?
            .collect()
        })
    }

    /// The "just finished" payload for a tombstoned show — name, date added, and
    /// last play time — for the overlay reveal.
    pub fn reveal(&self, show_id: &str) -> DbResult<Value> {
        if let Some(answer) = self.ask("reveal", (show_id,)) {
            return answer;
        }
        self.with_conn(|conn| {
            let s: Option<(String, Option<String>)> = conn
                .query_row(
                    "SELECT name, date_added FROM shows WHERE id=?1",
                    params![show_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let last: Option<String> = conn
                .query_row(
                    "SELECT MAX(played_at) FROM watch_history WHERE show_id=?1",
                    params![show_id],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten();
            let (name, date_added) = s.unwrap_or_default();
            Ok(json!({
                "id": show_id,
                "name": name,
                "date_added": date_added.unwrap_or_default(),
                "last_played_at": last.unwrap_or_default(),
            }))
        })
    }

    /// Library + watch stats for the dashboard: totals, per-show progress,
    /// recent activity, and per-day heatmap.
    pub fn stats(&self, playlist: &str) -> DbResult<Value> {
        if let Some(answer) = self.ask("stats", (playlist,)) {
            return answer;
        }
        self.with_conn(|conn| {
            let mut stmt =
                conn.prepare("SELECT id, name, playlist, removed_at FROM shows WHERE playlist=?1")?;
            let shows: Vec<(String, String, String, Option<String>)> = stmt
                .query_map(params![playlist], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })?
                .collect::<DbResult<_>>()?;

            let mut name_by: HashMap<String, String> = HashMap::new();
            let mut per: Vec<PerShow> = Vec::new();
            let (mut ep_total, mut ep_watched, mut finished) = (0i64, 0i64, 0i64);
            for (id, name, playlist, removed_at) in &shows {
                name_by.insert(id.clone(), name.clone());
                let (total, w): (i64, i64) = conn.query_row(
                    "SELECT COUNT(*), COALESCE(SUM(CASE WHEN watched_at IS NOT NULL THEN 1 ELSE 0 END),0) FROM episodes WHERE show_id=?1",
                    params![id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                ep_total += total;
                ep_watched += w;
                if removed_at.is_some() {
                    finished += 1;
                }
                per.push(PerShow {
                    name: name.clone(),
                    playlist: playlist.clone(),
                    watched: w,
                    total,
                    removed: removed_at.is_some(),
                });
            }

            // Recent + heatmap come from episodes.watched_at (pulled in /library), so
            // they reflect the FULL history, not just this client's local rows.
            let mut stmt = conn.prepare(
                "SELECT e.show_id, e.relative_path, e.watched_at FROM episodes e \
                 JOIN shows s ON e.show_id = s.id \
                 WHERE e.watched_at IS NOT NULL AND s.playlist=?1 \
                 ORDER BY e.watched_at DESC LIMIT 25",
            )?;
            let recent: Vec<Value> = stmt
                .query_map(params![playlist], |r| {
                    let sid: String = r.get(0)?;
                    let rp: String = r.get(1)?;
                    let wa: String = r.get(2)?;
                    Ok(json!({
                        "show": name_by.get(&sid).cloned().unwrap_or_else(|| "?".into()),
                        "relative_path": rp, "played_at": wa,
                    }))
                })?
                .collect::<DbResult<_>>()?;

            let cutoff = (chrono::Utc::now() - chrono::Duration::days(140)).to_rfc3339();
            let mut stmt = conn.prepare(
                "SELECT substr(e.watched_at,1,10) d, COUNT(*) c FROM episodes e \
                 JOIN shows s ON e.show_id = s.id \
                 WHERE e.watched_at IS NOT NULL AND s.playlist=?1 AND e.watched_at >= ?2 \
                 GROUP BY d",
            )?;
            let mut by_day = serde_json::Map::new();
            for row in stmt.query_map(params![playlist, cutoff], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })? {
                let row = row?;
                by_day.insert(row.0, json!(row.1));
            }

            per.sort_by(|a, b| {
                b.ratio()
                    .partial_cmp(&a.ratio())
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            let active = shows.iter().filter(|s| s.3.is_none()).count();
            Ok(json!({
                "total_shows": shows.len(),
                "active_shows": active,
                "finished_shows": finished,
                "episodes_total": ep_total,
                "episodes_watched": ep_watched,
                "per_show": per.iter().map(PerShow::to_json).collect::<Vec<_>>(),
                "recent": recent,
                "by_day": Value::Object(by_day),
            }))
        })
    }
}
/// Make `episode_id` the one `playing` entry of `playlist` (M3), returning
/// the entry it replaces to `watched` or `pending`.
fn mark_playing(
    tx: &rusqlite::Transaction<'_>,
    episode_id: &str,
    playlist: &str,
    now: &str,
) -> DbResult<()> {
    tx.execute(
        &format!(
            "UPDATE round_queue SET state={DEMOTED_STATE}, updated_at=?1, dirty=0 \
             WHERE state='playing' AND episode_id<>?2 AND playlist=?3"
        ),
        params![now, episode_id, playlist],
    )?;
    tx.execute(
        "UPDATE round_queue SET state='playing', updated_at=?1, dirty=0 WHERE episode_id=?2",
        params![now, episode_id],
    )?;
    tx.execute(
        "UPDATE round_queue SET updated_at=?1, dirty=0 WHERE playlist=?2",
        params![now, playlist],
    )?;
    Ok(())
}

/// Drop the oldest-landed leaves past `max_rows`. Rows are only ever appended
/// and pruned from the oldest end, so their rowids run without gaps and the
/// count is the span from the first to the last, read from the rowid index.
fn prune_leaves(tx: &rusqlite::Transaction<'_>, max_rows: i64) -> DbResult<()> {
    let (first, last): (Option<i64>, Option<i64>) = tx.query_row(
        "SELECT MIN(rowid), MAX(rowid) FROM playback_leaves",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let (Some(first), Some(last)) = (first, last) else {
        return Ok(());
    };
    if last - first < max_rows {
        return Ok(());
    }
    tx.execute(
        "INSERT INTO meta(key, value) VALUES('playback_leaves_pruning', '1')",
        [],
    )?;
    let pruned = tx.execute(
        "DELETE FROM playback_leaves WHERE rowid <= ?1",
        params![last - max_rows],
    )?;
    tx.execute("DELETE FROM meta WHERE key='playback_leaves_pruning'", [])?;
    log::info!("playback_leaves over its cap of {max_rows} rows: pruned the oldest {pruned}");
    Ok(())
}

/// Set an episode's resume position, writing nothing when it already holds
/// that position, so an unchanged place doesn't bump the shared revision.
fn write_resume(conn: &Connection, episode_id: &str, pos: Option<f64>, now: &str) -> DbResult<()> {
    let current = conn
        .query_row(
            "SELECT resume_pos FROM episodes WHERE id=?1",
            params![episode_id],
            |r| r.get::<_, Option<f64>>(0),
        )
        .optional()?
        .flatten();
    if !resume_pos_matches(current, pos) {
        conn.execute(
            "UPDATE episodes SET resume_pos=?1, updated_at=?2, dirty=0 WHERE id=?3",
            params![pos, now, episode_id],
        )?;
    }
    Ok(())
}

fn resume_pos_matches(a: Option<f64>, b: Option<f64>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => (a - b).abs() < 0.5,
        (None, None) => true,
        _ => false,
    }
}

struct PerShow {
    name: String,
    playlist: String,
    watched: i64,
    total: i64,
    removed: bool,
}

impl PerShow {
    fn ratio(&self) -> f64 {
        if self.total > 0 {
            self.watched as f64 / self.total as f64
        } else {
            0.0
        }
    }
    fn to_json(&self) -> Value {
        json!({
            "name": self.name, "playlist": self.playlist,
            "watched": self.watched, "total": self.total, "removed": self.removed,
        })
    }
}

fn load_shows(conn: &Connection, ids: &[String]) -> DbResult<Vec<Show>> {
    let mut shows = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(show) = load_show(conn, id)? {
            shows.push(show);
        }
    }
    Ok(shows)
}

/// id, playlist, name, root_path, date_added, removed_at.
type ShowRow = (
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
);

fn load_show(conn: &Connection, show_id: &str) -> DbResult<Option<Show>> {
    let base: Option<ShowRow> = conn
        .query_row(
            "SELECT id,playlist,name,root_path,date_added,removed_at FROM shows WHERE id=?1",
            params![show_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()?;
    let Some((id, playlist, name, root_path, date_added, removed_at)) = base else {
        return Ok(None);
    };
    let mut stmt = conn.prepare(
        "SELECT id,relative_path,position,watched_at,resume_pos FROM episodes WHERE show_id=?1 ORDER BY position",
    )?;
    let episodes = stmt
        .query_map(params![id], |r| {
            Ok(Episode {
                id: r.get(0)?,
                relative_path: r.get(1)?,
                position: r.get(2)?,
                watched_at: r.get(3)?,
                resume_pos: r.get(4)?,
            })
        })?
        .collect::<DbResult<_>>()?;
    let kept_when_finished = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM shows_kept_when_finished WHERE show_id=?1)",
        params![id],
        |r| r.get(0),
    )?;
    Ok(Some(Show {
        id,
        playlist,
        name,
        root_path,
        episodes,
        removed_at,
        date_added,
        kept_when_finished,
    }))
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{first_unwatched, next_round};
    use std::collections::BTreeSet;

    const T0: &str = "2026-01-01T00:00:00Z";

    fn lep(id: &str, rel: &str, pos: i64) -> Episode {
        Episode {
            id: id.into(),
            relative_path: rel.into(),
            position: pos,
            watched_at: None,
            resume_pos: None,
        }
    }

    fn seed(r: &Replica) {
        r.seed_test_shows(&[
            Show {
                id: "s1".into(),
                playlist: "nelson".into(),
                name: "S1".into(),
                root_path: "D:\\A".into(),
                episodes: vec![lep("a", "a.mkv", 0), lep("b", "b.mkv", 1)],
                removed_at: None,
                date_added: None,
                kept_when_finished: false,
            },
            Show {
                id: "s2".into(),
                playlist: "nelson".into(),
                name: "S2".into(),
                root_path: "D:\\B".into(),
                episodes: vec![lep("c", "c.mkv", 0)],
                removed_at: None,
                date_added: None,
                kept_when_finished: false,
            },
        ]);
    }

    fn ids(shows: &[Show]) -> BTreeSet<&str> {
        shows.iter().map(|s| s.id.as_str()).collect()
    }

    #[test]
    fn separate_apps_observe_shared_commits_and_last_write_wins() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shows.db");
        let path = path.to_string_lossy();
        let first = Replica::new(&path);
        let second = Replica::new(&path);
        let show_id = first
            .create_show("nelson", "original", r"S:\Shows\Original", &[])
            .unwrap();
        let after_create = second.revision().unwrap();

        assert_eq!(second.show(&show_id).unwrap().unwrap().name, "original");
        second
            .update_show(&show_id, Some("second app"), None, None)
            .unwrap();
        assert_eq!(first.show(&show_id).unwrap().unwrap().name, "second app");
        assert!(first.revision().unwrap() > after_create);

        first
            .update_show(&show_id, Some("first app last"), None, None)
            .unwrap();
        assert_eq!(
            second.show(&show_id).unwrap().unwrap().name,
            "first app last"
        );
    }

    #[test]
    fn seed_and_next_round() {
        let r = Replica::new(":memory:");
        seed(&r);
        let shows = r.active_shows("nelson").unwrap();
        assert_eq!(ids(&shows), ["s1", "s2"].into_iter().collect());
        let rnd = next_round(&shows);
        let rids: BTreeSet<&str> = rnd.iter().map(|o| o.show_id.as_str()).collect();
        assert_eq!(rids, ["s1", "s2"].into_iter().collect());
        assert_eq!(
            rnd.iter().find(|o| o.show_id == "s1").unwrap().episode_id,
            "a"
        );
    }

    #[test]
    fn advance_persists_and_advances_pick() {
        let r = Replica::new(":memory:");
        seed(&r);
        let (n, removed) = r.advance(&[("s1".into(), "a".into())]).unwrap();
        assert_eq!(n, 1);
        assert!(removed.is_empty());
        let s1 = r.show("s1").unwrap().unwrap();
        assert!(
            s1.episodes
                .iter()
                .find(|e| e.id == "a")
                .unwrap()
                .watched_at
                .is_some()
        );
        let nr = next_round(&r.active_shows("nelson").unwrap());
        assert_eq!(
            nr.iter().find(|o| o.show_id == "s1").unwrap().episode_id,
            "b"
        );
    }

    #[test]
    fn advance_episodes_finds_each_show_and_skips_the_watched() {
        let r = Replica::new(":memory:");
        seed(&r);
        let ids: Vec<String> = ["a", "c", "nope"].iter().map(|s| s.to_string()).collect();
        let (n, unknown) = r.advance_episodes(&ids).unwrap();
        assert_eq!(n, 2);
        assert_eq!(unknown, ["nope"]);
        let s1 = r.show("s1").unwrap().unwrap();
        assert!(
            s1.episodes
                .iter()
                .find(|e| e.id == "a")
                .unwrap()
                .watched_at
                .is_some()
        );
        assert!(r.show("s2").unwrap().unwrap().removed_at.is_some());
        let (again, _) = r.advance_episodes(&ids[..1]).unwrap();
        assert_eq!(again, 0);
    }

    #[test]
    fn advance_tombstones_drained_show() {
        let r = Replica::new(":memory:");
        seed(&r);
        let (n, removed) = r.advance(&[("s2".into(), "c".into())]).unwrap();
        assert_eq!(n, 1);
        assert_eq!(removed, ["s2"]);
        assert!(r.show("s2").unwrap().unwrap().removed_at.is_some());
        assert_eq!(
            ids(&r.active_shows("nelson").unwrap()),
            ["s1"].into_iter().collect()
        );
    }

    #[test]
    fn defer_persists_position_and_changes_pick() {
        let r = Replica::new(":memory:");
        seed(&r);
        assert!(r.defer("s1", "a").unwrap());
        let s1 = r.show("s1").unwrap().unwrap();
        assert_eq!(
            s1.episodes.iter().find(|e| e.id == "a").unwrap().position,
            2
        );
        assert_eq!(first_unwatched(&s1.episodes).unwrap().id, "b");
        r.advance(&[("s1".into(), "b".into())]).unwrap();
        assert!(!r.defer("s1", "b").unwrap()); // now watched -> no-op
    }

    #[test]
    fn set_resume_persists() {
        let r = Replica::new(":memory:");
        seed(&r);
        r.set_resume("a", Some(123.5)).unwrap();
        assert_eq!(r.resume_pos("a").unwrap(), Some(123.5));
    }

    #[test]
    fn track_choices_carry_through_their_show_only() {
        let r = Replica::new(":memory:");
        let shows = [("s1", ["a", "b", "c"]), ("s2", ["x", "y", "z"])].map(|(id, eps)| Show {
            id: id.into(),
            playlist: "nelson".into(),
            name: id.into(),
            root_path: format!("D:\\{id}"),
            episodes: eps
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
        });
        r.seed_test_shows(&shows);
        r.set_subtitle_track("a", "no").unwrap();
        r.set_audio_track("a", "2").unwrap();

        let a = r.playback_preferences("a").unwrap();
        assert_eq!(a.subtitle_track.as_deref(), Some("no"));
        assert_eq!(a.audio_track.as_deref(), Some("2"));
        assert_eq!(
            r.playback_preferences("b").unwrap(),
            EpisodePlaybackPreferences {
                subtitle_track: Some("no".into()),
                audio_track: Some("2".into()),
            }
        );
        assert_eq!(
            r.playback_preferences("x").unwrap(),
            EpisodePlaybackPreferences::default(),
            "another show keeps its own default"
        );

        // The latest choice is the show's; an episode's own still wins there.
        std::thread::sleep(std::time::Duration::from_millis(5));
        r.set_subtitle_track("b", "3").unwrap();
        let sub = |ep: &str| r.playback_preferences(ep).unwrap().subtitle_track;
        assert_eq!(sub("c").as_deref(), Some("3"));
        assert_eq!(sub("a").as_deref(), Some("no"));
        let audio = |ep: &str| r.playback_preferences(ep).unwrap().audio_track;
        assert_eq!(audio("c").as_deref(), Some("2"), "b chose only subtitles");
        std::thread::sleep(std::time::Duration::from_millis(5));
        r.set_audio_track("b", "1").unwrap();
        assert_eq!(audio("c").as_deref(), Some("1"));
        assert_eq!(audio("a").as_deref(), Some("2"));
    }

    #[test]
    fn set_resume_within_tolerance_does_not_write() {
        let r = Replica::new(":memory:");
        seed(&r);
        r.set_resume("a", Some(123.5)).unwrap();
        let revision = r.revision().unwrap();

        r.set_resume("a", Some(123.6)).unwrap();

        assert_eq!(r.revision().unwrap(), revision);
    }

    #[test]
    fn advance_clears_resume_pos() {
        // A finished episode has no meaningful resume point; clearing it means
        // stepping back to it ('previous') replays from the start, not the end.
        let r = Replica::new(":memory:");
        seed(&r);
        r.set_resume("a", Some(123.5)).unwrap();
        r.advance(&[("s1".into(), "a".into())]).unwrap();
        assert_eq!(r.resume_pos("a").unwrap(), None);
    }

    #[test]
    fn a_skip_keeps_its_spot_as_the_resume_position() {
        let r = Replica::new(":memory:");
        seed(&r);
        r.set_resume("a", Some(500.0)).unwrap();
        let pairs = [("s1".to_string(), "a".to_string())];

        let (n, _) = r.advance_at(&pairs, &now(), Some(612.0)).unwrap();
        assert_eq!(n, 1);
        assert_eq!(r.resume_pos("a").unwrap(), Some(612.0));

        // Skipped again partway through a rewatch: still watched once, and
        // the newer spot is kept.
        let (again, _) = r.advance_at(&pairs, &now(), Some(840.0)).unwrap();
        assert_eq!(again, 0);
        assert_eq!(r.resume_pos("a").unwrap(), Some(840.0));
        assert_eq!(r.show_history("s1").unwrap().len(), 1);

        // A rewatch that plays to its end is a no-op (I3).
        r.advance_at(&pairs, &now(), None).unwrap();
        assert_eq!(r.resume_pos("a").unwrap(), Some(840.0));
    }

    #[test]
    fn create_show_is_in_round() {
        let r = Replica::new(":memory:");
        let sid = r
            .create_show(
                "nelson",
                "New",
                "D:\\New",
                &["e1.mkv".into(), "e2.mkv".into()],
            )
            .unwrap();
        assert!(!sid.is_empty());
        let me = r
            .active_shows("nelson")
            .unwrap()
            .into_iter()
            .find(|s| s.id == sid)
            .unwrap();
        assert_eq!(me.episodes.len(), 2);
    }

    #[test]
    fn remove_show_tombstones() {
        let r = Replica::new(":memory:");
        let sid = r
            .create_show("nelson", "X", "D:\\X", &["a.mkv".into()])
            .unwrap();
        assert!(r.remove_show(&sid).unwrap());
        assert!(
            r.active_shows("nelson")
                .unwrap()
                .iter()
                .all(|s| s.id != sid)
        );
    }

    #[test]
    fn remove_show_preserves_queued_round_entry() {
        let r = Replica::new(":memory:");
        let sid = r
            .create_show("nelson", "X", "D:\\X", &["a.mkv".into()])
            .unwrap();
        let show = r.show(&sid).unwrap().unwrap();
        let eid = show.episodes[0].id.clone();
        r.save_round_queue("nelson", &[(eid, sid.clone(), 0, "pending".into())], T0)
            .unwrap();

        assert!(r.remove_show(&sid).unwrap());
        assert!(
            r.get_round_queue()
                .unwrap()
                .iter()
                .any(|(_, show_id, ..)| show_id == &sid)
        );
    }

    #[test]
    fn rescan_episodes_appends_positions() {
        let r = Replica::new(":memory:");
        let sid = r
            .create_show("nelson", "X", "D:\\X", &["a.mkv".into(), "b.mkv".into()])
            .unwrap();
        assert_eq!(
            r.rescan_episodes(&sid, &["a.mkv".into(), "b.mkv".into(), "c.mkv".into()])
                .unwrap()
                .len(),
            1
        );
        let c = r
            .show(&sid)
            .unwrap()
            .unwrap()
            .episodes
            .into_iter()
            .find(|e| e.relative_path == "c.mkv")
            .unwrap();
        assert_eq!(c.position, 2); // continues after a(0), b(1)
    }

    #[test]
    fn rescan_removes_episodes_in_extras_folders_and_their_round_entries() {
        let r = Replica::new(":memory:");
        let eps = [
            "S01\\Featurettes\\Clip.mkv".to_string(),
            "S01\\S01E01.mkv".to_string(),
        ];
        let sid = r.create_show("nelson", "X", "D:\\X", &eps).unwrap();
        let clip = r.show(&sid).unwrap().unwrap().episodes[0].id.clone();
        r.save_round_queue("nelson", &[(clip, sid.clone(), 0, "pending".into())], T0)
            .unwrap();

        r.rescan_episodes(&sid, &["S01\\S01E01.mkv".to_string()])
            .unwrap();

        let left = r.show(&sid).unwrap().unwrap().episodes;
        assert_eq!(left.len(), 1);
        assert_eq!(
            (left[0].relative_path.as_str(), left[0].position),
            ("S01\\S01E01.mkv", 0)
        );
        assert!(r.get_round_queue().unwrap().is_empty());
    }

    #[test]
    fn episode_paths_and_update_show() {
        let r = Replica::new(":memory:");
        let sid = r
            .create_show("nelson", "X", "D:\\X", &["a.mkv".into(), "b.mkv".into()])
            .unwrap();
        assert_eq!(
            r.episode_paths(&sid).unwrap(),
            ["a.mkv".to_string(), "b.mkv".to_string()]
                .into_iter()
                .collect()
        );
        assert!(
            r.update_show(&sid, Some("Y"), None, Some("couple"))
                .unwrap()
        );
        let s = r.show(&sid).unwrap().unwrap();
        assert_eq!(s.name, "Y");
        assert_eq!(s.playlist, "couple");
    }

    #[test]
    fn stats_counts_progress_and_finished() {
        let r = Replica::new(":memory:");
        let a = r
            .create_show("nelson", "A", "D:\\A", &["a1.mkv".into(), "a2.mkv".into()])
            .unwrap();
        let b = r
            .create_show("nelson", "B", "D:\\B", &["b1.mkv".into()])
            .unwrap();
        let a0 = r.show(&a).unwrap().unwrap().episodes[0].id.clone();
        let b0 = r.show(&b).unwrap().unwrap().episodes[0].id.clone();
        r.advance(&[(a, a0), (b, b0)]).unwrap(); // b drains -> finished
        let s = r.stats("nelson").unwrap();
        assert_eq!(s["total_shows"], 2);
        assert_eq!(s["episodes_total"], 3);
        assert_eq!(s["episodes_watched"], 2);
        assert_eq!(s["finished_shows"], 1);
        assert_eq!(s["recent"].as_array().unwrap().len(), 2);
        let per = s["per_show"].as_array().unwrap();
        let pa = per.iter().find(|p| p["name"] == "A").unwrap();
        assert_eq!(pa["watched"], 1);
        assert_eq!(pa["total"], 2);
        let pb = per.iter().find(|p| p["name"] == "B").unwrap();
        assert_eq!(pb["removed"], true);
    }

    fn queue_states(r: &Replica) -> Vec<(String, String)> {
        r.get_round_queue()
            .unwrap()
            .into_iter()
            .map(|(episode_id, _, _, state, ..)| (episode_id, state))
            .collect()
    }

    fn queue(r: &Replica, states: &[(&str, &str, &str)]) {
        let entries: Vec<_> = states
            .iter()
            .enumerate()
            .map(|(i, (ep, show, state))| {
                (
                    ep.to_string(),
                    show.to_string(),
                    i as i32,
                    state.to_string(),
                )
            })
            .collect();
        r.save_round_queue("nelson", &entries, T0).unwrap();
    }

    #[test]
    fn saving_a_round_keeps_other_playlists_rounds() {
        let r = Replica::new(":memory:");
        let a = r
            .create_show("background", "A", "D:\\A", &["a1.mkv".into()])
            .unwrap();
        let b = r
            .create_show("interesting", "B", "D:\\B", &["b1.mkv".into()])
            .unwrap();
        let ep = |sid: &str| r.show(sid).unwrap().unwrap().episodes[0].id.clone();
        let (a1, b1) = (ep(&a), ep(&b));
        r.save_round_queue(
            "background",
            &[(a1.clone(), a.clone(), 0, "playing".into())],
            T0,
        )
        .unwrap();
        r.save_round_queue(
            "interesting",
            &[(b1.clone(), b.clone(), 0, "pending".into())],
            T0,
        )
        .unwrap();
        assert_eq!(
            queue_states(&r),
            vec![
                (a1.clone(), "playing".into()),
                (b1.clone(), "pending".into())
            ]
        );

        // A show moved to another playlist leaves its old playlist's round when
        // any round is next saved.
        r.update_show(&b, None, None, Some("background")).unwrap();
        r.save_round_queue(
            "background",
            &[(a1.clone(), a.clone(), 0, "pending".into())],
            T0,
        )
        .unwrap();
        assert_eq!(queue_states(&r), vec![(a1, "pending".into())]);
    }

    #[test]
    fn playlists_lists_those_with_active_shows() {
        let r = Replica::new(":memory:");
        r.create_show("interesting", "B", "D:\\B", &["b.mkv".into()])
            .unwrap();
        r.create_show("background", "A", "D:\\A", &["a.mkv".into()])
            .unwrap();
        let gone = r
            .create_show("finished", "C", "D:\\C", &["c.mkv".into()])
            .unwrap();
        r.remove_show(&gone).unwrap();
        assert_eq!(r.playlists().unwrap(), ["background", "interesting"]);
    }

    #[test]
    fn set_round_playing_keeps_one_playing_and_restores_watched() {
        let r = Replica::new(":memory:");
        seed(&r);
        queue(&r, &[("a", "s1", "pending"), ("c", "s2", "pending")]);
        r.set_round_playing("a", "nelson").unwrap();
        r.advance(&[("s1".into(), "a".into())]).unwrap();
        // Revisit the finished episode, then move on.
        r.set_round_playing("a", "nelson").unwrap();
        r.set_round_playing("c", "nelson").unwrap();

        assert_eq!(
            queue_states(&r),
            vec![
                ("a".into(), "watched".into()),
                ("c".into(), "playing".into())
            ]
        );
    }

    #[test]
    fn second_playing_entry_is_rejected() {
        let r = Replica::new(":memory:");
        seed(&r);
        queue(&r, &[("a", "s1", "playing"), ("c", "s2", "pending")]);

        assert!(
            r.with_conn(|conn| {
                conn.execute(
                    "UPDATE round_queue SET state='playing' WHERE episode_id='c'",
                    [],
                )
            })
            .is_err()
        );
    }

    fn io_failure() -> DbError {
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_IOERR),
            Some("disk I/O error".into()),
        )
    }

    fn on_disk(dir: &tempfile::TempDir) -> (Replica, std::path::PathBuf) {
        let path = dir.path().join("shows.db");
        let r = Replica::new(path.to_str().unwrap());
        seed(&r);
        (r, path)
    }

    #[test]
    fn a_dead_connection_is_replaced_and_the_call_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let (r, _) = on_disk(&dir);
        let mut calls = 0;

        let answer = r.with_conn(|conn| {
            calls += 1;
            if calls == 1 {
                return Err(io_failure());
            }
            conn.query_row("SELECT COUNT(*) FROM shows", [], |row| row.get::<_, i64>(0))
        });

        assert_eq!(calls, 2);
        assert_eq!(answer, Ok(2));
        assert!(r.is_reachable());
    }

    #[test]
    fn a_connection_that_stays_dead_makes_the_database_unreachable() {
        let dir = tempfile::tempdir().unwrap();
        let (r, _) = on_disk(&dir);

        let answer = r.with_conn(|_| Err::<(), _>(io_failure()));

        assert!(answer.is_err());
        assert!(!r.is_reachable());
        assert!(r.failure().unwrap().contains("disk I/O error"));
    }

    #[test]
    fn other_errors_keep_the_connection() {
        let dir = tempfile::tempdir().unwrap();
        let (r, _) = on_disk(&dir);
        let mut calls = 0;

        let answer = r.with_conn(|conn| {
            calls += 1;
            conn.execute("INSERT INTO shows(id) VALUES('broken')", [])
        });

        assert!(answer.is_err());
        assert_eq!(calls, 1);
        assert!(r.is_reachable());
    }

    #[test]
    fn reads_fail_while_unreachable_instead_of_looking_empty() {
        let dir = tempfile::tempdir().unwrap();
        let (r, _) = on_disk(&dir);
        r.drop_connection_for_test();

        assert!(r.active_shows("nelson").is_err());
        assert!(r.get_round_queue().is_err());
        assert!(r.show("s1").is_err());
        assert!(r.stats("nelson").is_err());
    }

    #[test]
    fn revision_reconnects_once_the_database_is_back() {
        let dir = tempfile::tempdir().unwrap();
        let (r, path) = on_disk(&dir);
        let revision = r.revision().unwrap();
        let moved = dir.path().join("away.db");
        r.drop_connection_for_test();
        std::fs::rename(&path, &moved).unwrap();

        assert!(r.revision().is_err(), "a missing database is never created");
        assert!(!path.exists());
        assert!(!r.is_reachable());

        std::fs::rename(&moved, &path).unwrap();
        assert_eq!(r.revision(), Ok(revision));
        assert!(r.is_reachable());
        assert_eq!(r.failure(), None);
        assert_eq!(r.show("s1").unwrap().unwrap().id, "s1");
    }

    #[test]
    fn a_database_unreachable_at_startup_gives_a_working_replica_later() {
        let dir = tempfile::tempdir().unwrap();
        let (seeded, path) = on_disk(&dir);
        let revision = seeded.revision().unwrap();
        drop(seeded);
        let moved = dir.path().join("away").join("shows.db");
        let early = Replica::connect(moved.to_str().unwrap());
        assert!(!early.is_reachable());
        assert!(early.failure().is_some());

        std::fs::create_dir(moved.parent().unwrap()).unwrap();
        std::fs::rename(&path, &moved).unwrap();
        assert_eq!(early.revision(), Ok(revision));
    }

    // ── playback leaves ──────────────────────────────────────────────
    fn leave(id: &str, episode_id: &str) -> PlaybackLeave {
        PlaybackLeave {
            id: id.into(),
            episode_id: episode_id.into(),
            show_id: "s1".into(),
            relative_path: format!("{episode_id}.mkv"),
            playlist: "nelson".into(),
            position: Some(612.5),
            duration: Some(1320.0),
            reason: LeaveReason::Skip,
            computer: "NELSONPC".into(),
            left_at: chrono::Utc::now().to_rfc3339(),
        }
    }

    fn leave_ids(r: &Replica) -> Vec<String> {
        r.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT id FROM playback_leaves ORDER BY rowid")?;
            stmt.query_map([], |row| row.get(0))?.collect()
        })
        .unwrap()
    }

    #[test]
    fn a_leave_lands_once_however_often_it_is_applied() {
        let r = Replica::new(":memory:");
        seed(&r);
        let left = leave("l1", "a");
        r.record_leave(&left).unwrap();
        r.record_leave(&left).unwrap();
        assert_eq!(r.leaves("a").unwrap(), [left]);
        assert!(r.leaves("b").unwrap().is_empty());
    }

    #[test]
    fn a_leave_is_never_updated_or_deleted_by_anything_else() {
        let r = Replica::new(":memory:");
        seed(&r);
        r.record_leave(&leave("l1", "a")).unwrap();
        let refused = |sql: &str| {
            let e = r
                .with_conn(|conn| conn.execute(sql, []).map(|_| ()))
                .unwrap_err();
            assert!(e.to_string().contains("append-only"), "{sql}: {e}");
        };
        refused("UPDATE playback_leaves SET position=0");
        refused("DELETE FROM playback_leaves");
        // Starting a show over, which clears its history, keeps its leaves.
        r.mark_show_unwatched("s1").unwrap();
        assert_eq!(leave_ids(&r), ["l1"]);
    }

    #[test]
    fn past_its_cap_the_oldest_leaves_go_first() {
        let r = Replica::new(":memory:");
        seed(&r);
        r.set_leave_cap_for_test(LeaveCap {
            max_rows: 5,
            check_every: 3,
        });
        for i in 1..=10 {
            r.record_leave(&leave(&format!("l{i:02}"), "a")).unwrap();
        }
        // Checked at the 3rd, 6th and 9th rows: the 9th left 5..=9, the 10th
        // came after.
        assert_eq!(leave_ids(&r), ["l05", "l06", "l07", "l08", "l09", "l10"]);
        // The prune's permission ended with it.
        let e = r
            .with_conn(|conn| conn.execute("DELETE FROM playback_leaves", []).map(|_| ()))
            .unwrap_err();
        assert!(e.to_string().contains("append-only"), "{e}");
    }

    #[test]
    fn a_leave_row_takes_no_more_than_the_cap_assumes() {
        // Realistic rows: UUIDs, a long file name, the stored time format.
        let r = Replica::new(":memory:");
        let rows = 5000;
        for _ in 0..rows {
            r.record_leave(&PlaybackLeave {
                id: Uuid::new_v4().to_string(),
                episode_id: Uuid::new_v4().to_string(),
                show_id: Uuid::new_v4().to_string(),
                relative_path: r"Season 05\Star Trek - Deep Space Nine - S05E14 - In the Cards [Bluray-1080p].mkv".into(),
                playlist: "background".into(),
                position: Some(1234.567),
                duration: Some(2652.48),
                reason: LeaveReason::PlaylistSwitch,
                computer: "UPSTAIRSPC".into(),
                left_at: chrono::Utc::now().to_rfc3339(),
            })
            .unwrap();
        }
        let bytes: i64 = r
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT SUM(pgsize) FROM dbstat WHERE name IN \
                     ('playback_leaves','idx_playback_leaves_episode','sqlite_autoindex_playback_leaves_1')",
                    [],
                    |row| row.get(0),
                )
            })
            .unwrap();
        let per_row = bytes / rows;
        println!("a playback_leaves row takes {per_row} bytes");
        assert!(per_row <= LEAVE_ROW_BYTES, "{per_row} bytes per row");
    }

    #[test]
    fn a_database_from_before_leaves_gains_the_table_and_keeps_its_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shows.db");
        {
            // The schema as it stood before this table, with a watched episode.
            let old = Connection::open(&path).unwrap();
            old.execute_batch(
                "CREATE TABLE shows (id TEXT PRIMARY KEY, playlist TEXT NOT NULL, name TEXT NOT NULL, \
                   root_path TEXT NOT NULL, date_added TEXT, removed_at TEXT, updated_at TEXT NOT NULL, \
                   dirty INTEGER NOT NULL DEFAULT 0);
                 CREATE TABLE episodes (id TEXT PRIMARY KEY, show_id TEXT NOT NULL, relative_path TEXT NOT NULL, \
                   position INTEGER NOT NULL, watched_at TEXT, resume_pos REAL, updated_at TEXT NOT NULL, \
                   dirty INTEGER NOT NULL DEFAULT 0);
                 CREATE TABLE watch_history (id TEXT PRIMARY KEY, show_id TEXT NOT NULL, episode_id TEXT NOT NULL, \
                   relative_path TEXT, played_at TEXT NOT NULL, dirty INTEGER NOT NULL DEFAULT 0);
                 CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);
                 INSERT INTO meta VALUES('revision', '41');
                 INSERT INTO shows VALUES('s1','nelson','S1','D:\\A',NULL,NULL,'2026-01-01T00:00:00Z',0);
                 INSERT INTO episodes VALUES('a','s1','a.mkv',0,'2026-01-02T00:00:00Z',NULL,'2026-01-02T00:00:00Z',0);
                 INSERT INTO episodes VALUES('b','s1','b.mkv',1,NULL,812.0,'2026-01-02T00:00:00Z',0);
                 INSERT INTO watch_history VALUES('h1','s1','a','a.mkv','2026-01-02T00:00:00Z',0);",
            )
            .unwrap();
        }

        let r = Replica::new(path.to_str().unwrap());

        assert_eq!(r.revision().unwrap(), 41);
        assert_eq!(r.resume_pos("b").unwrap(), Some(812.0));
        assert_eq!(r.show_history("s1").unwrap().len(), 1);
        r.record_leave(&leave("l1", "b")).unwrap();
        assert_eq!(r.leaves("b").unwrap().len(), 1);
        // Recording a leave is not a library change other computers refresh for.
        assert_eq!(r.revision().unwrap(), 41);
    }

    #[test]
    fn a_snapshot_opens_read_only_and_is_never_written() {
        let dir = tempfile::tempdir().unwrap();
        let (r, path) = on_disk(&dir);
        drop(r);
        let before = std::fs::read(&path).unwrap();

        let snapshot = Replica::open_read_only(path.to_str().unwrap()).unwrap();
        assert_eq!(ids(&snapshot.active_shows("nelson").unwrap()).len(), 2);
        assert!(snapshot.set_resume("a", Some(50.0)).is_err());

        drop(snapshot);
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn a_missing_or_foreign_snapshot_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.db");
        assert!(Replica::open_read_only(missing.to_str().unwrap()).is_err());
        assert!(!missing.exists(), "a snapshot is never created");

        let foreign = dir.path().join("foreign.db");
        Connection::open(&foreign)
            .unwrap()
            .execute_batch("CREATE TABLE other(x)")
            .unwrap();
        assert!(Replica::open_read_only(foreign.to_str().unwrap()).is_err());
    }

    #[test]
    fn a_stop_point_lands_only_on_an_unwatched_episode() {
        let r = Replica::new(":memory:");
        seed(&r);
        r.advance(&[("s1".into(), "a".into())]).unwrap();

        assert!(r.set_resume_if_unwatched("b", 300.0).unwrap());
        assert_eq!(r.resume_pos("b").unwrap(), Some(300.0));
        assert!(!r.set_resume_if_unwatched("a", 300.0).unwrap());
        assert_eq!(r.resume_pos("a").unwrap(), None);
        assert!(!r.set_resume_if_unwatched("nope", 300.0).unwrap());
    }
}
