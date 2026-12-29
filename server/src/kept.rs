//! Keeps the library in the cluster's Postgres (nelsong6/home-cluster, `k8s/postgres`).
//!
//! The library is worked on as it always was, by [`Replica`]'s SQL on an SQLite database, which now is in
//! memory. A turn at it takes Postgres's one lock, so that two copies of the service never work at the same
//! time, and reads the library anew when another copy changed it. At its end every row that changed is written
//! to Postgres in one transaction. Only what Postgres has taken is ever answered as done: when it didn't take
//! it, the library is read anew from there.
//!
//! Postgres's tables have SQLite's columns, and `pos`, SQLite's rowid, by which a row is known.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError};

use rusqlite::Connection;
use rusqlite::types::Value;
use shows_core::replica::{Keeper, Replica, SCHEMA};

use crate::db::{Db, DbError, P, params};

/// The steps that make Postgres's tables, each once and in order. A step only adds: while a new release
/// starts, the one before it still runs on these tables, and one that is taken back finds them so. A new
/// column may be null, since the release before doesn't write it.
const STEPS: [&str; 1] = ["
CREATE TABLE shows (
  pos        bigint PRIMARY KEY,
  id         text NOT NULL UNIQUE DEFERRABLE INITIALLY DEFERRED,
  playlist   text NOT NULL,
  name       text NOT NULL,
  root_path  text NOT NULL,
  date_added text,
  removed_at text,
  updated_at text NOT NULL,
  dirty      bigint NOT NULL
);
CREATE TABLE episodes (
  pos           bigint PRIMARY KEY,
  id            text NOT NULL UNIQUE DEFERRABLE INITIALLY DEFERRED,
  show_id       text NOT NULL,
  relative_path text NOT NULL,
  position      bigint NOT NULL,
  watched_at    text,
  resume_pos    double precision,
  updated_at    text NOT NULL,
  dirty         bigint NOT NULL
);
CREATE TABLE watch_history (
  pos           bigint PRIMARY KEY,
  id            text NOT NULL UNIQUE DEFERRABLE INITIALLY DEFERRED,
  show_id       text NOT NULL,
  episode_id    text NOT NULL,
  relative_path text,
  played_at     text NOT NULL,
  dirty         bigint NOT NULL
);
CREATE TABLE round_queue (
  pos        bigint PRIMARY KEY,
  episode_id text NOT NULL UNIQUE DEFERRABLE INITIALLY DEFERRED,
  show_id    text NOT NULL,
  play_order bigint NOT NULL,
  state      text NOT NULL,
  playlist   text NOT NULL,
  updated_at text NOT NULL,
  dirty      bigint NOT NULL
);
CREATE TABLE shows_kept_when_finished (
  pos     bigint PRIMARY KEY,
  show_id text NOT NULL UNIQUE DEFERRABLE INITIALLY DEFERRED
);
CREATE TABLE episode_playback_preferences (
  pos            bigint PRIMARY KEY,
  episode_id     text NOT NULL UNIQUE DEFERRABLE INITIALLY DEFERRED,
  subtitle_track text,
  audio_track    text,
  updated_at     text NOT NULL
);
CREATE TABLE playback_leaves (
  pos           bigint PRIMARY KEY,
  id            text NOT NULL UNIQUE DEFERRABLE INITIALLY DEFERRED,
  episode_id    text NOT NULL,
  show_id       text NOT NULL,
  relative_path text NOT NULL,
  playlist      text NOT NULL,
  position      double precision,
  duration      double precision,
  reason        text NOT NULL,
  computer      text NOT NULL,
  left_at       text NOT NULL
);
CREATE TABLE meta (
  pos   bigint PRIMARY KEY,
  key   text NOT NULL UNIQUE DEFERRABLE INITIALLY DEFERRED,
  value text
);
-- Which turn changed the library last.
CREATE TABLE turns (last bigint NOT NULL);
INSERT INTO turns VALUES (0);
"];

/// The library's tables. `meta` is read last: reading the others moves the revision it holds.
pub const TABLES: [&str; 8] = [
    "shows",
    "episodes",
    "watch_history",
    "round_queue",
    "shows_kept_when_finished",
    "episode_playback_preferences",
    "playback_leaves",
    "meta",
];

/// A table's columns in SQLite, each with its type there.
struct Table {
    name: &'static str,
    columns: Vec<(String, String)>,
}

impl Table {
    fn names(&self) -> String {
        let names: Vec<&str> = self.columns.iter().map(|(n, _)| n.as_str()).collect();
        names.join(", ")
    }
}

fn tables(db: &Connection) -> rusqlite::Result<Vec<Table>> {
    TABLES
        .iter()
        .map(|&name| {
            let mut st = db.prepare("SELECT name, type FROM pragma_table_info(?1)")?;
            let columns = st
                .query_map([name], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            Ok(Table { name, columns })
        })
        .collect()
}

/// The rows changed since the turn began: table and rowid.
type Changed = Arc<Mutex<BTreeSet<(String, i64)>>>;

pub struct Postgres {
    db: Db,
    changed: Changed,
    /// The turn the library in memory is of, and over which connection it was read; `None` when it has to be
    /// read anew.
    seen: Option<(u64, i64)>,
    /// The turn that goes on now.
    turn: i64,
}

fn why(e: impl std::fmt::Display) -> String {
    format!("the library can't be reached: {e}")
}

/// The library kept at `url`, a Postgres's address, its tables made if they aren't there.
pub fn open(url: &str) -> Result<Replica, String> {
    let db = Db::new(url)?;
    make(&db).map_err(why)?;
    let keeper = Postgres {
        db,
        changed: Changed::default(),
        seen: None,
        turn: 0,
    };
    Replica::kept(Box::new(keeper)).map_err(|e| e.to_string())
}

fn make(db: &Db) -> Result<(), DbError> {
    // Two copies of the service that start together wait for each other here.
    let tx = db.change()?;
    tx.batch("CREATE TABLE IF NOT EXISTS steps (n bigint PRIMARY KEY)")?;
    let made: i64 = tx.query_row("SELECT coalesce(max(n), 0) FROM steps", params![], |r| {
        r.get(0)
    })?;
    // More steps than this build has are a newer one's, which leaves these tables usable.
    for (i, step) in STEPS.iter().enumerate().skip(made as usize) {
        tx.batch(step)?;
        tx.execute("INSERT INTO steps (n) VALUES ($1)", params![i as i64 + 1])?;
    }
    tx.commit()
}

impl Postgres {
    /// The library as Postgres has it.
    fn read(&self) -> Result<Connection, String> {
        let mut new = Connection::open_in_memory().map_err(why)?;
        new.execute_batch(SCHEMA).map_err(why)?;
        let tables = tables(&new).map_err(why)?;
        let tx = new.transaction().map_err(why)?;
        for t in &tables {
            if t.name == "meta" {
                tx.execute("DELETE FROM meta", []).map_err(why)?;
            }
            let marks = vec!["?"; t.columns.len() + 1].join(", ");
            let mut put = tx
                .prepare(&format!(
                    "INSERT INTO {} (rowid, {}) VALUES ({marks})",
                    t.name,
                    t.names()
                ))
                .map_err(why)?;
            let rows = self
                .db
                .prepare(&format!(
                    "SELECT pos, {} FROM {} ORDER BY pos",
                    t.names(),
                    t.name
                ))
                .and_then(|mut q| {
                    q.query_map(params![], |r| {
                        let mut row = vec![Value::Integer(r.get(0)?)];
                        for (i, (_, ty)) in t.columns.iter().enumerate() {
                            row.push(match ty.as_str() {
                                "INTEGER" => r.get::<Option<i64>>(i + 1)?.into(),
                                "REAL" => r.get::<Option<f64>>(i + 1)?.into(),
                                _ => r.get::<Option<String>>(i + 1)?.into(),
                            });
                        }
                        Ok(row)
                    })
                })
                .map_err(why)?;
            for row in rows {
                put.execute(rusqlite::params_from_iter(row.map_err(why)?))
                    .map_err(why)?;
            }
        }
        tx.commit().map_err(why)?;
        // SQLite doesn't tell of a row that `OR REPLACE` puts out, which nothing here does, nor of a table that
        // is emptied whole, unless it has a trigger for deletes, as each of these but `meta` has.
        let changed = self.changed.clone();
        new.update_hook(Some(
            move |_, database: &str, table: &str, rowid| {
                if database == "main" {
                    let mut changed = changed.lock().unwrap_or_else(PoisonError::into_inner);
                    changed.insert((table.to_string(), rowid));
                }
            },
        ))
        .map_err(why)?;
        Ok(new)
    }

    /// Writes the rows that changed, as they are now.
    fn write(&self, db: &Connection, changed: &BTreeSet<(String, i64)>) -> Result<(), String> {
        for t in tables(db).map_err(why)? {
            let mut now = db
                .prepare(&format!(
                    "SELECT {} FROM {} WHERE rowid = ?1",
                    t.names(),
                    t.name
                ))
                .map_err(why)?;
            let n = t.columns.len();
            let marks: Vec<String> = (1..=n + 1).map(|i| format!("${i}")).collect();
            let sets: Vec<String> = t
                .columns
                .iter()
                .map(|(c, _)| format!("{c} = excluded.{c}"))
                .collect();
            let put = format!(
                "INSERT INTO {} (pos, {}) VALUES ({}) ON CONFLICT (pos) DO UPDATE SET {}",
                t.name,
                t.names(),
                marks.join(", "),
                sets.join(", ")
            );
            for (_, rowid) in changed.iter().filter(|(table, _)| table == t.name) {
                let mut rows = now.query([rowid]).map_err(why)?;
                let Some(row) = rows.next().map_err(why)? else {
                    self.db
                        .execute(
                            &format!("DELETE FROM {} WHERE pos = $1", t.name),
                            params![*rowid],
                        )
                        .map_err(why)?;
                    continue;
                };
                let mut values = vec![P::Int(*rowid)];
                for i in 0..n {
                    values.push(match row.get(i).map_err(why)? {
                        Value::Null => P::Null,
                        Value::Integer(v) => P::Int(v),
                        Value::Real(v) => P::Real(v),
                        Value::Text(v) => P::Text(v),
                        Value::Blob(_) => return Err(format!("{} holds bytes", t.name)),
                    });
                }
                self.db.execute(&put, values).map_err(why)?;
            }
        }
        self.db
            .execute("UPDATE turns SET last = $1", params![self.turn])
            .map_err(why)?;
        Ok(())
    }

    fn take_changed(&self) -> BTreeSet<(String, i64)> {
        std::mem::take(&mut *self.changed.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl Keeper for Postgres {
    fn begin(&mut self, db: &mut Connection) -> Result<(), String> {
        let begun = self.start(db);
        if begun.is_err() {
            // Not to hold Postgres's lock.
            let _ = self.db.stop(false);
        }
        begun
    }

    fn end(&mut self, db: &mut Connection, keep: bool) -> Result<(), String> {
        let changed = self.take_changed();
        if changed.is_empty() {
            return self.db.stop(false).map_err(why);
        }
        // Until Postgres has taken it, what is in memory isn't what is kept.
        let read = self.seen.take();
        if !keep {
            return self.db.stop(false).map_err(why);
        }
        if let Err(e) = self.write(db, &changed) {
            let _ = self.db.stop(false);
            return Err(e);
        }
        self.db
            .stop(true)
            .map_err(|e| format!("whether that was kept isn't known: {e}"))?;
        self.seen = read.map(|(connection, _)| (connection, self.turn));
        Ok(())
    }
}

impl Postgres {
    fn start(&mut self, db: &mut Connection) -> Result<(), String> {
        if self.db.is_inside() || !self.take_changed().is_empty() {
            // The turn before never came to its end.
            self.seen = None;
        }
        let last: i64 = self
            .db
            .start()
            .and_then(|()| {
                self.db
                    .query_row("SELECT last FROM turns", params![], |r| r.get(0))
            })
            .map_err(why)?;
        self.turn = last + 1;
        let now = Some((self.db.connection(), last));
        if self.seen != now {
            self.seen = None;
            *db = self.read()?;
            self.seen = now;
        }
        Ok(())
    }
}
