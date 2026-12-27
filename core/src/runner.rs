//! Round-robin playback loop over the NAS-hosted SQLite database.
//!
//! The desktop is the engine: each round is computed from the authoritative
//! SQLite database ([`crate::engine::next_round`]). Watched marks go through
//! the local pending list ([`crate::pending`]) and on to that database at once
//! when it can be reached; defers commit to it directly.
//!
//! ```text
//!   IDLE    -> next round from database -> queue N -> PLAYING
//!   PLAYING -> each episode's natural end advances it (local); round drains -> IDLE
//!   IDLE    -> empty round -> DRAINED -> wait for another playlist
//!   any     -> playlist switched -> IDLE
//! ```
//!
//! Advance is per-episode: an episode is marked watched the instant it plays to
//! its natural end (contract A1). A file that fails to load, or one closed /
//! skipped / deferred before it finishes, never reaches that point, so a
//! non-watch is never recorded as a watch.
//!
//! The runner is pure orchestration over [`PlayerOps`], so it lives in the safe
//! core and is fully tested with fakes.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::away::{self, Alone, Kept, Note, Said};
use crate::engine::Show;
use crate::copier::{CacheReport, Copier, CopyItem, Plan};
use crate::direct::Direct;
use crate::downloads::Downloads;
use crate::engine;
use crate::home::{Beat, Home, Now, Play, Standing};
use crate::inbox::Inbox;
use crate::leader::Place;
use crate::leaves::{LeaveLog, LeaveReason, PlaybackLeave};
use crate::pending::{PendingWatch, PendingWatches};
use crate::playlist::PlaylistChoice;
use crate::replica::{DbResult, Replica};

/// A `threading.Event`-equivalent: settable, with a blocking `wait`.
pub struct StopFlag {
    state: Mutex<bool>,
    cv: Condvar,
}

impl StopFlag {
    pub fn new() -> Arc<StopFlag> {
        Arc::new(StopFlag {
            state: Mutex::new(false),
            cv: Condvar::new(),
        })
    }
    pub fn is_set(&self) -> bool {
        *self.state.lock().unwrap()
    }
    pub fn set(&self) {
        *self.state.lock().unwrap() = true;
        self.cv.notify_all();
    }
    /// Block until set.
    pub fn wait(&self) {
        let mut g = self.state.lock().unwrap();
        while !*g {
            g = self.cv.wait(g).unwrap();
        }
    }
    /// Block until set or until `ready` holds. Whatever makes `ready` true must
    /// then call [`StopFlag::wake`].
    pub fn wait_until(&self, ready: impl Fn() -> bool) {
        let mut g = self.state.lock().unwrap();
        while !*g && !ready() {
            g = self.cv.wait(g).unwrap();
        }
    }
    /// Wake every waiter without setting the flag.
    pub fn wake(&self) {
        let _g = self.state.lock().unwrap();
        self.cv.notify_all();
    }
    /// Block up to `d`; returns the set state afterward.
    pub fn wait_timeout(&self, d: Duration) -> bool {
        let g = self.state.lock().unwrap();
        if *g {
            return true;
        }
        let (g, _) = self.cv.wait_timeout(g, d).unwrap();
        *g
    }
}

/// Returned by [`PlayerOps::wait_for_round_end`] when mpv closed or the runner
/// was stopped — ends the loop.
pub struct PlayerShutdown(pub String);

/// Tracks the round boundary from mpv's `playlist-pos`. A round ends exactly
/// once — when the queued playlist is exhausted (pos -> -1) *after* it actually
/// started playing. The startup/idle -1 (mpv's observe fires once with the
/// initial value) and any -1 seen while already idle don't count, so skips and
/// back-navigation (playlist-prev) never miscount the boundary.
#[derive(Default)]
pub struct RoundEndTracker {
    active: bool,
    ended: u64,
}

impl RoundEndTracker {
    /// Feed a `playlist-pos` value (negative = exhausted/idle). Returns true
    /// when this transition is a real round end — the caller wakes the waiter.
    pub fn observe(&mut self, pos: i64) -> bool {
        if pos >= 0 {
            self.active = true;
            false
        } else if self.active {
            self.active = false;
            self.ended += 1;
            true
        } else {
            false
        }
    }

    /// How many rounds have ended so far. [`PlayerOps::wait_for_round_end`]
    /// waits for this to advance past the value captured when the round began.
    pub fn ended_count(&self) -> u64 {
        self.ended
    }
}

/// The playback operations the runner drives (implemented by the libmpv player;
/// faked in tests).
pub trait PlayerOps: Send + Sync {
    /// Replace the playlist with the round's files, in order, and start at
    /// entry `start`: mpv opens that entry and no other.
    fn load_round(&self, paths: &[&str], start: usize);
    fn playlist_clear(&self);
    fn show_text(&self, text: &str, duration_ms: i64);
    fn skip(&self);
    fn previous(&self);
    fn set_pause(&self, paused: bool);
    fn paused(&self) -> bool;
    fn time_pos(&self) -> Option<f64>;
    /// The loaded file's length in seconds.
    fn duration(&self) -> Option<f64>;
    fn seek_absolute(&self, seconds: f64);
    fn set_sub(&self, sid: &str);
    fn set_audio(&self, aid: &str);
    /// Whether the loaded file has the subtitle track `sid`.
    fn has_sub(&self, sid: &str) -> bool;
    /// Whether the loaded file has the audio track `aid`.
    fn has_audio(&self, aid: &str) -> bool;
    fn set_playlist_pos(&self, idx: usize);
    /// Let the held load numbered `load` go ahead (see [`Runner::on_load`]).
    /// It opens its own file, or the NAS's as `direct` says. One no longer
    /// held is ignored.
    fn release_load(&self, load: u64, direct: Option<Direct>);
    /// Load the selected entry again, from its start.
    fn reload_current(&self);
    /// The player stands on an entry it couldn't open: try it again.
    fn retry_load(&self);
    /// Block until the queued round's playlist is exhausted (mpv goes idle /
    /// playlist-pos -> -1), or stop/shutdown. Detecting the boundary this way —
    /// not by counting end-file events — keeps in-round navigation (skip/prev)
    /// from miscounting the round.
    fn wait_for_round_end(&self, stop: &StopFlag) -> Result<(), PlayerShutdown>;
}

#[derive(Debug, Clone)]
pub struct RoundEntry {
    pub show_id: String,
    pub show_name: String,
    pub episode_id: String,
    pub absolute_path: String,
    pub nas_absolute_path: String,
    pub relative_path: String,
    pub order_value: u32,
    pub playlist: String,
    pub position: i64,
    /// Watched when the round was read. The runner keeps what has been
    /// watched since in its own set ([`Runner::round_watched`]).
    pub watched: bool,
}

/// `playlist`'s folder in the watching cache. Each playlist's round is cached in
/// its own folder, so loading one playlist's round never touches another's
/// files, and switching back to a playlist finds its round still on disk.
fn playlist_cache_dir(base: &std::path::Path, playlist: &str) -> std::path::PathBuf {
    let mut name: String = playlist
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    while name.ends_with(['.', ' ']) {
        name.pop();
    }
    if name.is_empty() {
        name.push('_');
    }
    base.join(name)
}

/// Where an episode's copy goes in the watching cache at `base`.
fn local_path(
    base: &std::path::Path,
    playlist: &str,
    show_name: &str,
    relative_path: &str,
) -> std::path::PathBuf {
    let mut path = playlist_cache_dir(base, playlist);
    path.push(show_name);
    for part in relative_path.split(['\\', '/']) {
        if !part.is_empty() {
            path.push(part);
        }
    }
    path
}

fn comparable_path_key(path: &std::path::Path) -> String {
    let comparable = canonicalize_existing_ancestor(path);
    let mut key = comparable.to_string_lossy().replace('/', "\\");
    if let Some(rest) = key.strip_prefix(r"\\?\UNC\") {
        key = format!(r"\\{rest}");
    } else if let Some(rest) = key.strip_prefix(r"\\?\") {
        key = rest.to_string();
    }
    if cfg!(windows) {
        key.make_ascii_lowercase();
    }
    while key.ends_with('\\') && key.len() > 3 {
        key.pop();
    }
    key
}

/// Canonicalize the longest *existing* ancestor of `path`, then re-append the
/// remaining (not-yet-existing) components lexically.
///
/// A bare `path.canonicalize()` is existence-dependent: it only succeeds once the
/// file is on disk (where, on Windows, it also expands 8.3 short names and
/// resolves symlinks/junctions). So a key built for a round file *before* it has
/// been synced (canonicalize fails → raw path) would not match the key built
/// while pruning *after* it exists (canonicalize succeeds → resolved path) — and
/// `prune_unused_files` would delete the file it just synced. Canonicalizing only
/// the stable existing prefix makes the key the same in both cases.
fn canonicalize_existing_ancestor(path: &std::path::Path) -> std::path::PathBuf {
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = path.to_path_buf();
    loop {
        if let Ok(canon) = cur.canonicalize() {
            let mut result = canon;
            for part in tail.iter().rev() {
                result.push(part);
            }
            return result;
        }
        let Some(name) = cur.file_name().map(|n| n.to_os_string()) else {
            return path.to_path_buf();
        };
        tail.push(name);
        if !cur.pop() {
            return path.to_path_buf();
        }
    }
}

#[derive(Debug, Clone)]
pub struct RemovedShow {
    pub id: String,
    pub name: String,
    pub date_added: String,
    pub last_played_at: String,
}

#[derive(Debug, Clone, Default)]
pub struct AdvanceResult {
    pub advanced_count: usize,
    pub removed_shows: Vec<RemovedShow>,
}

#[derive(Debug, Clone)]
pub struct FileSyncProblem {
    pub episode_id: String,
    pub show_name: String,
    pub source_path: String,
    pub local_path: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default)]
pub struct FileSyncReport {
    pub copied: usize,
    pub cached: usize,
    pub missing: usize,
    pub failed: usize,
    /// Downloaded before, and deleted by something other than Shows.
    pub gone: usize,
    pub problems: Vec<FileSyncProblem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlOutcome {
    Applied {
        status: &'static str,
        message: String,
    },
    Noop {
        status: &'static str,
        message: String,
    },
    /// The control couldn't be carried out because storage failed.
    Failed {
        status: &'static str,
        message: String,
    },
}

impl ControlOutcome {
    fn applied(status: &'static str, message: impl Into<String>) -> ControlOutcome {
        ControlOutcome::Applied {
            status,
            message: message.into(),
        }
    }

    fn noop(status: &'static str, message: impl Into<String>) -> ControlOutcome {
        ControlOutcome::Noop {
            status,
            message: message.into(),
        }
    }

    fn failed(status: &'static str, message: impl Into<String>) -> ControlOutcome {
        ControlOutcome::Failed {
            status,
            message: message.into(),
        }
    }

    pub fn ok(&self) -> bool {
        matches!(self, ControlOutcome::Applied { .. })
    }

    pub fn is_failure(&self) -> bool {
        matches!(self, ControlOutcome::Failed { .. })
    }

    pub fn status(&self) -> &'static str {
        match self {
            ControlOutcome::Applied { status, .. }
            | ControlOutcome::Noop { status, .. }
            | ControlOutcome::Failed { status, .. } => status,
        }
    }

    pub fn message(&self) -> &str {
        match self {
            ControlOutcome::Applied { message, .. }
            | ControlOutcome::Noop { message, .. }
            | ControlOutcome::Failed { message, .. } => message,
        }
    }
}

impl FileSyncReport {
    pub fn incomplete(&self) -> bool {
        self.missing > 0 || self.failed > 0 || self.gone > 0
    }

    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if self.copied > 0 {
            parts.push(format!("{} copied", self.copied));
        }
        if self.cached > 0 {
            parts.push(format!("{} cached", self.cached));
        }
        if self.gone > 0 {
            parts.push(format!("{} deleted from this PC", self.gone));
        }
        if self.missing > 0 {
            parts.push(format!("{} missing", self.missing));
        }
        if self.failed > 0 {
            parts.push(format!("{} failed", self.failed));
        }
        if parts.is_empty() {
            "no files needed".to_string()
        } else {
            parts.join(", ")
        }
    }
}

pub type OnRound = Box<dyn Fn(&[RoundEntry], usize) + Send + Sync>;
pub type OnAdvance = Box<dyn Fn(&AdvanceResult) + Send + Sync>;
pub type OnDrained = Box<dyn Fn() + Send + Sync>;
pub type OnError = Box<dyn Fn(&str) + Send + Sync>;
pub type OnCache = Box<dyn Fn(&CacheReport) + Send + Sync>;
pub type OnStatus = Box<dyn Fn(&str, &str) + Send + Sync>;
pub type OnDatabase = Box<dyn Fn() + Send + Sync>;
pub type OnPlaylist = Box<dyn Fn(&str) + Send + Sync>;
pub type OnWatched = Box<dyn Fn(&[String]) + Send + Sync>;
pub type OnUnopened = Box<dyn Fn(Option<&Unopened>) + Send + Sync>;

/// The watching cache: its folder, and the record of what was downloaded to it.
pub struct Watching {
    dir: std::path::PathBuf,
    downloads: Arc<Downloads>,
}

impl Watching {
    /// `record` is kept outside `dir`, or it would be deleted along with it.
    pub fn new(dir: std::path::PathBuf, record: std::path::PathBuf) -> Watching {
        Watching {
            dir,
            downloads: Downloads::open(record),
        }
    }
}

/// The episode playback stands on because its file couldn't be opened or
/// played on (contract A2). Only a person moves playback past it.
#[derive(Debug, Clone, PartialEq)]
pub struct Unopened {
    /// Not 0 when its downloaded file was deleted by something other than
    /// Shows: how many of the round's were, it included (C13).
    pub gone: usize,
    pub episode_id: String,
    pub show_name: String,
    pub local_path: String,
    pub source_path: String,
    pub reason: String,
}

#[derive(Default)]
pub struct Callbacks {
    pub on_round: Option<OnRound>,
    pub on_advance: Option<OnAdvance>,
    pub on_drained: Option<OnDrained>,
    pub on_error: Option<OnError>,
    /// The watching cache changed: a copy moved on, a file became ready or
    /// failed, or a load started or stopped waiting for its copy.
    pub on_cache: Option<OnCache>,
    pub on_status: Option<OnStatus>,
    /// Reachability or the pending-watch count may have changed.
    pub on_database: Option<OnDatabase>,
    /// The runner is about to play this playlist.
    pub on_playlist: Option<OnPlaylist>,
    /// The loaded round's watched episodes changed: a mark here or on another
    /// computer, or a new round. Called with every watched episode's ID.
    pub on_watched: Option<OnWatched>,
    /// Playback stopped on an episode that can't be opened, or (none) no
    /// longer stands on one.
    pub on_unopened: Option<OnUnopened>,
}

/// The file that loaded last and hasn't been left yet: the one a leave
/// records (contract "Leaves"). Taking it is what makes one load one row.
struct Visit {
    entry: RoundEntry,
    /// Its place in the loaded round, as mpv reported at the load.
    index: usize,
    /// Its length, read at the load: by the end of a file mpv may already be
    /// opening the next one.
    duration: Option<f64>,
}

struct Inner {
    round: Option<Vec<RoundEntry>>,
    pos: usize,
    deferred: HashSet<String>,
    playing: Option<RoundEntry>,
    /// What playback stands on, unable to open it.
    unopened: Option<Unopened>,
    /// It was playing when it came to stand there, so moving on plays on.
    was_playing: bool,
    /// The resume position this computer last wrote or read for an episode.
    /// [`Runner::save_resume`] writes only when playback here has moved from
    /// it, so an idle window never overwrites another computer's progress.
    resume_seen: Option<(String, f64)>,
    visit: Option<Visit>,
    /// The loaded round's watched episodes: what the database said, and every
    /// mark made here since.
    watched: HashSet<String>,
    /// The window is closing: nothing more is written about where playback
    /// is. A player shutting down can still open the next file, and that load
    /// must not become the round's playing entry (SHOWS-38).
    closed: bool,
}

pub struct Runner {
    replica: Arc<Replica>,
    pending: Arc<PendingWatches>,
    /// Where playback left each episode, on its way to the database.
    leaves: Arc<LeaveLog>,
    /// The phone's inbox this computer applies, if it has one.
    inbox: Option<Arc<Inbox>>,
    /// Whether the last [`Runner::check_database`] reached the database.
    database_seen: AtomicBool,
    player: Arc<dyn PlayerOps>,
    choice: Arc<PlaylistChoice>,
    /// The playlist the loaded round came from; none before the first round.
    playlist: Mutex<Option<String>>,
    /// Counts requests to reread the round from the database (a playlist
    /// switch or [`Runner::reload_round`]), so the run loop can tell one
    /// happened while it was busy or waiting.
    reloads: AtomicU64,
    stop: Arc<StopFlag>,
    cb: Callbacks,
    /// The watching cache: every playlist's folder sits directly in it.
    watching: Watching,
    inner: Mutex<Inner>,
    /// Keeps the loaded round's next episodes copied into the watching cache.
    copier: Arc<Copier>,
    /// The episode loaded again because the NAS couldn't keep up, and the spot
    /// it goes back to once its copy is here. Until then it is still the one
    /// playing, at that spot.
    return_to: Arc<Mutex<Option<(String, f64)>>>,
    /// The shared revision [`Runner::check_database`] last saw, so it rereads
    /// the round's watched marks only when the database changed.
    revision_seen: Mutex<Option<i64>>,
    /// Who leads, asked of the Shows service.
    home: Option<Arc<Home>>,
    /// The version of home's place the loaded round was read at. Behind
    /// [`Home::version`], this window is stale and catches up before it plays.
    loaded_version: AtomicU64,
    /// Play was pressed on a stale window: unpause once it has caught up.
    play_on_load: AtomicBool,
    /// Another device took the lead while this one was cut off. What it played
    /// alone stays here until the person chooses what to do with it.
    apart: AtomicBool,
    /// The last run left something unsent, and home hasn't been asked yet.
    unsettled: AtomicBool,
    kept: Option<Kept>,
    /// An episode loaded since the round was last kept for offline mode.
    note_due: AtomicBool,
}

/// What "Check home" found.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "found", rename_all = "snake_case")]
pub enum CheckHome {
    NothingWaiting,
    /// Home was where this device left it, and now has what was done here.
    Added,
    /// Home moved on meanwhile, so nothing was changed.
    MovedOn {
        leader: Option<String>,
        home: Option<Spot>,
        here: Option<Spot>,
        /// How many episodes were finished here.
        watched_here: usize,
    },
    Failed {
        why: String,
    },
}

/// A place in words a person knows it by.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Spot {
    pub show: String,
    /// The episode's file, without its folders.
    pub episode: String,
    pub episode_id: String,
    pub position: f64,
}

/// What to do with this device's own doings once home has moved on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Bring {
    /// Add the episodes watched here; home stays at its own spot.
    AddWatched,
    /// Add them and move home to this device's spot.
    UseThisSpot,
    /// Let them go.
    Discard,
}

fn spot(shows: &[Show], place: Place) -> Spot {
    let found = shows.iter().find_map(|s| {
        let episode = s.episodes.iter().find(|e| e.id == place.episode_id)?;
        let file = episode.relative_path.rsplit(['\\', '/']).next()?;
        let name = file.rsplit_once('.').map_or(file, |(name, _)| name);
        Some((s.name.clone(), name.to_string()))
    });
    let (show, episode) = found.unwrap_or_default();
    Spot {
        show,
        episode,
        episode_id: place.episode_id,
        position: place.position,
    }
}

/// The NAS can't keep up with `episode_id`: load it again, to wait for its copy
/// and go on from where it is now.
fn load_again(player: &dyn PlayerOps, return_to: &Mutex<Option<(String, f64)>>, episode_id: &str) {
    if let Some(spot) = player.time_pos().filter(|p| *p > 1.0) {
        *return_to.lock().unwrap() = Some((episode_id.to_string(), spot));
    }
    player.reload_current();
}

/// How long a take-over waits for the old leader's exact spot.
const HANDOVER_WAIT: Duration = Duration::from_millis(1500);

impl Runner {
    /// `watching` is the watching cache. The runner owns that folder: it
    /// deletes whatever in it is no round's file or no playlist's folder. It is
    /// always given, never worked out here, so nothing but the installed player
    /// can come by the real one.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        replica: Arc<Replica>,
        pending: Arc<PendingWatches>,
        leaves: Arc<LeaveLog>,
        player: Arc<dyn PlayerOps>,
        choice: Arc<PlaylistChoice>,
        stop: Arc<StopFlag>,
        watching: Watching,
        mut cb: Callbacks,
    ) -> Runner {
        let releaser = player.clone();
        let copier = Copier::new(
            Box::new(move |load, direct| releaser.release_load(load, direct)),
            watching.downloads.clone(),
        );
        if let Some(on_cache) = cb.on_cache.take() {
            copier.set_on_report(on_cache);
        }
        let return_to = Arc::new(Mutex::new(None));
        let (starved, back_to) = (player.clone(), return_to.clone());
        copier.set_on_starved(Box::new(move |id| load_again(&*starved, &back_to, id)));
        Runner {
            replica,
            pending,
            leaves,
            inbox: None,
            database_seen: AtomicBool::new(true),
            player,
            choice,
            playlist: Mutex::new(None),
            reloads: AtomicU64::new(0),
            stop,
            cb,
            watching,
            inner: Mutex::new(Inner {
                round: None,
                pos: 0,
                deferred: HashSet::new(),
                playing: None,
                unopened: None,
                was_playing: false,
                resume_seen: None,
                visit: None,
                watched: HashSet::new(),
                closed: false,
            }),
            copier,
            return_to,
            revision_seen: Mutex::new(None),
            home: None,
            loaded_version: AtomicU64::new(0),
            play_on_load: AtomicBool::new(false),
            apart: AtomicBool::new(false),
            unsettled: AtomicBool::new(false),
            kept: None,
            note_due: AtomicBool::new(false),
        }
    }

    /// Apply the phone's inbox at startup before the first round, at every
    /// round boundary and on each look at the database ("Inbox" in the contract).
    pub fn with_inbox(mut self, inbox: Arc<Inbox>) -> Runner {
        self.inbox = Some(inbox);
        self
    }

    /// Take part in the lead `home` keeps ([`crate::leader`]), keeping what an
    /// absence needs in `kept`. An offline spell the last run was in goes on.
    pub fn with_home(mut self, home: Arc<Home>, kept: Kept) -> Runner {
        if let Some(db) = kept.offline() {
            log::info!("still offline since the last run");
            self.replica.go_offline(Arc::new(db));
        } else {
            let waiting = self.pending.count() + self.leaves.count() > 0;
            self.unsettled = AtomicBool::new(waiting || kept.said().mine.is_some());
        }
        self.home = Some(home);
        self.kept = Some(kept);
        self
    }

    // ── the lead ─────────────────────────────────────────────────────────
    fn leads(&self) -> bool {
        self.home().is_none_or(|h| h.leads())
    }

    /// Whether what was played here waits for a choice; see [`Runner::beat`].
    pub fn is_apart(&self) -> bool {
        self.apart.load(Ordering::SeqCst)
    }

    pub fn is_offline(&self) -> bool {
        self.replica.offline().is_some()
    }

    /// Nothing waiting here may be sent: the person hasn't chosen, or it isn't
    /// known yet whether home has moved.
    fn holds(&self) -> bool {
        self.is_apart() || self.unsettled.load(Ordering::SeqCst)
    }

    /// The lead, unless this device is offline and has no part in it.
    fn home(&self) -> Option<&Arc<Home>> {
        self.home.as_ref().filter(|_| !self.is_offline())
    }

    /// The spot this device couldn't report, unless it has since finished that
    /// episode, which its waiting mark says better.
    fn unreported(&self) -> Option<Place> {
        let mine = self.kept.as_ref()?.said().mine?;
        let finished = self
            .pending
            .entries()
            .iter()
            .any(|w| w.episode_id == mine.episode_id);
        (!finished).then_some(mine)
    }

    /// Remember where home is. While something waits here, what it is compared
    /// with has to stay as it was.
    fn remember(&self, place: Option<Place>) {
        if let (Some(home), Some(kept)) = (self.home(), &self.kept)
            && !self.holds()
        {
            kept.set_said(Said {
                version: Some(home.version()),
                place,
                mine: None,
            });
        }
    }

    /// What the last run couldn't send goes now if home is where it was, and
    /// waits for a choice if not.
    fn settle_last_run(&self, now: &Now) {
        let (Some(home), Some(kept)) = (self.home(), &self.kept) else {
            return;
        };
        if !self.unsettled.load(Ordering::SeqCst) {
            return;
        }
        let said = kept.said();
        let mut carry_on = said.version == Some(now.version) && home.leads();
        if carry_on && let Some(mine) = self.unreported() {
            carry_on = matches!(home.beat(Some(mine), false), Beat::Kept);
        }
        self.apart.store(!carry_on, Ordering::SeqCst);
        self.unsettled.store(false, Ordering::SeqCst);
        if carry_on {
            self.remember(home.look().ok().and_then(|n| n.place));
        }
    }

    /// Keep the loaded round for offline mode, once per load.
    fn keep_note(&self) {
        if self.home().is_none() || !self.note_due.swap(false, Ordering::SeqCst) {
            return;
        }
        if let (Some(kept), Some(playlist)) = (&self.kept, self.playlist()) {
            match Note::take(&self.replica, &playlist) {
                Ok(note) => kept.set_note(&note),
                Err(e) => {
                    log::warn!("the round was not kept for offline: {e}");
                    self.note_due.store(true, Ordering::SeqCst);
                }
            }
        }
    }

    // ── offline, by choice ───────────────────────────────────────────────
    /// "Play offline" was pressed; `confirmed` once the person has confirmed it.
    /// Never entered any other way.
    pub fn go_offline(&self, confirmed: bool) -> ControlOutcome {
        let Some(kept) = &self.kept else {
            return ControlOutcome::noop("no_service", "Shows isn't using the service");
        };
        if self.is_offline() {
            return ControlOutcome::noop("already_offline", "already offline");
        }
        if !confirmed {
            return ControlOutcome::noop(
                "confirm_offline",
                "Play offline? What you watch stays on this device until you press Check home.",
            );
        }
        let Some(note) = kept.note() else {
            return ControlOutcome::failed(
                "nothing_saved",
                "this device has no round saved to play offline",
            );
        };
        // Its exact spot, kept here if it can't be reported.
        self.beat();
        self.player.set_pause(true);
        let begun = kept.begin_offline(note, self.pending.entries(), self.leaves.pending().entries());
        let db = match begun {
            Ok(db) => db,
            Err(e) => {
                return ControlOutcome::failed("offline_failed", format!("still online: {e}"));
            }
        };
        if let Some(home) = &self.home
            && home.standing() == Standing::Leading
        {
            home.close();
        }
        self.replica.go_offline(Arc::new(db));
        // The offline file has these now.
        self.forget_waiting();
        self.apart.store(false, Ordering::SeqCst);
        self.unsettled.store(false, Ordering::SeqCst);
        log::info!("offline, by choice");
        self.play_on_load.store(true, Ordering::SeqCst);
        self.reload_round();
        ControlOutcome::applied("offline", "playing offline")
    }

    fn forget_waiting(&self) {
        let _ = self.pending.flush(|_| Ok::<_, ()>(()));
        let _ = self.leaves.pending().flush(|_| Ok::<_, ()>(()));
    }

    /// What this device did on its own and hasn't sent.
    fn alone(&self) -> DbResult<Alone> {
        if let Some(db) = self.replica.offline() {
            return away::done_offline(&db);
        }
        let said = self.kept.as_ref().map(Kept::said).unwrap_or_default();
        Ok(Alone {
            version: said.version,
            watched: self.pending.entries(),
            leaves: self.leaves.pending().entries(),
            place: self.unreported(),
            ..Alone::default()
        })
    }

    /// "Check home" was pressed. If home is where this device left it, what was
    /// done here is added to it. If home has moved on, nothing changes and the
    /// answer says where both are; [`Runner::bring_home`] carries out the choice.
    pub fn check_home(&self) -> CheckHome {
        let Some(home) = &self.home else {
            return CheckHome::NothingWaiting;
        };
        if self.is_offline() {
            self.save_resume();
        } else if !self.holds() {
            return CheckHome::NothingWaiting;
        }
        let failed = |why: String| CheckHome::Failed { why };
        let alone = match self.alone() {
            Ok(alone) => alone,
            Err(e) => return failed(e.to_string()),
        };
        let mut now = match home.look() {
            Ok(now) => now,
            Err(e) => return failed(format!("the Shows service can't be reached: {e:?}")),
        };
        if alone.version == Some(now.version) {
            // Leading first, so home can't move between this look and the adding.
            let leads = home.play() == Play::Go;
            now = match home.look() {
                Ok(now) => now,
                Err(e) => return failed(format!("the Shows service can't be reached: {e:?}")),
            };
            if leads && alone.version == Some(now.version) {
                return match self.land(&alone, true) {
                    Ok(()) => CheckHome::Added,
                    Err(e) => failed(e),
                };
            }
        }
        // Home's library names both: this device's may lack home's episode.
        let shows: Vec<Show> = home.service().call("all_shows", ()).unwrap_or_default();
        CheckHome::MovedOn {
            leader: now.leader,
            home: now.place.map(|p| spot(&shows, p)),
            here: alone.place.map(|p| spot(&shows, p)),
            watched_here: alone.watched.len(),
        }
    }

    /// Do what was chosen after [`CheckHome::MovedOn`].
    pub fn bring_home(&self, choice: Bring) -> ControlOutcome {
        let Some(home) = &self.home else {
            return ControlOutcome::noop("no_service", "Shows isn't using the service");
        };
        if !self.is_offline() && !self.holds() {
            return ControlOutcome::noop("nothing_waiting", "nothing is waiting to go home");
        }
        let alone = match self.alone() {
            _ if choice == Bring::Discard => Ok(Alone::default()),
            alone => alone.map_err(|e| e.to_string()),
        };
        let done = alone.and_then(|alone| {
            home.look().map_err(|e| format!("{e:?}"))?;
            let mine = choice == Bring::UseThisSpot;
            if mine && home.take_over() != Play::Go {
                return Err("the lead couldn't be taken".into());
            }
            self.land(&alone, mine)
        });
        match done {
            Ok(()) => ControlOutcome::applied("home", "back with home"),
            Err(e) => ControlOutcome::failed("not_home", format!("nothing was let go of here: {e}")),
        }
    }

    /// Write `alone` to the library and be done with it here. A failure part way
    /// keeps all of it here: everything is safe to write twice. `spot` moves home
    /// to this device's place too, which needs the lead.
    fn land(&self, alone: &Alone, spot: bool) -> Result<(), String> {
        self.player.set_pause(true);
        // The file still loaded is this device's own round: nothing more is said
        // of it, or a save now would report its spot as home's.
        let (visit, playing) = {
            let mut inner = self.inner.lock().unwrap();
            (inner.visit.take(), inner.playing.take())
        };
        let offline = self.replica.go_home();
        if let Err(e) = self.write_alone(alone, spot) {
            let mut inner = self.inner.lock().unwrap();
            inner.visit = visit;
            inner.playing = playing;
            drop(inner);
            if let Some(db) = offline {
                self.replica.go_offline(db);
            }
            return Err(e);
        }
        if offline.is_some()
            && let Some(kept) = &self.kept
            && let Err(e) = kept.end_offline()
        {
            // Landing it again on the next run would change nothing.
            log::error!("the offline file could not be set aside: {e}");
        }
        self.forget_waiting();
        self.apart.store(false, Ordering::SeqCst);
        self.unsettled.store(false, Ordering::SeqCst);
        if let Some(home) = &self.home {
            if home.standing() == Standing::Away {
                home.open();
            }
            self.remember(home.look().ok().and_then(|n| n.place));
        }
        self.reload_round();
        self.database_changed();
        Ok(())
    }

    fn write_alone(&self, alone: &Alone, spot: bool) -> Result<(), String> {
        let text = |e: crate::replica::DbError| e.to_string();
        for watch in &alone.watched {
            watch.commit(&self.replica).map_err(text)?;
        }
        for leave in &alone.leaves {
            self.replica.record_leave(leave).map_err(text)?;
        }
        if !spot {
            return Ok(());
        }
        for (episode, at) in &alone.stopped {
            self.replica
                .set_resume_if_unwatched(episode, *at)
                .map_err(text)?;
        }
        let (Some(place), Some(home)) = (&alone.place, &self.home) else {
            return Ok(());
        };
        if let Some(round) = &alone.round {
            let now = chrono::Utc::now().to_rfc3339();
            self.replica
                .save_round_queue(&place.playlist, round, &now)
                .map_err(text)?;
        }
        match home.beat(Some(place.clone()), false) {
            Beat::Kept => Ok(()),
            other => Err(format!("the spot wasn't taken: {other:?}")),
        }
    }

    /// The episode loaded now.
    pub fn playing_episode(&self) -> Option<String> {
        let inner = self.inner.lock().unwrap();
        inner.playing.as_ref().map(|e| e.episode_id.clone())
    }

    /// Where playback is, if an episode is loaded and under way. A device still
    /// catching up with home has no place of its own.
    fn place(&self) -> Option<Place> {
        if self.home().is_some_and(|h| h.behind()) {
            return None;
        }
        let cur = self.inner.lock().unwrap().playing.clone()?;
        let position = self.spot().filter(|p| *p > 1.0)?;
        Some(Place {
            playlist: cur.playlist,
            episode_id: cur.episode_id,
            position,
        })
    }

    /// Play was pressed. Nothing starts here while another device is playing,
    /// or while the service can't say.
    pub fn play(&self) -> ControlOutcome {
        match self.home().map(|h| h.play()) {
            None | Some(Play::Go) => self.start_playing(),
            Some(refused) => self.not_played(refused),
        }
    }

    pub fn is_paused(&self) -> bool {
        self.player.paused()
    }

    pub fn pause(&self) -> ControlOutcome {
        // Also what is still loading, to play once it has.
        self.play_on_load.store(false, Ordering::SeqCst);
        self.player.set_pause(true);
        self.beat();
        ControlOutcome::applied("paused", "paused")
    }

    /// "Take over here" was chosen: lead, from the old leader's exact spot.
    pub fn take_over(&self) -> ControlOutcome {
        let Some(home) = self.home() else {
            return self.start_playing();
        };
        // Asked now: only a leader that is playing has a newer spot to hand over.
        let handing_over = !home.leads() && home.look().is_ok_and(|now| now.playing);
        let before = home.version();
        match home.take_over() {
            Play::Go => {}
            refused => return self.not_played(refused),
        }
        let asked = std::time::Instant::now();
        while handing_over && home.version() == before && asked.elapsed() < HANDOVER_WAIT {
            if self.stop.wait_timeout(Duration::from_millis(100)) || home.look().is_err() {
                break;
            }
        }
        self.start_playing()
    }

    fn not_played(&self, refused: Play) -> ControlOutcome {
        match refused {
            Play::Ask(device) => {
                ControlOutcome::noop("playing_elsewhere", format!("playing on {device}"))
            }
            _ => ControlOutcome::noop("service_away", "the Shows service can't be reached"),
        }
    }

    /// This device leads: play, catching up first if home has moved since this
    /// window last read it.
    fn start_playing(&self) -> ControlOutcome {
        if self.is_stale() {
            self.play_on_load.store(true, Ordering::SeqCst);
            return self.reload_round();
        }
        self.caught_up();
        if self.opens_again() {
            self.try_again();
        }
        self.player.set_pause(false);
        ControlOutcome::applied("playing", "playing")
    }

    /// Whether home has moved since this window read it. While this device leads
    /// only it moves home, so that is asked of one just taking the lead.
    fn is_stale(&self) -> bool {
        self.home().is_some_and(|h| {
            h.behind() && h.version() != self.loaded_version.load(Ordering::SeqCst)
        })
    }

    /// What is loaded is home's place. The playlist it came with is this device's
    /// from here on, or its next round would come from an older choice.
    fn caught_up(&self) {
        if let Some(home) = &self.home {
            if let Some(name) = self.playlist().filter(|name| {
                home.behind() && self.choice.get().as_ref() != Some(name)
            }) && let Err(e) = self.choice.save(&name)
            {
                log::warn!("the playlist {name} could not be kept as the choice: {e}");
            }
            home.caught_up();
        }
    }

    /// Before a control that moves playback: take the lead, unless another
    /// device is playing. `Some` is why the control doesn't go ahead.
    fn claim(&self) -> Option<ControlOutcome> {
        let home = self.home()?;
        if home.leads() && !home.behind() {
            return None;
        }
        match home.play() {
            Play::Go if self.is_stale() => {
                self.reload_round();
                Some(ControlOutcome::noop(
                    "caught_up",
                    "caught up with where you left off; try again from here",
                ))
            }
            Play::Go => {
                self.caught_up();
                None
            }
            refused => Some(self.not_played(refused)),
        }
    }

    /// Tell the service where the leader is; called every few seconds, which
    /// also keeps the lead. After a while cut off, this is what finds out
    /// whether the lead still stands, so it comes before anything is sent.
    pub fn beat(&self) {
        let Some(home) = self.home() else {
            return;
        };
        let mut place = None;
        let read = || {
            place = self.place();
            place.clone()
        };
        // Play has been pressed even while the file it is for still loads.
        let playing = !self.player.paused() || self.play_on_load.load(Ordering::SeqCst);
        match home.beat_from(read, playing) {
            Beat::Kept if home.behind() => {}
            Beat::Kept => {
                self.loaded_version.store(home.version(), Ordering::SeqCst);
                self.remember(place.or_else(|| home.place()));
            }
            Beat::Replaced(device) => {
                let mine = self.kept.as_ref().and_then(|k| k.said().mine);
                let alone = self.pending.count() + self.leaves.count() > 0 || mine.is_some();
                self.apart.store(alone, Ordering::SeqCst);
                self.player.set_pause(true);
                self.player
                    .show_text(&format!("Playing on {device} now"), 8000);
                self.database_changed();
            }
            Beat::Away => {
                if let (Some(place), Some(kept)) = (place, &self.kept) {
                    kept.set_mine(place);
                }
            }
            Beat::NotLeading => {}
        }
    }

    /// Hear of every change at home until stopped.
    pub fn follow_home(&self) {
        let Some(home) = &self.home else { return };
        let mut seen = None;
        while !self.stop.is_set() {
            let now = match self.home() {
                Some(_) => home.next(seen.as_ref()).ok(),
                None => None,
            };
            if let Some(now) = now {
                if seen.as_ref() != Some(&now) && !self.is_offline() {
                    self.heard(&now);
                }
                seen = Some(now);
            } else {
                // Offline or cut off: what changes meanwhile is asked anew.
                seen = None;
                self.stop.wait_timeout(Duration::from_secs(2));
            }
        }
    }

    /// Who plays where, for the window to show.
    pub fn lead_status(&self) -> serde_json::Value {
        let Some(home) = &self.home else {
            return serde_json::Value::Null;
        };
        let mut status = serde_json::to_value(home.standing()).unwrap_or_default();
        if self.is_offline() {
            status = serde_json::json!({"standing": "offline"});
        }
        status["apart"] = self.is_apart().into();
        status
    }

    /// The service said how things stand. A device that has just lost the
    /// lead stops and hands its exact spot over.
    pub fn heard(&self, now: &Now) {
        let Some(home) = self.home() else {
            return;
        };
        if home.heard(now) {
            let place = self.place();
            self.player.set_pause(true);
            home.hand_over(place);
            let device = now.leader.as_deref().unwrap_or("another device");
            self.player
                .show_text(&format!("Playing on {device} now"), 8000);
        }
        self.remember(home.place());
        self.database_changed();
    }

    pub fn run(&self) {
        if let Some(cb) = &self.cb.on_status {
            cb("fetching", "loading the round");
        }
        self.copier.spawn();
        self.run_loop();
        self.copier.stop();
    }

    fn run_loop(&self) {
        while !self.stop.is_set() {
            let reloads = self.reloads.load(Ordering::SeqCst);
            let (playlist, round, pos) = match self.next_round_from_db() {
                Ok(next) => next,
                Err(e) if self.replica.is_reachable() => {
                    log::error!("round could not be read: {e}");
                    if let Some(cb) = &self.cb.on_error {
                        cb(&format!(
                            "the round could not be read from the database: {e}"
                        ));
                    }
                    self.wait_for_reload(reloads);
                    continue;
                }
                Err(e) => {
                    log::warn!("holding for the database: {e}");
                    self.wait_for_database();
                    continue;
                }
            };
            if round.is_empty() {
                log::info!(
                    "playlist drained: {}",
                    playlist.as_deref().unwrap_or("(none)")
                );
                if let Some(cb) = &self.cb.on_drained {
                    cb();
                }
                self.wait_for_reload(reloads);
                continue;
            }
            self.adopt_round(&round, pos);
            log::info!(
                "round loaded/queued: playlist={} episodes={} start_pos={} start_episode={}",
                playlist.as_deref().unwrap_or(""),
                round.len(),
                pos,
                round.get(pos).map(|e| e.episode_id.as_str()).unwrap_or("")
            );
            self.load_cache(playlist.as_deref().unwrap_or_default(), &round, pos);
            let paths: Vec<&str> = round.iter().map(|ep| ep.absolute_path.as_str()).collect();
            self.player.load_round(&paths, pos);
            if let Some(cb) = &self.cb.on_round {
                cb(&round, pos);
            }

            if self.reloads.load(Ordering::SeqCst) != reloads {
                // A switch or reload came while this round loaded: its
                // interrupt came before the wait below could see it.
                self.player.playlist_clear();
                continue;
            }
            let wait_res = self.player.wait_for_round_end(&self.stop);
            if self.stop.is_set() {
                return;
            }
            if let Err(PlayerShutdown(ref reason)) = wait_res {
                if reason == "interrupted" {
                    log::info!("runner wait interrupted, reloading round from db");
                    continue;
                }
                return;
            }
            self.player.playlist_clear();
            if self.reloads.load(Ordering::SeqCst) != reloads {
                continue;
            }
            self.inner.lock().unwrap().round = None;
        }
    }

    /// Make `round`, starting at `pos`, the loaded round, with what it says
    /// is watched.
    fn adopt_round(&self, round: &[RoundEntry], pos: usize) {
        {
            let mut inner = self.inner.lock().unwrap();
            inner.round = Some(round.to_vec());
            inner.pos = pos;
            inner.deferred.clear();
            inner.watched = round
                .iter()
                .filter(|e| e.watched)
                .map(|e| e.episode_id.clone())
                .collect();
            inner.playing = None;
        }
        self.opens_again();
        self.watched_changed();
    }

    /// The next round to play and the playlist it comes from, none when the
    /// library has no shows. Waiting marks land first, this computer's and the
    /// phone's: a round picked without them would offer episodes that have
    /// already been watched.
    fn next_round_from_db(&self) -> DbResult<(Option<String>, Vec<RoundEntry>, usize)> {
        if let Some(home) = self.home() {
            // Read before the round, so a move meanwhile shows as stale.
            if home.standing() == Standing::Away {
                home.open();
            }
            if let Ok(now) = home.look() {
                self.settle_last_run(&now);
                self.loaded_version.store(home.version(), Ordering::SeqCst);
                self.remember(home.place());
            }
        }
        self.apply_pending()?;
        self.apply_pending_leaves();
        self.apply_inbox();
        let Some(playlist) = self.resolve_playlist()? else {
            return Ok((None, vec![], 0));
        };
        let (round, pos) = self.load_round_from_db(&playlist)?;
        if round.is_empty() {
            let round = self.compute_and_save_new_round(&playlist)?;
            return Ok((Some(playlist), round, 0));
        }
        Ok((Some(playlist), round, pos))
    }

    /// This computer's chosen playlist, or the first by name when it has never
    /// chosen one.
    fn resolve_playlist(&self) -> DbResult<Option<String>> {
        // A device that follows is on the leader's playlist, and so is one that
        // just took the lead: what it plays on from is home's place, not the
        // playlist chosen here once.
        let followed = match self.replica.offline() {
            // Offline there is one, the one the note was of.
            Some(db) => db.playlists()?.into_iter().next(),
            None => self.home().and_then(|h| match h.behind() {
                true => h.place().map(|p| p.playlist),
                false => h.followed_playlist(),
            }),
        };
        let playlist = match followed {
            Some(playlist) => Some(playlist),
            None => self.choice.resolve(&self.replica)?,
        };
        *self.playlist.lock().unwrap() = playlist.clone();
        if let (Some(name), Some(cb)) = (&playlist, &self.cb.on_playlist) {
            cb(name);
        }
        Ok(playlist)
    }

    /// The playlist the loaded round came from.
    pub fn playlist(&self) -> Option<String> {
        self.playlist.lock().unwrap().clone()
    }

    /// Hold until another playlist is chosen or the round is reloaded: this
    /// one has nothing to play.
    fn wait_for_reload(&self, seen: u64) {
        self.stop
            .wait_until(|| self.reloads.load(Ordering::SeqCst) != seen);
    }

    /// Play `name` from where it was left. The current episode's position is
    /// saved first, and its round stays in the database to resume later.
    pub fn select_playlist(&self, name: &str) -> ControlOutcome {
        if let Some(refused) = self.claim() {
            return refused;
        }
        match self.replica.playlists() {
            Ok(known) if known.iter().any(|p| p == name) => {}
            Ok(_) => {
                return ControlOutcome::noop(
                    "unknown_playlist",
                    format!("no playlist is named {name}"),
                );
            }
            Err(e) => {
                return ControlOutcome::failed(
                    "database_unavailable",
                    format!("playlists could not be read: {e}"),
                );
            }
        }
        if let Err(e) = self.choice.save(name) {
            return ControlOutcome::failed(
                "choice_not_saved",
                format!("{name} was not selected: the choice could not be saved: {e}"),
            );
        }
        if self.playlist().as_deref() == Some(name) {
            return ControlOutcome::applied("playlist_selected", format!("already playing {name}"));
        }
        self.save_resume();
        self.leave_now(LeaveReason::PlaylistSwitch);
        log::info!("playlist selected: {name}");
        self.reloads.fetch_add(1, Ordering::SeqCst);
        self.stop.wake();
        self.player.playlist_clear();
        ControlOutcome::applied("playlist_selected", format!("playing {name}"))
    }

    /// Hold at a round boundary until the database is back: the next round can
    /// only come from it. [`Runner::check_database`] ends the wait.
    fn wait_for_database(&self) {
        if let Some(cb) = &self.cb.on_status {
            cb("fetching", "waiting for home");
        }
        self.stop.wait_until(|| self.replica.is_reachable());
    }

    /// One look at the database, on the app's revision watcher: it is the only
    /// thing that notices the database going or coming back. Returns the shared
    /// revision when the database answered.
    pub fn check_database(&self) -> Option<i64> {
        let was_reachable = self.replica.is_reachable();
        let revision = self.replica.revision().ok();
        if let Some(home) = self.home() {
            if revision.is_none() {
                home.lost_touch();
            }
            // Whether the lead still stands decides what may be sent below.
            match home.standing() {
                Standing::CutOff if revision.is_some() => self.beat(),
                Standing::Away if revision.is_some() => {
                    home.open();
                }
                _ => {}
            }
        }
        if revision.is_some() && self.unsettled.load(Ordering::SeqCst) {
            // Not before the run loop has read home; it settles this first.
            self.stop.wake();
        }
        let reachable = revision.is_some();
        let seen = self.database_seen.swap(reachable, Ordering::SeqCst);
        if seen && !reachable {
            self.player.show_text(
                "Can't reach home: watched episodes are kept here until it's back",
                8000,
            );
        }
        if !reachable {
            return None;
        }
        // Another thread may have lost the database since the last look, and
        // this revision read may have just got it back, so `seen` isn't enough.
        if seen && was_reachable {
            if self.pending.count() > 0 {
                let _ = self.apply_pending();
            }
            self.apply_pending_leaves();
        } else {
            let waiting = self.pending.count();
            self.reconcile();
            self.stop.wake();
            self.player
                .show_text(&format!("Home is back, watched episodes sent: {waiting}"), 5000);
        }
        self.apply_inbox();
        let changed = {
            let mut seen = self.revision_seen.lock().unwrap();
            let changed = *seen != revision;
            *seen = revision;
            changed
        };
        if changed {
            self.refresh_watched();
        }
        self.keep_note();
        revision
    }

    /// Catch the database up with what happened while it was gone.
    fn reconcile(&self) {
        self.apply_pending_leaves();
        if self.apply_pending().is_err() {
            return;
        }
        let playing = self.inner.lock().unwrap().playing.clone();
        if let Some(cur) = playing
            && self.leads()
            && let Err(e) = self
                .replica
                .set_round_playing(&cur.episode_id, &cur.playlist)
        {
            log::warn!("could not restore the playing entry: {e}");
        }
    }

    // ── interactive controls (control-server thread) ─────────────────────
    pub fn set_pos(&self, i: usize) {
        self.inner.lock().unwrap().pos = i;
    }

    /// Where the playing episode is, also while it is loaded again.
    fn spot(&self) -> Option<f64> {
        self.player.time_pos().or_else(|| {
            let (episode_id, spot) = self.return_to.lock().unwrap().clone()?;
            let inner = self.inner.lock().unwrap();
            (inner.playing.as_ref()?.episode_id == episode_id).then_some(spot)
        })
    }

    /// How the player's reading ahead stands ([`Copier::buffered`]).
    pub fn on_buffer(&self, ahead: f64, full: bool, starving: bool) {
        self.copier.buffered(ahead, full, starving);
    }

    fn current(&self) -> Option<RoundEntry> {
        let inner = self.inner.lock().unwrap();
        let r = inner.round.as_ref()?;
        if inner.pos < r.len() {
            Some(r[inner.pos].clone())
        } else {
            None
        }
    }

    /// Skip the current episode: record it watched at the spot it was skipped
    /// from, then jump forward (I7). The spot becomes its resume position, so
    /// going back to it carries on from there (P2). The jump never waits on
    /// the NAS, and never happens with the mark unrecorded.
    pub fn skip(&self) -> ControlOutcome {
        if let Some(refused) = self.claim() {
            return refused;
        }
        let Some(cur) = self.current() else {
            self.player.skip();
            return ControlOutcome::noop("no_current_episode", "nothing is currently selected");
        };
        if self.opens_again() {
            return self.pass_unopened(&cur);
        }
        let spot = self.spot().filter(|p| *p > 1.0);
        if let Err(e) = self.record_watched(&cur, spot) {
            return ControlOutcome::failed(
                "watch_not_recorded",
                format!("{} was not skipped: {e}", cur.show_name),
            );
        }
        self.leave_now(LeaveReason::Skip);
        self.player.skip();
        let _ = self.apply_pending();
        ControlOutcome::applied("skipped", format!("skipped {}", cur.show_name))
    }

    /// Move past an episode that can't be opened. Nobody watched it, so it isn't
    /// marked: this round is done with it, and the show's next pick stays the
    /// same episode.
    fn pass_unopened(&self, cur: &RoundEntry) -> ControlOutcome {
        if let Err(e) =
            self.replica
                .update_round_entry_state(&cur.episode_id, "deferred", &cur.playlist)
        {
            log::warn!("passed entry's state not saved: {e}");
        }
        log::info!("{} ({}) passed unopened", cur.show_name, cur.episode_id);
        self.player.skip();
        ControlOutcome::applied(
            "passed_unopened",
            format!("moved past {}; it stays unwatched", cur.show_name),
        )
    }

    /// Step back to the previous entry in the current round. Navigation only:
    /// going back never marks anything watched, and replaying an already-watched
    /// entry is a no-op at its natural end (engine I3). The file's load moves
    /// `pos` and the overlay's now-playing as mpv steps back, and seeks to its
    /// resume position: a finished episode replays from the start, a skipped
    /// one carries on from where it was skipped (P2).
    pub fn previous(&self) -> ControlOutcome {
        if let Some(refused) = self.claim() {
            return refused;
        }
        if self.current().is_none() {
            return ControlOutcome::noop("no_current_episode", "nothing is currently selected");
        }
        // At the round's first entry mpv's weak step back does nothing, so
        // nothing is left.
        let at_first = matches!(&self.inner.lock().unwrap().visit, Some(v) if v.index == 0);
        if !at_first {
            self.leave_now(LeaveReason::Previous);
        }
        // On the first entry the step back does nothing, so it stands there still.
        if self.inner.lock().unwrap().pos > 0 {
            self.opens_again();
        }
        self.player.previous();
        ControlOutcome::applied("previous", "stepped back")
    }

    /// Deliberately reload the current round from `round_queue`. Manual repair
    /// removes bad queue entries in the database; this interrupts mpv so the run
    /// loop clears the in-memory playlist and rebuilds from the repaired queue.
    /// Reread the round from the database: catch up to where another computer
    /// left it, or rebuild a repaired round. The loaded round is dropped
    /// without saving its position, so the database's progress wins, and a
    /// runner waiting with nothing to play reads again. Nothing is marked
    /// watched. Needs the database: offline the loaded round keeps playing.
    pub fn reload_round(&self) -> ControlOutcome {
        if !self.replica.is_reachable() {
            return ControlOutcome::failed(
                "database_unavailable",
                "the round was not reloaded: home can't be reached",
            );
        }
        log::info!("round reload requested");
        self.leave_now(LeaveReason::RoundReload);
        // Before the interrupt, so the loaded round's status can't land first.
        if let Some(cb) = &self.cb.on_status {
            cb("fetching", "reloading the round");
        }
        self.reloads.fetch_add(1, Ordering::SeqCst);
        self.stop.wake();
        self.player.playlist_clear();
        ControlOutcome::applied(
            "round_reload_requested",
            "reloading the round",
        )
    }

    /// Defer the current show's pick: bump it locally (D1-D3, not watched), push,
    /// and jump forward.
    pub fn defer(&self) -> ControlOutcome {
        if let Some(refused) = self.claim() {
            return refused;
        }
        let Some(cur) = self.current() else {
            return ControlOutcome::noop("no_current_episode", "nothing is currently selected");
        };
        match self.replica.defer(&cur.show_id, &cur.episode_id) {
            Ok(true) => {}
            Ok(false) => {
                log::warn!("defer no-op for {:?}", cur.show_name);
                return ControlOutcome::noop(
                    "not_deferred",
                    format!("{} could not be deferred", cur.show_name),
                );
            }
            Err(e) => {
                return ControlOutcome::failed(
                    "database_unavailable",
                    format!("{} was not deferred: {e}", cur.show_name),
                );
            }
        }
        let show_name = cur.show_name.clone();
        self.inner
            .lock()
            .unwrap()
            .deferred
            .insert(cur.episode_id.clone());
        if let Err(e) =
            self.replica
                .update_round_entry_state(&cur.episode_id, "deferred", &cur.playlist)
        {
            log::warn!("deferred entry state not saved: {e}");
        }
        self.leave_now(LeaveReason::Defer);
        self.opens_again();
        self.player.skip();
        ControlOutcome::applied("deferred", format!("deferred {show_name}"))
    }

    /// Play a specific show immediately by navigating to it in the current round playlist.
    pub fn play_show(&self, show_id: &str) -> ControlOutcome {
        if let Some(refused) = self.claim() {
            return refused;
        }
        // The loaded round is mpv's playlist (M1), so this needs no database.
        let existing_pos = {
            let mut inner = self.inner.lock().unwrap();
            let stood_on = inner.pos;
            let found = inner
                .round
                .as_ref()
                .and_then(|round| round.iter().position(|e| e.show_id == show_id));
            if let Some(idx) = found {
                inner.pos = idx;
            }
            found.map(|idx| (idx, idx == stood_on))
        };

        if let Some((idx, same)) = existing_pos {
            if self.opens_again() && same {
                self.try_again();
                return ControlOutcome::applied("trying_again", "trying to open it again");
            }
            // Play Show on the show already playing leaves nothing.
            let elsewhere = matches!(&self.inner.lock().unwrap().visit, Some(v) if v.index != idx);
            if elsewhere {
                self.leave_now(LeaveReason::PlayShow);
            }
            // The selected file's load moves `playing` to it (M3).
            self.player.set_playlist_pos(idx);
            ControlOutcome::applied("playing_selected_show", format!("selected show {show_id}"))
        } else {
            log::warn!(
                "Manual play ignored: show {} is not in the current round queue",
                show_id
            );
            ControlOutcome::noop(
                "show_not_in_round",
                format!("show {show_id} is not in the current round"),
            )
        }
    }

    pub fn set_current_subtitle_track(&self, sid: &str) -> ControlOutcome {
        self.player.set_sub(sid);
        let Some(cur) = self.current() else {
            return ControlOutcome::noop("no_current_episode", "nothing is currently selected");
        };
        match self.replica.set_subtitle_track(&cur.episode_id, sid) {
            Ok(()) => ControlOutcome::applied("subtitle_updated", "subtitle track updated"),
            Err(e) => ControlOutcome::failed(
                "database_unavailable",
                format!("subtitle track changed but not saved: {e}"),
            ),
        }
    }

    pub fn set_current_audio_track(&self, aid: &str) -> ControlOutcome {
        self.player.set_audio(aid);
        let Some(cur) = self.current() else {
            return ControlOutcome::noop("no_current_episode", "nothing is currently selected");
        };
        match self.replica.set_audio_track(&cur.episode_id, aid) {
            Ok(()) => ControlOutcome::applied("audio_updated", "audio track updated"),
            Err(e) => ControlOutcome::failed(
                "database_unavailable",
                format!("audio track changed but not saved: {e}"),
            ),
        }
    }

    // ── playback callbacks (mpv event thread; keep fast + local) ─────────
    /// The player is about to open round entry `pos`, the file at `path`, and
    /// holds the load numbered `load`. True when it may open now, its file
    /// being in the watching cache; otherwise the copier releases it through
    /// [`PlayerOps::release_load`], to play from the NAS or once copied.
    pub fn on_load(&self, pos: usize, path: &str, load: u64) -> bool {
        self.copier.hold(pos, path, load)
    }

    /// The player dropped the held load numbered `load`: playback moved on
    /// before it opened, so nothing waits on its copy (contract C4).
    pub fn on_load_dropped(&self, load: u64) {
        self.copier.abandon(load);
    }

    /// The queued file at `pos` opened — mark it now-playing, note reachable
    /// media, restore its saved resume position and track choices (contract T1).
    /// Without the database the file still plays, from the start with default
    /// tracks.
    ///
    /// `pos` is the player's position read when the file loaded, not the last
    /// `playlist-pos` notification: mpv sends that notification only once its
    /// event queue is empty, so after a slow end-of-file (the watched mark going
    /// to the NAS) the load arrives first and the notified position is still
    /// the finished episode's.
    pub fn on_file_loaded(&self, pos: usize) {
        if self.inner.lock().unwrap().closed {
            log::info!("entry {pos} loaded as the window closed; not recorded as playing");
            return;
        }
        self.opens_again();
        self.set_pos(pos);
        let Some(cur) = self.current() else {
            return;
        };
        let duration = self.player.duration();
        let back_to = self.return_to.lock().unwrap().take();
        let back_to = back_to.and_then(|(id, spot)| (id == cur.episode_id).then_some(spot));
        {
            let mut inner = self.inner.lock().unwrap();
            inner.playing = Some(cur.clone());
            let unrecorded = inner.visit.replace(Visit {
                entry: cur.clone(),
                index: pos,
                duration,
            });
            if let Some(gone) = unrecorded
                && back_to.is_none()
            {
                // Every way of leaving a file records it; this one didn't.
                log::warn!(
                    "{} ({}) was left by a path that records no leave",
                    gone.entry.show_name,
                    gone.entry.episode_id
                );
            }
        }
        if self.leads()
            && let Err(e) = self
                .replica
                .set_round_playing(&cur.episode_id, &cur.playlist)
        {
            log::warn!("playing entry not saved: {e}");
        }
        let prefs = self
            .replica
            .playback_preferences(&cur.episode_id)
            .unwrap_or_default();
        // Asking mpv for a track the file lacks turns that kind off, so a
        // choice the file can't satisfy leaves its default playing.
        if let Some(sid) = prefs.subtitle_track.as_deref()
            && (sid == "no" || self.player.has_sub(sid))
        {
            self.player.set_sub(sid);
        }
        if let Some(aid) = prefs.audio_track.as_deref()
            && (aid == "no" || self.player.has_audio(aid))
        {
            self.player.set_audio(aid);
        }
        let resume = self.replica.resume_pos(&cur.episode_id);
        if let Some(pos) = back_to.or(resume.as_ref().ok().copied().flatten())
            && pos > 1.0
        {
            self.player.seek_absolute(pos);
        }
        // Offline the file plays from the start, so nothing was read to hold.
        self.inner.lock().unwrap().resume_seen = match resume {
            Ok(pos) => Some((cur.episode_id.clone(), pos.unwrap_or(0.0))),
            Err(_) => None,
        };
        self.note_due.store(true, Ordering::SeqCst);
        self.caught_up();
        if self.play_on_load.swap(false, Ordering::SeqCst) {
            self.player.set_pause(false);
        }
    }

    /// The now-playing episode reached its natural end — mark it watched (A1).
    /// Only a real EOF lands here; a load failure / skip / defer ends the file
    /// another way, so an unwatched episode is never advanced.
    pub fn on_natural_end(&self) {
        if self.inner.lock().unwrap().closed {
            return;
        }
        self.leave(LeaveReason::NaturalEnd, None, None);
        let cur = {
            let mut inner = self.inner.lock().unwrap();
            match inner.playing.take() {
                Some(c) if !inner.deferred.contains(&c.episode_id) => c,
                _ => return,
            }
        };
        if let Err(e) = self.record_watched(&cur, None) {
            log::error!("{} finished but was not recorded: {e}", cur.show_name);
            if let Some(cb) = &self.cb.on_error {
                cb(&format!(
                    "{} was not recorded as watched: {e}",
                    cur.show_name
                ));
            }
            return;
        }
        let _ = self.apply_pending();
    }

    /// Persist where this computer is: the current episode as the round's
    /// `playing` entry and its position, together ([`Replica::save_place`]).
    /// Called periodically and on window close. A position this computer
    /// already wrote or read isn't written again: a paused or idle window would
    /// otherwise put its stale place back over another computer's progress.
    pub fn save_resume(&self) {
        if self.inner.lock().unwrap().closed {
            return;
        }
        self.save_place();
    }

    /// [`Runner::save_resume`]'s write. The place is the loaded file's: its
    /// time is the player's, whatever entry mpv has been asked for since.
    fn save_place(&self) {
        if self.home().is_some() {
            return self.beat();
        }
        let Some(cur) = self.inner.lock().unwrap().playing.clone() else {
            return;
        };
        let Some(pos) = self.spot().filter(|p| *p > 1.0) else {
            return;
        };
        let unmoved = matches!(
            &self.inner.lock().unwrap().resume_seen,
            Some((ep, seen)) if *ep == cur.episode_id && (pos - seen).abs() < 1.0
        );
        if unmoved {
            return;
        }
        match self.replica.save_place(&cur.episode_id, &cur.playlist, pos) {
            Ok(()) => {
                self.inner.lock().unwrap().resume_seen = Some((cur.episode_id.clone(), pos));
            }
            Err(e) => log::debug!("resume position not saved: {e}"),
        }
    }

    /// The window is closing: save the place, then record leaving the episode.
    ///
    /// Closed first: from here on nothing writes where playback is, so a load
    /// the closing player still makes can't become the round's playing entry.
    /// On Dec 2 the playing entry moved off an unfinished episode while two
    /// computers closed for an update, and the round left it unwatched; a load
    /// after the close is the path that can do that (SHOWS-38).
    pub fn close(&self) {
        self.inner.lock().unwrap().closed = true;
        self.save_place();
        self.leave_now(LeaveReason::Close);
        if let Some(home) = self.home() {
            home.close();
        }
        self.copier.stop();
    }

    /// Entry `pos` couldn't be opened, or stopped playing at `position` in an
    /// error; `why` is mpv's word for it. The player stands on that entry, and
    /// so does the round: it is the one playing entry (M3), unwatched, and
    /// nothing after it plays until a person moves on or tries it again (A2).
    pub fn on_playback_error(&self, pos: usize, position: Option<f64>, why: &str) {
        if self.inner.lock().unwrap().closed {
            return;
        }
        let was_playing = self.inner.lock().unwrap().visit.is_some();
        self.leave(LeaveReason::PlayerError, position, None);
        self.set_pos(pos);
        self.inner.lock().unwrap().playing = None;
        let Some(cur) = self.current() else {
            log::error!("entry {pos} can't be opened, and no round has it: {why}");
            return;
        };
        if was_playing && let Some(at) = position.filter(|p| *p > 1.0) {
            *self.return_to.lock().unwrap() = Some((cur.episode_id.clone(), at));
        }
        let source = crate::nas::local(&cur.nas_absolute_path);
        let gone = self.copier.gone(pos);
        let unopened = Unopened {
            reason: match gone {
                Some(_) => crate::copier::GONE.into(),
                None => self.copier.problem(pos).unwrap_or_else(|| why.to_string()),
            },
            gone: gone.unwrap_or(0),
            episode_id: cur.episode_id.clone(),
            show_name: cur.show_name.clone(),
            local_path: cur.absolute_path.clone(),
            source_path: source.to_string_lossy().into_owned(),
        };
        log::error!(
            "playback stands on {} ({}), entry {pos}: {} (mpv: {why}); here: {}; NAS: {}",
            cur.show_name,
            cur.episode_id,
            unopened.reason,
            unopened.local_path,
            unopened.source_path
        );
        self.inner.lock().unwrap().unopened = Some(unopened.clone());
        // Stopped is paused, so every Play button offers to play.
        if !self.player.paused() {
            self.inner.lock().unwrap().was_playing = true;
            self.player.set_pause(true);
        }
        if let Some(cb) = &self.cb.on_unopened {
            cb(Some(&unopened));
        }
        if self.leads()
            && let Err(e) = self
                .replica
                .set_round_playing(&cur.episode_id, &cur.playlist)
        {
            log::warn!("playing entry not saved: {e}");
        }
    }

    /// A person asks for the episode playback stands on once more.
    fn try_again(&self) {
        let pos = self.inner.lock().unwrap().pos;
        self.copier.download_again(pos);
        self.player.retry_load();
    }

    /// Playback no longer stands on an episode it couldn't open. True when it
    /// did until now.
    fn opens_again(&self) -> bool {
        let (stood, was_playing) = {
            let mut inner = self.inner.lock().unwrap();
            let stood = inner.unopened.take().is_some();
            (stood, std::mem::take(&mut inner.was_playing))
        };
        if was_playing {
            self.player.set_pause(false);
        }
        if stood && let Some(cb) = &self.cb.on_unopened {
            cb(None);
        }
        stood
    }

    /// Record leaving the loaded episode from a control, where the player
    /// still holds it: its position and length are read now.
    fn leave_now(&self, reason: LeaveReason) {
        self.leave(reason, self.spot(), self.player.duration());
    }

    /// Record that playback left the loaded episode (contract "Leaves"), at
    /// most once per load: nothing loaded, or a load already left, records
    /// nothing. A natural end is left at its length. The leave goes through
    /// the local list first, so an outage keeps it, and never holds playback:
    /// if the list can't be written it goes straight to the database, and
    /// only if that fails too is it lost, at error level in the log.
    fn leave(&self, reason: LeaveReason, position: Option<f64>, duration: Option<f64>) {
        let Some(visit) = self.inner.lock().unwrap().visit.take() else {
            return;
        };
        let duration = duration.or(visit.duration);
        let position = match reason {
            LeaveReason::NaturalEnd => duration.or(position),
            _ => position,
        };
        let entry = visit.entry;
        let leave = PlaybackLeave {
            id: uuid::Uuid::new_v4().to_string(),
            episode_id: entry.episode_id,
            show_id: entry.show_id,
            relative_path: entry.relative_path,
            playlist: entry.playlist,
            position,
            duration,
            reason,
            computer: self.leaves.computer().to_string(),
            left_at: chrono::Utc::now().to_rfc3339(),
        };
        log::info!(
            "left {} ({}) at {position:?} of {duration:?}: {}",
            entry.show_name,
            leave.episode_id,
            reason.as_str()
        );
        if let Err(e) = self.leaves.pending().add(&leave) {
            log::error!("leave could not wait locally: {e}");
            if let Err(e) = self.replica.record_leave(&leave) {
                log::error!("leave lost: {leave:?}: {e}");
            }
            return;
        }
        self.database_changed();
        self.apply_pending_leaves();
    }

    /// Land every waiting leave in the database. Safe to repeat: a leave
    /// already there is not added again.
    fn apply_pending_leaves(&self) {
        if self.leaves.count() == 0 || self.holds() {
            return;
        }
        if let Err(e) = self
            .leaves
            .pending()
            .flush(|leave| self.replica.record_leave(leave))
        {
            log::debug!("leaves wait for the database: {e}");
        }
        self.database_changed();
    }

    fn load_round_from_db(&self, playlist: &str) -> DbResult<(Vec<RoundEntry>, usize)> {
        let raw = self.replica.get_round_queue()?;
        let mut round = Vec::new();
        let mut states = Vec::new();

        for (ep_id, show_id, play_order, state, queued_in, _updated_at, _dirty) in raw {
            if queued_in != playlist {
                continue;
            }
            // A show moved to another playlist since this round began has left it.
            let Some(show) = self
                .replica
                .show(&show_id)?
                .filter(|s| s.playlist == playlist)
            else {
                continue;
            };
            let Some(ep) = show.episodes.iter().find(|e| e.id == ep_id) else {
                continue;
            };
            let nas_absolute_path = crate::ordering::join_path(&show.root_path, &ep.relative_path);
            let absolute_path = local_path(
                &self.watching.dir,
                &show.playlist,
                &show.name,
                &ep.relative_path,
            )
            .to_string_lossy()
            .into_owned();

            let entry = RoundEntry {
                show_id: show.id.clone(),
                show_name: show.name.clone(),
                episode_id: ep.id.clone(),
                absolute_path,
                nas_absolute_path,
                relative_path: ep.relative_path.clone(),
                order_value: play_order as u32,
                playlist: show.playlist.clone(),
                position: ep.position,
                watched: ep.watched_at.is_some(),
            };

            states.push(state);
            round.push(entry);
        }

        // Resume where playback last was, even on an already-watched episode;
        // a round with nothing playing starts at its first pending entry.
        Ok(
            match engine::resume_index(states.iter().map(String::as_str)) {
                Some(pos) => (round, pos),
                None => (vec![], 0),
            },
        )
    }

    fn compute_and_save_new_round(&self, playlist: &str) -> DbResult<Vec<RoundEntry>> {
        // Offline, the folders and the library they'd join are both at home.
        if !self.is_offline() {
            self.take_in_new_files(playlist)?;
        }
        let round = self.fetch_round(playlist)?;
        if self.home().is_some_and(|h| !h.leads()) {
            // Only the leader writes a round. This one shows, and is drawn again
            // and written once play makes this device lead.
            self.loaded_version.store(u64::MAX, Ordering::SeqCst);
        } else if !round.is_empty() {
            let entries: Vec<(String, String, i32, String)> = round
                .iter()
                .enumerate()
                .map(|(i, r)| {
                    (
                        r.episode_id.clone(),
                        r.show_id.clone(),
                        i as i32,
                        "pending".to_string(),
                    )
                })
                .collect();
            let now = chrono::Utc::now().to_rfc3339();
            self.replica.save_round_queue(playlist, &entries, &now)?;
        }
        Ok(round)
    }

    /// Before a round is drawn, each show on `playlist` kept when finished
    /// takes in the files new to its folder (K2), so a film dropped into
    /// Movies joins the next round. An unreachable folder scans empty and
    /// adds nothing.
    fn take_in_new_files(&self, playlist: &str) -> DbResult<()> {
        for show in self.replica.active_shows(playlist)? {
            if !show.kept_when_finished {
                continue;
            }
            let others = self.replica.other_show_roots(&show.id)?;
            let found = crate::scan::scan_show(&show.root_path, &others);
            let added = self.replica.take_in_new_files(&show.id, &found)?;
            if added > 0 {
                log::info!(
                    "round: {} took in {added} new file(s) from {}",
                    show.name,
                    show.root_path
                );
            }
        }
        Ok(())
    }

    // ── round build / advance (all local; sync is best-effort) ───────────
    fn fetch_round(&self, playlist: &str) -> DbResult<Vec<RoundEntry>> {
        let shows = self.replica.active_shows(playlist)?;
        Ok(round_entries(&self.watching.dir, &shows))
    }

    /// The round that will follow `round` in `playlist`, as far as it can be
    /// told now: the next round with every entry of `round` counted watched.
    /// The copier copies its first entries ahead of the round's end; it is
    /// never saved, and the real next round is computed when this one ends.
    fn project_next_round(
        &self,
        playlist: &str,
        round: &[RoundEntry],
    ) -> DbResult<Vec<RoundEntry>> {
        let mut shows = self.replica.active_shows(playlist)?;
        let in_round: HashSet<&str> = round.iter().map(|e| e.episode_id.as_str()).collect();
        for show in &mut shows {
            for ep in &mut show.episodes {
                if in_round.contains(ep.id.as_str()) && ep.watched_at.is_none() {
                    ep.watched_at = Some("projected".into());
                }
            }
        }
        Ok(round_entries(&self.watching.dir, &shows))
    }

    /// Durably note that `entry` was watched, left at `spot` seconds by a skip
    /// or played to its end (`None`). On `Ok` the mark can't be lost, whatever
    /// the database is doing; [`Runner::apply_pending`] lands it.
    fn record_watched(&self, entry: &RoundEntry, spot: Option<f64>) -> std::io::Result<()> {
        let recorded = self.pending.add(&PendingWatch {
            show_id: entry.show_id.clone(),
            episode_id: entry.episode_id.clone(),
            playlist: entry.playlist.clone(),
            watched_at: chrono::Utc::now().to_rfc3339(),
            resume_pos: spot,
        });
        if recorded.is_ok() {
            self.note_watched(&entry.episode_id);
        }
        self.database_changed();
        recorded
    }

    /// Land every waiting mark in the database. Safe to repeat and to run on
    /// two computers: an episode already watched stays as it is (I3).
    fn apply_pending(&self) -> DbResult<()> {
        if self.holds() {
            return Ok(());
        }
        let mut result = AdvanceResult::default();
        let mut applied = false;
        let outcome = self.pending.flush(|watch| {
            let landed = self.commit_watch(watch)?;
            result.advanced_count += landed.advanced_count;
            result.removed_shows.extend(landed.removed_shows);
            applied = true;
            Ok(())
        });
        if applied && let Some(cb) = &self.cb.on_advance {
            cb(&result);
        }
        self.database_changed();
        outcome.map(|_| ())
    }

    fn commit_watch(&self, watch: &PendingWatch) -> DbResult<AdvanceResult> {
        let (advanced_count, removed_ids) = watch.commit(&self.replica)?;
        Ok(AdvanceResult {
            advanced_count,
            removed_shows: self.removed_shows(&removed_ids)?,
        })
    }

    /// The overlay's "just finished" reveal for each tombstoned show.
    fn removed_shows(&self, show_ids: &[String]) -> DbResult<Vec<RemovedShow>> {
        let mut removed_shows = Vec::new();
        for sid in show_ids {
            let v = self.replica.reveal(sid)?;
            let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
            removed_shows.push(RemovedShow {
                id: s("id"),
                name: s("name"),
                date_added: s("date_added"),
                last_played_at: s("last_played_at"),
            });
        }
        Ok(removed_shows)
    }

    /// Land what the phone sent (see "Inbox" in the contract): every complete
    /// file in the inbox folder, oldest first. A computer without an inbox
    /// does nothing. Its outcome goes to the status feed; a failure leaves the
    /// files where they are for the next look and never holds playback.
    fn apply_inbox(&self) {
        // Offline, a mark applied would leave the inbox without reaching home.
        let Some(inbox) = self.inbox.as_ref().filter(|_| !self.is_offline()) else {
            return;
        };
        let report = inbox.apply(&self.replica);
        if report.advanced_count > 0 || !report.removed_shows.is_empty() {
            let removed_shows = self
                .removed_shows(&report.removed_shows)
                .unwrap_or_else(|e| {
                    log::warn!("finished shows could not be read for the reveal: {e}");
                    Vec::new()
                });
            if let Some(cb) = &self.cb.on_advance {
                cb(&AdvanceResult {
                    advanced_count: report.advanced_count,
                    removed_shows,
                });
            }
        }
        self.database_changed();
    }

    fn database_changed(&self) {
        if let Some(cb) = &self.cb.on_database {
            cb();
        }
    }

    /// Make the watching cache ready for `playlist`'s `round`, starting at
    /// `pos`: delete what else is in the playlist's folder (keeping a round
    /// file's part-done copy, and the projected next round's files) and a
    /// folder whose playlist no longer exists, then hand the round and the
    /// next one to the copier. Nothing here waits for a copy: the copier settles
    /// where each episode's load opens from.
    fn load_cache(&self, playlist: &str, round: &[RoundEntry], pos: usize) {
        let ahead = match self.project_next_round(playlist, round) {
            Ok(ahead) => ahead,
            Err(e) => {
                log::warn!(
                    "the next round couldn't be projected, so none of it is copied yet: {e}"
                );
                Vec::new()
            }
        };
        let base_dir = self.watching.dir.clone();
        let playlist_dir = playlist_cache_dir(&base_dir, playlist);
        let mut keep = std::collections::HashSet::new();
        for entry in round.iter().chain(&ahead) {
            let local = std::path::PathBuf::from(&entry.absolute_path);
            keep.insert(comparable_path_key(&crate::copier::partial_path(&local)));
            keep.insert(comparable_path_key(&local));
        }
        // What Shows is about to delete it takes off its record first.
        self.watching
            .downloads
            .forget(|p| p.starts_with(&playlist_dir) && !keep.contains(&comparable_path_key(p)));
        if playlist_dir.is_dir() {
            prune_unused_files(&playlist_dir, &keep);
        }
        match self.replica.playlists() {
            Ok(playlists) => prune_unknown_playlists(&self.watching, &playlists),
            Err(e) => log::warn!("playlists unreadable; old playlist folders kept: {e}"),
        }
        let item = |entry: &RoundEntry| CopyItem {
            episode_id: entry.episode_id.clone(),
            show_name: entry.show_name.clone(),
            source: crate::nas::local(&entry.nas_absolute_path),
            local: std::path::PathBuf::from(&entry.absolute_path),
        };
        log::info!(
            "cache: playlist={playlist} round_entries={} next_round_entries={} start={pos} dir={:?}",
            round.len(),
            ahead.len(),
            playlist_dir
        );
        self.copier.set_round(Plan {
            round: round.iter().map(item).collect(),
            ahead: ahead.iter().map(item).collect(),
            pos,
        });
    }

    /// The loaded round's watched episodes changed: tell the overlay.
    fn watched_changed(&self) {
        if let Some(cb) = &self.cb.on_watched {
            cb(&self.round_watched());
        }
    }

    /// Every watched episode of the loaded round, by ID.
    pub fn round_watched(&self) -> Vec<String> {
        let inner = self.inner.lock().unwrap();
        inner
            .round
            .iter()
            .flatten()
            .filter(|e| inner.watched.contains(&e.episode_id))
            .map(|e| e.episode_id.clone())
            .collect()
    }

    /// Reread which of the loaded round's episodes are watched: another
    /// computer's marks, or one undone by Mark Unwatched, land here. A mark
    /// still waiting in this computer's pending list stays watched.
    fn refresh_watched(&self) {
        let ids: Vec<String> = {
            let inner = self.inner.lock().unwrap();
            inner
                .round
                .iter()
                .flatten()
                .map(|e| e.episode_id.clone())
                .collect()
        };
        if ids.is_empty() {
            return;
        }
        let mut watched = match self.replica.watched_among(&ids) {
            Ok(watched) => watched,
            Err(e) => {
                log::debug!("watched marks not reread: {e}");
                return;
            }
        };
        watched.extend(
            self.pending
                .entries()
                .into_iter()
                .map(|w| w.episode_id)
                .filter(|id| ids.contains(id)),
        );
        {
            let mut inner = self.inner.lock().unwrap();
            if inner.watched == watched {
                return;
            }
            inner.watched = watched;
        }
        self.watched_changed();
    }

    /// `episode_id` was just marked watched here.
    fn note_watched(&self, episode_id: &str) {
        let added = self
            .inner
            .lock()
            .unwrap()
            .watched
            .insert(episode_id.to_string());
        if added {
            self.watched_changed();
        }
    }
}

/// The round `shows` give: each show's next episode, in round order (I1).
fn round_entries(watching: &std::path::Path, shows: &[engine::Show]) -> Vec<RoundEntry> {
    let ordered = engine::next_round(shows);
    let name_by: std::collections::HashMap<&str, &str> = shows
        .iter()
        .map(|s| (s.id.as_str(), s.name.as_str()))
        .collect();
    let pl_by: std::collections::HashMap<&str, &str> = shows
        .iter()
        .map(|s| (s.id.as_str(), s.playlist.as_str()))
        .collect();
    let mut ep_pos_by = std::collections::HashMap::new();
    let mut ep_rel_path_by = std::collections::HashMap::new();
    for s in shows {
        for ep in &s.episodes {
            ep_pos_by.insert(ep.id.as_str(), ep.position);
            ep_rel_path_by.insert(ep.id.as_str(), ep.relative_path.as_str());
        }
    }
    ordered
        .iter()
        .map(|o| {
            let position = ep_pos_by
                .get(o.episode_id.as_str())
                .copied()
                .expect("episode position must exist");
            let relative_path = ep_rel_path_by
                .get(o.episode_id.as_str())
                .copied()
                .expect("relative path must exist")
                .to_string();
            let nas_absolute_path = o.absolute_path.clone();
            let show_name = name_by
                .get(o.show_id.as_str())
                .copied()
                .expect("show name must exist")
                .to_string();
            let playlist = pl_by
                .get(o.show_id.as_str())
                .copied()
                .expect("playlist must exist")
                .to_string();
            let absolute_path = local_path(watching, &playlist, &show_name, &relative_path)
                .to_string_lossy()
                .into_owned();
            RoundEntry {
                show_name,
                playlist,
                show_id: o.show_id.clone(),
                episode_id: o.episode_id.clone(),
                absolute_path,
                nas_absolute_path,
                relative_path,
                order_value: o.order_value,
                position,
                watched: false,
            }
        })
        .collect()
}

/// Delete everything directly in the watching cache that is not a current
/// playlist's folder: a removed playlist's round, or anything left at the top.
fn prune_unknown_playlists(watching: &Watching, playlists: &[String]) {
    let base = watching.dir.as_path();
    let keep: std::collections::HashSet<String> = playlists
        .iter()
        .map(|p| comparable_path_key(&playlist_cache_dir(base, p)))
        .collect();
    let Ok(entries) = std::fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if keep.contains(&comparable_path_key(&path)) {
            continue;
        }
        log::info!("Pruning cache of no current playlist: {:?}", path);
        watching.downloads.forget(|p| p.starts_with(&path));
        let removed = if path.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        if let Err(e) = removed {
            log::warn!("could not prune {:?}: {e}", path);
        }
    }
}

fn prune_unused_files(dir: &std::path::Path, active_paths: &std::collections::HashSet<String>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) => {
            log::warn!("could not look for old files in {dir:?}: {e}");
            return;
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            prune_unused_files(&path, active_paths);
            // If directory is now empty, delete it
            if let Ok(mut rd) = std::fs::read_dir(&path)
                && rd.next().is_none()
            {
                let _ = std::fs::remove_dir(&path);
            }
        } else if path.is_file() {
            let cmp_path = comparable_path_key(&path);
            if !active_paths.contains(&cmp_path) {
                log::info!("Pruning old show file: {:?}", path);
                if let Err(e) = std::fs::remove_file(&path) {
                    log::warn!("could not prune {path:?}: {e}");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{Episode, Show};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct FakePlayer {
        skips: AtomicUsize,
        prevs: AtomicUsize,
        clears: AtomicUsize,
        reloads: AtomicUsize,
        retries: AtomicUsize,
        held_still: AtomicBool,
        time: Mutex<Option<f64>>,
        length: Mutex<Option<f64>>,
        seeked: Mutex<Option<f64>>,
        sub: Mutex<Option<String>>,
        audio: Mutex<Option<String>>,
        /// How many tracks of each kind the file has; any number until set.
        track_count: Mutex<Option<usize>>,
        playlist_pos: Mutex<Option<usize>>,
        /// The start entry of the last round loaded.
        started_at: Mutex<Option<usize>>,
        on_wait: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    }
    impl FakePlayer {
        fn set_on_wait(&self, f: Box<dyn Fn() + Send + Sync>) {
            *self.on_wait.lock().unwrap() = Some(f);
        }
        fn has_track(&self, id: &str) -> bool {
            let count = *self.track_count.lock().unwrap();
            count.is_none_or(|n| id.parse::<usize>().is_ok_and(|id| id <= n))
        }
    }
    impl PlayerOps for FakePlayer {
        fn load_round(&self, _paths: &[&str], start: usize) {
            *self.started_at.lock().unwrap() = Some(start);
        }
        fn playlist_clear(&self) {
            self.clears.fetch_add(1, Ordering::SeqCst);
        }
        fn show_text(&self, _t: &str, _d: i64) {}
        fn skip(&self) {
            self.skips.fetch_add(1, Ordering::SeqCst);
        }
        fn previous(&self) {
            self.prevs.fetch_add(1, Ordering::SeqCst);
        }
        fn set_pause(&self, paused: bool) {
            self.held_still.store(paused, Ordering::SeqCst);
        }
        fn paused(&self) -> bool {
            self.held_still.load(Ordering::SeqCst)
        }
        fn time_pos(&self) -> Option<f64> {
            *self.time.lock().unwrap()
        }
        fn duration(&self) -> Option<f64> {
            *self.length.lock().unwrap()
        }
        fn seek_absolute(&self, seconds: f64) {
            *self.seeked.lock().unwrap() = Some(seconds);
        }
        fn set_sub(&self, sid: &str) {
            *self.sub.lock().unwrap() = Some(sid.to_string());
        }
        fn set_audio(&self, aid: &str) {
            *self.audio.lock().unwrap() = Some(aid.to_string());
        }
        fn has_sub(&self, sid: &str) -> bool {
            self.has_track(sid)
        }
        fn has_audio(&self, aid: &str) -> bool {
            self.has_track(aid)
        }
        fn release_load(&self, _load: u64, _direct: Option<Direct>) {}
        fn reload_current(&self) {
            self.reloads.fetch_add(1, Ordering::SeqCst);
        }
        fn retry_load(&self) {
            self.retries.fetch_add(1, Ordering::SeqCst);
        }
        fn set_playlist_pos(&self, idx: usize) {
            *self.playlist_pos.lock().unwrap() = Some(idx);
        }
        fn wait_for_round_end(&self, _stop: &StopFlag) -> Result<(), PlayerShutdown> {
            if let Some(f) = self.on_wait.lock().unwrap().as_ref() {
                f();
            }
            Ok(())
        }
    }

    fn show(sid: &str, playlist: &str, eps: &[&str]) -> Show {
        Show {
            id: sid.into(),
            playlist: playlist.into(),
            name: sid.into(),
            root_path: format!("D:\\{sid}"),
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
        }
    }

    fn replica(shows: &[Show]) -> Arc<Replica> {
        let r = Arc::new(Replica::new(":memory:"));
        r.seed_test_shows(shows);
        r
    }

    fn watched(r: &Replica, episode_id: &str) -> Option<String> {
        for sid in ["s1", "s2"] {
            if let Some(s) = r.show(sid).unwrap() {
                for e in s.episodes {
                    if e.id == episode_id {
                        return e.watched_at;
                    }
                }
            }
        }
        None
    }

    fn runner(
        r: Arc<Replica>,
        player: Arc<dyn PlayerOps>,
        playlist: &str,
        stop: Arc<StopFlag>,
        cb: Callbacks,
    ) -> Arc<Runner> {
        Arc::new(Runner::new(
            r,
            pending(),
            leave_log(),
            player,
            Arc::new(PlaylistChoice::in_memory(Some(playlist))),
            stop,
            watching(),
            cb,
        ))
    }

    /// A watching cache of a test's own.
    fn watching() -> Watching {
        static DIR: std::sync::LazyLock<tempfile::TempDir> =
            std::sync::LazyLock::new(|| tempfile::tempdir().unwrap());
        let own = DIR.path().join(uuid::Uuid::new_v4().to_string());
        Watching::new(own.join("cache"), own.join("downloads"))
    }

    fn leave_log() -> Arc<LeaveLog> {
        static DIR: std::sync::LazyLock<tempfile::TempDir> =
            std::sync::LazyLock::new(|| tempfile::tempdir().unwrap());
        Arc::new(LeaveLog::new(
            crate::pending::PendingList::open(
                DIR.path().join(format!("{}.jsonl", uuid::Uuid::new_v4())),
            ),
            "TESTPC",
        ))
    }

    fn pending() -> Arc<PendingWatches> {
        static DIR: std::sync::LazyLock<tempfile::TempDir> =
            std::sync::LazyLock::new(|| tempfile::tempdir().unwrap());
        Arc::new(PendingWatches::open(
            DIR.path().join(format!("{}.jsonl", uuid::Uuid::new_v4())),
        ))
    }

    /// A database on disk, so a test can take it away and bring it back.
    struct Nas {
        dir: tempfile::TempDir,
    }

    impl Nas {
        fn new() -> Nas {
            Nas {
                dir: tempfile::tempdir().unwrap(),
            }
        }
        fn path(&self) -> std::path::PathBuf {
            self.dir.path().join("shows.db")
        }
        fn replica(&self, shows: &[Show]) -> Arc<Replica> {
            let r = Arc::new(Replica::new(self.path().to_str().unwrap()));
            r.seed_test_shows(shows);
            r
        }
        fn go_down(&self, r: &Replica) {
            r.drop_connection_for_test();
            std::fs::rename(self.path(), self.dir.path().join("away.db")).unwrap();
        }
        fn come_back(&self) {
            std::fs::rename(self.dir.path().join("away.db"), self.path()).unwrap();
        }
    }

    fn set_round(runner: &Runner) {
        let round = runner.fetch_round("nelson").unwrap();
        runner.inner.lock().unwrap().round = Some(round);
    }

    fn play_sim(runner: &Runner, i: usize) {
        runner.on_file_loaded(i);
        runner.on_natural_end();
    }

    // ── interactive controls ─────────────────────────────────────────
    #[test]
    fn skip_advances_current_locally() {
        let r = replica(&[show("s1", "nelson", &["a", "b"])]);
        let p = Arc::new(FakePlayer::default());
        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        set_round(&run);
        run.set_pos(0);
        let cur = run.current().unwrap();
        let outcome = run.skip();
        assert!(outcome.ok());
        assert_eq!(outcome.status(), "skipped");
        assert_eq!(p.skips.load(Ordering::SeqCst), 1);
        assert!(watched(&r, &cur.episode_id).is_some());
    }

    #[test]
    fn a_skip_partway_keeps_the_spot_and_going_back_resumes_there() {
        let r = replica(&[
            show("s1", "nelson", &["a", "b"]),
            show("s2", "nelson", &["c"]),
        ]);
        let p = Arc::new(FakePlayer::default());
        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        set_round(&run);
        run.on_file_loaded(0);
        let skipped = run.current().unwrap();
        *p.time.lock().unwrap() = Some(612.0);

        assert!(run.skip().ok());
        assert!(watched(&r, &skipped.episode_id).is_some());
        assert_eq!(r.resume_pos(&skipped.episode_id).unwrap(), Some(612.0));

        // mpv moves on to the next entry, then 'previous' steps back to it.
        run.on_file_loaded(1);
        *p.seeked.lock().unwrap() = None;
        assert!(run.previous().ok());
        assert_eq!(p.prevs.load(Ordering::SeqCst), 1);
        run.on_file_loaded(0);
        assert_eq!(*p.seeked.lock().unwrap(), Some(612.0));
    }

    #[test]
    fn a_skip_partway_through_a_rewatch_keeps_the_new_spot() {
        let r = replica(&[
            show("s1", "nelson", &["a", "b"]),
            show("s2", "nelson", &["c"]),
        ]);
        let p = Arc::new(FakePlayer::default());
        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        set_round(&run);
        let cur = run.current().unwrap();
        run.on_file_loaded(0);
        *p.time.lock().unwrap() = Some(300.0);
        run.skip();

        // Back to it, watched further, and skipped again.
        run.on_file_loaded(0);
        *p.time.lock().unwrap() = Some(900.0);
        assert!(run.skip().ok());

        assert_eq!(r.resume_pos(&cur.episode_id).unwrap(), Some(900.0));
        assert_eq!(r.show_history(&cur.show_id).unwrap().len(), 1);
    }

    #[test]
    fn a_natural_end_still_replays_from_the_start() {
        let r = replica(&[
            show("s1", "nelson", &["a", "b"]),
            show("s2", "nelson", &["c"]),
        ]);
        let p = Arc::new(FakePlayer::default());
        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        set_round(&run);
        let cur = run.current().unwrap();
        run.on_file_loaded(0);
        *p.time.lock().unwrap() = Some(1290.0);
        run.save_resume();
        assert_eq!(r.resume_pos(&cur.episode_id).unwrap(), Some(1290.0));

        run.on_natural_end();
        assert!(watched(&r, &cur.episode_id).is_some());
        assert_eq!(r.resume_pos(&cur.episode_id).unwrap(), None);

        *p.seeked.lock().unwrap() = None;
        run.on_file_loaded(0);
        assert_eq!(*p.seeked.lock().unwrap(), None);
    }

    #[test]
    fn defer_bumps_without_watching() {
        let r = replica(&[show("s1", "nelson", &["a", "b"])]);
        let p = Arc::new(FakePlayer::default());
        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        set_round(&run);
        run.set_pos(0);
        let cur = run.current().unwrap();
        let outcome = run.defer();
        assert!(outcome.ok());
        assert_eq!(outcome.status(), "deferred");
        let ep = r
            .show("s1")
            .unwrap()
            .unwrap()
            .episodes
            .into_iter()
            .find(|e| e.id == cur.episode_id)
            .unwrap();
        assert!(ep.watched_at.is_none() && ep.position == 2);
        assert!(run.inner.lock().unwrap().deferred.contains(&cur.episode_id));
        assert_eq!(p.skips.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn previous_steps_back_without_watching() {
        let r = replica(&[show("s1", "nelson", &["a", "b"])]);
        let p = Arc::new(FakePlayer::default());
        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        set_round(&run);
        run.set_pos(0);
        let cur = run.current().unwrap();
        let outcome = run.previous();
        assert!(outcome.ok());
        assert_eq!(outcome.status(), "previous");
        assert_eq!(p.prevs.load(Ordering::SeqCst), 1);
        // navigation only — stepping back marks nothing watched
        assert!(watched(&r, &cur.episode_id).is_none());
    }

    #[test]
    fn an_episodes_copy_goes_in_its_playlists_folder_of_the_cache_given() {
        let base = std::path::Path::new("cache");
        assert_eq!(
            local_path(base, "nelson and corrina", "Dr. Katz", "S01\\E01.mkv"),
            base.join("nelson and corrina")
                .join("Dr. Katz")
                .join("S01")
                .join("E01.mkv")
        );
    }

    #[test]
    fn playlist_folders_are_valid_windows_names() {
        let base = std::path::Path::new("cache");
        assert_eq!(playlist_cache_dir(base, "a/b:c?"), base.join("a_b_c_"));
        assert_eq!(
            playlist_cache_dir(base, "trailing. "),
            base.join("trailing")
        );
        assert_eq!(playlist_cache_dir(base, ""), base.join("_"));
    }

    #[test]
    fn one_playlists_prune_keeps_every_other_playlists_files() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let playlists = ["background".to_string(), "interesting".to_string()];
        let background = playlist_cache_dir(base, "background");
        let interesting = playlist_cache_dir(base, "interesting")
            .join("Show")
            .join("E01.mkv");
        let background_old = background.join("Show").join("old.mkv");
        let background_now = background.join("Show").join("now.mkv");
        let removed_playlist = playlist_cache_dir(base, "gone")
            .join("Show")
            .join("E01.mkv");
        let loose = base.join("loose.mkv");
        for file in [
            &interesting,
            &background_old,
            &background_now,
            &removed_playlist,
        ] {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, b"x").unwrap();
        }
        std::fs::write(&loose, b"x").unwrap();

        // background's round loads, and only now.mkv is in it.
        prune_unused_files(
            &background,
            &std::collections::HashSet::from([comparable_path_key(&background_now)]),
        );
        prune_unknown_playlists(
            &Watching::new(base.into(), base.with_extension("record")),
            &playlists,
        );

        assert!(interesting.exists());
        assert!(background_now.exists());
        assert!(!background_old.exists());
        assert!(!playlist_cache_dir(base, "gone").exists());
        assert!(!loose.exists());
    }

    #[cfg(windows)]
    #[test]
    fn comparable_path_key_normalizes_windows_case() {
        let upper =
            comparable_path_key(std::path::Path::new(r"D:\Downloads\Watching\Show\E01.mkv"));
        let lower =
            comparable_path_key(std::path::Path::new(r"d:\downloads\watching\show\e01.mkv"));

        assert_eq!(upper, lower);
    }

    #[cfg(windows)]
    #[test]
    fn comparable_path_key_normalizes_verbatim_windows_prefix() {
        let normal =
            comparable_path_key(std::path::Path::new(r"D:\Downloads\Watching\Show\E01.mkv"));
        let verbatim = comparable_path_key(std::path::Path::new(
            r"\\?\D:\Downloads\Watching\Show\E01.mkv",
        ));

        assert_eq!(normal, verbatim);
    }

    #[test]
    fn prune_keeps_file_marked_active_before_it_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let active_file = base.join("Show").join("S01").join("E01.mkv");
        let stale_file = base.join("Stale").join("old.mkv");

        let active_key = comparable_path_key(&active_file);
        std::fs::create_dir_all(active_file.parent().unwrap()).unwrap();
        std::fs::write(&active_file, b"active").unwrap();
        std::fs::create_dir_all(stale_file.parent().unwrap()).unwrap();
        std::fs::write(&stale_file, b"stale").unwrap();

        prune_unused_files(base, &std::collections::HashSet::from([active_key]));

        assert!(active_file.exists());
        assert!(!stale_file.exists());
    }

    #[test]
    fn comparable_path_key_is_stable_across_file_existence() {
        // The key must not change once the file is created: prune records the
        // "active" key before a round file is synced, then recomputes it while
        // walking the cache after it exists. If those differ, the just-synced
        // file is deleted as "unused" — the real defect behind the Windows-only
        // CI failure (canonicalize() resolves 8.3 short names only once on disk).
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Show").join("S01");
        std::fs::create_dir_all(&dir).unwrap();
        // A redundant ".." so a bare canonicalize() (once the file exists) would
        // resolve to a different string than the raw form used before it exists.
        let file = dir.join("..").join("S01").join("E01.mkv");

        let before = comparable_path_key(&file);
        std::fs::write(&file, b"x").unwrap();
        let after = comparable_path_key(&file);

        assert_eq!(before, after);
    }

    #[test]
    fn round_entry_contains_nas_and_relative_paths() {
        let r = replica(&[show("s1", "nelson", &["ep-a"])]);
        let p = Arc::new(FakePlayer::default());

        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        let round = run.fetch_round("nelson").unwrap();

        assert_eq!(round.len(), 1);
        let entry = &round[0];
        assert_eq!(entry.show_name, "s1");
        assert_eq!(entry.relative_path, "ep-a.mkv");
        assert_eq!(entry.nas_absolute_path, r"D:\s1\ep-a.mkv");
        let expected_suffix = std::path::Path::new("s1")
            .join("ep-a.mkv")
            .to_string_lossy()
            .into_owned();
        assert!(entry.absolute_path.ends_with(&expected_suffix));
    }

    #[test]
    fn no_round_is_safe() {
        let r = replica(&[show("s1", "nelson", &["a"])]);
        let p = Arc::new(FakePlayer::default());
        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        run.defer(); // no round in progress -> no-op
        run.skip(); // skip still nudges the player
        assert_eq!(p.skips.load(Ordering::SeqCst), 1);
        assert!(
            r.show("s1").unwrap().unwrap().episodes[0]
                .watched_at
                .is_none()
        );
    }

    #[test]
    fn controls_report_noop_without_current_round() {
        let r = replica(&[show("s1", "nelson", &["a"])]);
        let p = Arc::new(FakePlayer::default());
        let run = runner(r, p, "nelson", StopFlag::new(), Callbacks::default());

        assert_eq!(run.defer().status(), "no_current_episode");
        assert_eq!(run.previous().status(), "no_current_episode");
        assert_eq!(run.play_show("s1").status(), "show_not_in_round");
    }

    #[test]
    fn reload_round_interrupts_player_so_loop_can_rebuild_from_queue() {
        let r = replica(&[show("s1", "nelson", &["a"])]);
        let p = Arc::new(FakePlayer::default());
        let run = runner(
            r,
            p.clone(),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );

        let outcome = run.reload_round();

        assert!(outcome.ok());
        assert_eq!(outcome.status(), "round_reload_requested");
        assert_eq!(p.clears.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_reload_reads_again_when_the_playlist_had_nothing_to_play() {
        // Everything was watched here; another computer then marks the show
        // unwatched. Catching up reads the round again without a restart.
        let r = replica(&[show("s1", "nelson", &["a"])]);
        r.mark_show_watched("s1").unwrap();
        let stop = StopFlag::new();
        let (drained_tx, drained) = std::sync::mpsc::channel();
        let drained_tx = Mutex::new(drained_tx);
        let played = Arc::new(Mutex::new(None));
        let (p2, stop2) = (played.clone(), stop.clone());
        let cb = Callbacks {
            on_drained: Some(Box::new(move || {
                drained_tx.lock().unwrap().send(()).unwrap()
            })),
            on_round: Some(Box::new(move |round, pos| {
                *p2.lock().unwrap() = Some(round[pos].episode_id.clone());
                stop2.set();
            })),
            ..Default::default()
        };
        let run = runner(
            r.clone(),
            Arc::new(FakePlayer::default()),
            "nelson",
            stop.clone(),
            cb,
        );
        let looping = {
            let run = run.clone();
            std::thread::spawn(move || run.run_loop())
        };
        drained.recv_timeout(Duration::from_secs(10)).unwrap();
        r.mark_show_unwatched("s1").unwrap();
        assert!(run.reload_round().ok());
        looping.join().unwrap();
        assert_eq!(played.lock().unwrap().as_deref(), Some("a"));
    }

    #[test]
    fn a_reload_without_the_database_keeps_the_loaded_round() {
        let nas = Nas::new();
        let r = nas.replica(&[show("s1", "nelson", &["a"])]);
        let p = Arc::new(FakePlayer::default());
        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        set_round(&run);

        nas.go_down(&r);
        assert_eq!(run.check_database(), None);
        let outcome = run.reload_round();

        assert!(outcome.is_failure(), "{outcome:?}");
        assert_eq!(outcome.status(), "database_unavailable");
        assert_eq!(p.clears.load(Ordering::SeqCst), 0);
    }

    // ── per-episode advance (the "watch what's next" model) ───────────
    #[test]
    fn each_finished_episode_is_marked_watched() {
        let r = replica(&[show("s1", "nelson", &["a"]), show("s2", "nelson", &["b"])]);
        let p = Arc::new(FakePlayer::default());
        let stop = StopFlag::new();
        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            stop.clone(),
            Callbacks::default(),
        );
        let (run2, stop2) = (run.clone(), stop.clone());
        p.set_on_wait(Box::new(move || {
            let n = run2
                .inner
                .lock()
                .unwrap()
                .round
                .as_ref()
                .map(Vec::len)
                .unwrap_or(0);
            for i in 0..n {
                play_sim(&run2, i);
            }
            stop2.set();
        }));
        run.run_loop();
        assert!(watched(&r, "a").is_some());
        assert!(watched(&r, "b").is_some());
    }

    #[test]
    fn library_changes_during_a_round_wait_for_the_next_round() {
        // M1: a round in progress stays as it was drawn. A show added, an
        // episode added and a film dropped into Movies all join the next one.
        let movies = tempfile::tempdir().unwrap();
        let mut kept = show("m", "nelson", &["argo"]);
        kept.root_path = movies.path().to_str().unwrap().to_string();
        kept.kept_when_finished = true;
        kept.episodes[0].watched_at = Some("2026-01-01T00:00:00Z".into());
        let r = replica(&[
            show("s1", "nelson", &["a", "b"]),
            show("s2", "nelson", &["c"]),
            kept,
        ]);
        let run = runner(
            r.clone(),
            Arc::new(FakePlayer::default()),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        let (_, drawn, _) = run.next_round_from_db().unwrap();
        let ids = |round: &[RoundEntry]| -> Vec<String> {
            round.iter().map(|e| e.episode_id.clone()).collect()
        };
        assert_eq!(drawn.len(), 2);
        run.inner.lock().unwrap().round = Some(drawn.clone());
        run.on_file_loaded(0);

        r.create_show("nelson", "New", "D:\\New", &["n1.mkv".into()])
            .unwrap();
        r.take_in_new_files("s2", &["c.mkv".into(), "d.mkv".into()])
            .unwrap();
        std::fs::write(movies.path().join("Casino.mkv"), b"").unwrap();

        let (_, resumed, pos) = run.next_round_from_db().unwrap();
        assert_eq!(
            ids(&resumed),
            ids(&drawn),
            "the round in progress is unchanged"
        );
        assert_eq!(pos, 0);
        assert_eq!(
            r.show("m").unwrap().unwrap().episodes.len(),
            1,
            "Movies takes in its new film only when a round is drawn"
        );

        run.on_natural_end();
        play_sim(&run, 1);
        let (_, next, _) = run.next_round_from_db().unwrap();
        let shows: HashSet<String> = next.iter().map(|e| e.show_name.clone()).collect();
        assert_eq!(
            shows,
            ["s1", "s2", "m", "New"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            "everything added waited for this round"
        );
    }

    #[test]
    fn a_kept_show_stays_when_drained_and_takes_in_a_new_film_next_round() {
        // SHOWS-41: Movies sits out once every film is watched, and a film
        // dropped into its folder later joins the next round. A folder another
        // show owns (Chuck Norris inside Movies) stays that show's.
        let movies = tempfile::tempdir().unwrap();
        let root = movies.path().to_str().unwrap().to_string();
        std::fs::create_dir(movies.path().join("Argo (2012)")).unwrap();
        std::fs::write(movies.path().join("Argo (2012)").join("Argo.mkv"), b"").unwrap();
        std::fs::create_dir(movies.path().join("Chuck")).unwrap();
        std::fs::write(movies.path().join("Chuck").join("Delta Force.avi"), b"").unwrap();
        let mut kept = show("s1", "nelson", &[]);
        kept.root_path = root.clone();
        kept.kept_when_finished = true;
        kept.episodes.push(Episode {
            id: "argo".into(),
            relative_path: "Argo (2012)\\Argo.mkv".into(),
            position: 0,
            watched_at: None,
            resume_pos: None,
        });
        let mut chuck = show("s2", "background", &["delta"]);
        chuck.root_path = format!("{root}\\Chuck");
        let r = replica(&[kept, chuck]);
        let run = runner(
            r.clone(),
            Arc::new(FakePlayer::default()),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );

        r.advance(&[("s1".into(), "argo".into())]).unwrap();
        let s1 = r.show("s1").unwrap().unwrap();
        assert_eq!(s1.removed_at, None, "kept on its playlist");
        assert!(run.fetch_round("nelson").unwrap().is_empty());

        std::fs::create_dir(movies.path().join("Casino (1995)")).unwrap();
        std::fs::write(movies.path().join("Casino (1995)").join("Casino.mkv"), b"").unwrap();
        let (_, round, _) = run.next_round_from_db().unwrap();

        assert_eq!(round.len(), 1);
        let s1 = r.show("s1").unwrap().unwrap();
        let casino = s1
            .episodes
            .iter()
            .find(|e| e.relative_path == "Casino (1995)\\Casino.mkv")
            .expect("the new film was taken in");
        assert_eq!(round[0].episode_id, casino.id);
        assert_eq!(casino.position, 1, "after the films already there");
        assert_eq!(s1.episodes.len(), 2, "Chuck Norris's film stays his");
    }

    #[test]
    fn a_round_starts_at_its_saved_place_with_no_other_entry_opened() {
        // SHOWS-37: the round is handed to the player with its start, so mpv
        // opens the saved episode first; never entry 0 and then a jump.
        let r = replica(&[
            show("s1", "nelson", &["a"]),
            show("s2", "nelson", &["b"]),
            show("s3", "nelson", &["c"]),
        ]);
        let p = Arc::new(FakePlayer::default());
        let stop = StopFlag::new();
        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            stop.clone(),
            Callbacks::default(),
        );
        let (_, round, _) = run.next_round_from_db().unwrap();
        r.set_round_playing(&round[2].episode_id, "nelson").unwrap();
        let stop2 = stop.clone();
        p.set_on_wait(Box::new(move || stop2.set()));
        run.run_loop();
        assert_eq!(*p.started_at.lock().unwrap(), Some(2));
        assert_eq!(
            *p.playlist_pos.lock().unwrap(),
            None,
            "no jump after the load"
        );
    }

    #[test]
    fn unfinished_episode_is_not_watched() {
        // Watch the Simpsons to the end, turn off before Malcolm plays: Simpsons
        // is done; Malcolm wasn't watched, so it stays the next pick.
        let r = replica(&[
            show("s1", "nelson", &["simpsons"]),
            show("s2", "nelson", &["malcolm"]),
        ]);
        let p = Arc::new(FakePlayer::default());
        let stop = StopFlag::new();
        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            stop.clone(),
            Callbacks::default(),
        );
        let (run2, stop2) = (run.clone(), stop.clone());
        p.set_on_wait(Box::new(move || {
            let round = run2.inner.lock().unwrap().round.clone().unwrap_or_default();
            for (i, e) in round.iter().enumerate() {
                if e.show_id == "s1" {
                    play_sim(&run2, i);
                }
            }
            stop2.set();
        }));
        run.run_loop();
        assert!(watched(&r, "simpsons").is_some());
        assert!(watched(&r, "malcolm").is_none());
    }

    #[test]
    fn failed_load_is_not_watched() {
        let r = replica(&[show("s1", "nelson", &["a"]), show("s2", "nelson", &["b"])]);
        let p = Arc::new(FakePlayer::default());
        let stop = StopFlag::new();
        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            stop.clone(),
            Callbacks::default(),
        );
        let (run2, stop2) = (run.clone(), stop.clone());
        p.set_on_wait(Box::new(move || {
            let round = run2.inner.lock().unwrap().round.clone().unwrap_or_default();
            for (i, e) in round.iter().enumerate() {
                if e.show_id == "s1" {
                    play_sim(&run2, i); // s1 plays; s2's file "fails to load"
                }
            }
            stop2.set();
        }));
        run.run_loop();
        assert!(watched(&r, "a").is_some());
        assert!(watched(&r, "b").is_none());
    }

    #[test]
    fn deferred_episode_is_not_advanced_on_finish() {
        let r = replica(&[show("s1", "nelson", &["a", "b"])]);
        let p = Arc::new(FakePlayer::default());
        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        set_round(&run);
        run.on_file_loaded(0);
        let cur = run.current().unwrap();
        run.defer(); // bumps + marks deferred + player.skip()
        run.on_natural_end(); // a stray EOF for the deferred entry -> no-op
        let ep = r
            .show("s1")
            .unwrap()
            .unwrap()
            .episodes
            .into_iter()
            .find(|e| e.id == cur.episode_id)
            .unwrap();
        assert!(ep.watched_at.is_none() && ep.position == 2);
    }

    type Standing = (
        Arc<Replica>,
        Arc<FakePlayer>,
        Arc<Runner>,
        Vec<RoundEntry>,
        Arc<Mutex<Vec<Option<Unopened>>>>,
    );

    /// A round of two shows whose entry 0 can't be opened, and what the screen
    /// was told of it.
    fn standing() -> Standing {
        let r = replica(&two_shows());
        let p = Arc::new(FakePlayer::default());
        let told: Arc<Mutex<Vec<Option<Unopened>>>> = Default::default();
        let tell = told.clone();
        let cb = Callbacks {
            on_unopened: Some(Box::new(move |u| tell.lock().unwrap().push(u.cloned()))),
            ..Default::default()
        };
        let run = runner(r.clone(), p.clone(), "nelson", StopFlag::new(), cb);
        let (_, round, pos) = run.next_round_from_db().unwrap();
        run.adopt_round(&round, pos);
        run.on_playback_error(0, None, "loading failed");
        (r, p, run, round, told)
    }

    fn state_of(r: &Replica, episode_id: &str) -> String {
        let queue = r.get_round_queue().unwrap();
        queue.into_iter().find(|e| e.0 == episode_id).unwrap().3
    }

    #[test]
    fn an_episode_that_cant_be_opened_is_stood_on_and_said() {
        let (r, p, run, round, told) = standing();
        assert_eq!(p.skips.load(Ordering::SeqCst), 0);
        assert_eq!(run.current().unwrap().episode_id, round[0].episode_id);
        assert_eq!(state_of(&r, &round[0].episode_id), "playing");
        let said = told.lock().unwrap().last().unwrap().clone().unwrap();
        assert_eq!(said.show_name, round[0].show_name);
        assert_eq!(said.reason, "loading failed");
        assert!(watched(&r, &round[0].episode_id).is_none());
        assert!(left(&r, &round[0].episode_id).is_empty(), "it never played");
    }

    #[test]
    fn moving_past_an_unopened_episode_leaves_it_unwatched_and_ends_it_for_the_round() {
        let (r, p, run, round, told) = standing();
        assert!(p.paused(), "stopped, so Play plays");
        assert_eq!(run.skip().status(), "passed_unopened");
        assert!(!p.paused(), "it was playing, so it plays on");
        assert_eq!(p.skips.load(Ordering::SeqCst), 1);
        assert!(watched(&r, &round[0].episode_id).is_none());
        assert_eq!(told.lock().unwrap().last(), Some(&None));
        // The rest plays; the round is then over, and the next one offers the
        // same episode again.
        run.on_file_loaded(1);
        run.on_natural_end();
        r.update_round_entry_state(&round[1].episode_id, "watched", "nelson")
            .unwrap();
        let (_, next, pos) = run.next_round_from_db().unwrap();
        assert_eq!(pos, 0);
        assert!(next.iter().any(|e| e.episode_id == round[0].episode_id));
        assert!(next.iter().all(|e| !e.watched));
    }

    #[test]
    fn play_and_play_show_try_an_unopened_episode_again() {
        let (_r, p, run, round, told) = standing();
        assert!(run.play().ok());
        assert_eq!(p.retries.load(Ordering::SeqCst), 1);
        assert_eq!(told.lock().unwrap().last(), Some(&None));
        run.on_playback_error(0, None, "loading failed");
        assert!(run.play_show(&round[0].show_id).ok());
        assert_eq!(p.retries.load(Ordering::SeqCst), 2);
        // Once it opens, Play is only Play.
        run.on_file_loaded(0);
        run.play();
        assert_eq!(p.retries.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn an_episode_that_breaks_off_goes_on_from_there_when_tried_again() {
        let (r, p, run, round) = loaded(&two_shows());
        run.on_playback_error(0, Some(88.0), "loading failed");
        assert_eq!(
            left(&r, &round[0].episode_id),
            [(LeaveReason::PlayerError, Some(88.0))]
        );
        run.play();
        run.on_file_loaded(0);
        assert_eq!(*p.seeked.lock().unwrap(), Some(88.0));
    }

    #[test]
    fn loading_a_round_touches_only_the_cache_it_was_given() {
        // Dec 24: a guard meant to keep tests off the real cache held only in
        // this crate's own tests, and the service's deleted it.
        let r = replica(&[show("s1", "nelson", &["a"])]);
        let cache = tempfile::tempdir().unwrap();
        let old = cache.path().join("nelson").join("s1").join("old.mkv");
        std::fs::create_dir_all(old.parent().unwrap()).unwrap();
        std::fs::write(&old, b"x").unwrap();
        let run = Runner::new(
            r,
            pending(),
            leave_log(),
            Arc::new(FakePlayer::default()),
            Arc::new(PlaylistChoice::in_memory(Some("nelson"))),
            StopFlag::new(),
            Watching::new(cache.path().into(), cache.path().join("nelson/.record")),
            Callbacks::default(),
        );
        let (_, round, pos) = run.next_round_from_db().unwrap();
        run.load_cache("nelson", &round, pos);
        assert!(!old.exists(), "the cache given is the one pruned");
        assert!(std::path::Path::new(&round[0].absolute_path).starts_with(cache.path()));
    }

    #[test]
    fn drained_calls_on_drained() {
        let r = Arc::new(Replica::new(":memory:")); // empty library
        let stop = StopFlag::new();
        let drained = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (d2, stop2) = (drained.clone(), stop.clone());
        let cb = Callbacks {
            on_drained: Some(Box::new(move || {
                d2.store(true, Ordering::SeqCst);
                stop2.set();
            })),
            ..Default::default()
        };
        let run = runner(r, Arc::new(FakePlayer::default()), "nelson", stop, cb);
        run.run_loop();
        assert!(drained.load(Ordering::SeqCst));
    }

    // ── playlist selection ───────────────────────────────────────────────
    #[test]
    fn a_computer_that_never_chose_plays_the_first_playlist_by_name() {
        let r = replica(&[
            show("s1", "interesting", &["a"]),
            show("s2", "background", &["b"]),
        ]);
        let run = Arc::new(Runner::new(
            r,
            pending(),
            leave_log(),
            Arc::new(FakePlayer::default()),
            Arc::new(PlaylistChoice::in_memory(None)),
            StopFlag::new(),
            watching(),
            Callbacks::default(),
        ));
        let (playlist, round, _) = run.next_round_from_db().unwrap();
        assert_eq!(playlist.as_deref(), Some("background"));
        assert_eq!(round[0].show_id, "s2");
    }

    #[test]
    fn switching_back_resumes_the_playlist_where_it_was_left() {
        let r = replica(&[
            show("s1", "background", &["a"]),
            show("s2", "background", &["b"]),
            show("s3", "interesting", &["c"]),
        ]);
        let p = Arc::new(FakePlayer::default());
        let run = runner(
            r.clone(),
            p.clone(),
            "background",
            StopFlag::new(),
            Callbacks::default(),
        );
        let (_, round, _) = run.next_round_from_db().unwrap();
        r.set_round_playing(&round[1].episode_id, "background")
            .unwrap();

        let outcome = run.select_playlist("interesting");
        assert!(outcome.ok(), "{outcome:?}");
        assert_eq!(p.clears.load(Ordering::SeqCst), 1);
        let (playlist, round_c, _) = run.next_round_from_db().unwrap();
        assert_eq!(playlist.as_deref(), Some("interesting"));
        assert_eq!(round_c[0].episode_id, "c");

        assert!(run.select_playlist("background").ok());
        let (_, resumed, pos) = run.next_round_from_db().unwrap();
        assert_eq!(resumed[pos].episode_id, round[1].episode_id);
    }

    #[test]
    fn an_unknown_playlist_is_not_selected() {
        let r = replica(&[show("s1", "background", &["a"])]);
        let p = Arc::new(FakePlayer::default());
        let run = runner(
            r,
            p.clone(),
            "background",
            StopFlag::new(),
            Callbacks::default(),
        );
        run.next_round_from_db().unwrap();
        let outcome = run.select_playlist("nelson");
        assert!(!outcome.ok() && !outcome.is_failure(), "{outcome:?}");
        assert_eq!(run.choice.get().as_deref(), Some("background"));
        assert_eq!(p.clears.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_drained_playlist_waits_for_another_to_be_chosen() {
        let r = replica(&[show("s1", "background", &["a"])]);
        let stop = StopFlag::new();
        let (drained_tx, drained) = std::sync::mpsc::channel();
        let drained_tx = Mutex::new(drained_tx);
        let played = Arc::new(Mutex::new(None));
        let (p2, stop2) = (played.clone(), stop.clone());
        let cb = Callbacks {
            on_drained: Some(Box::new(move || {
                drained_tx.lock().unwrap().send(()).unwrap()
            })),
            on_round: Some(Box::new(move |round, _| {
                *p2.lock().unwrap() = Some(round[0].playlist.clone());
                stop2.set();
            })),
            ..Default::default()
        };
        let run = runner(
            r,
            Arc::new(FakePlayer::default()),
            "empty",
            stop.clone(),
            cb,
        );
        let looping = {
            let run = run.clone();
            std::thread::spawn(move || run.run_loop())
        };
        drained.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(run.select_playlist("background").ok());
        looping.join().unwrap();
        assert_eq!(played.lock().unwrap().as_deref(), Some("background"));
    }

    // ── resume ─────────────────────────────────────────────────────────
    #[test]
    fn a_load_that_outruns_the_position_update_belongs_to_the_loaded_file() {
        // An episode ran out into the next while its watched mark went to the
        // NAS, so mpv's position notification still named the finished entry
        // when the next file loaded (2026-11-19: Daredevil into Battlestar).
        let r = replica(&[show("s1", "nelson", &["a"]), show("s2", "nelson", &["b"])]);
        let p = Arc::new(FakePlayer::default());
        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        let round = run.compute_and_save_new_round("nelson").unwrap();
        run.inner.lock().unwrap().round = Some(round.clone());
        let (finished, next) = (&round[0], &round[1]);
        r.set_resume(&finished.episode_id, Some(3609.0)).unwrap();
        r.set_subtitle_track(&finished.episode_id, "3").unwrap();
        r.set_resume(&next.episode_id, Some(1450.0)).unwrap();
        r.set_subtitle_track(&next.episode_id, "2").unwrap();

        run.on_file_loaded(0);
        run.on_natural_end();
        // The notification for the move to 1 hasn't come; the load has.
        assert_eq!(run.inner.lock().unwrap().pos, 0);
        run.on_file_loaded(1);

        let queue = r.get_round_queue().unwrap();
        let state = |ep: &str| queue.iter().find(|q| q.0 == ep).unwrap().3.clone();
        assert_eq!(state(&next.episode_id), "playing");
        assert_eq!(state(&finished.episode_id), "watched");
        assert_eq!(*p.seeked.lock().unwrap(), Some(1450.0));
        assert_eq!(p.sub.lock().unwrap().as_deref(), Some("2"));
        assert_eq!(run.current().unwrap().episode_id, next.episode_id);
    }

    fn playing_entry(r: &Replica) -> Option<String> {
        r.get_round_queue()
            .unwrap()
            .into_iter()
            .find(|q| q.3 == "playing")
            .map(|q| q.0)
    }

    #[test]
    fn a_save_records_the_episode_with_its_position() {
        let r = replica(&[show("s1", "nelson", &["a"]), show("s2", "nelson", &["b"])]);
        let p = Arc::new(FakePlayer::default());
        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        let round = run.compute_and_save_new_round("nelson").unwrap();
        run.inner.lock().unwrap().round = Some(round.clone());
        run.on_file_loaded(1);
        // The marker went wrong somewhere; playback here is on round[1].
        r.set_round_playing(&round[0].episode_id, "nelson").unwrap();

        *p.time.lock().unwrap() = Some(600.0);
        run.save_resume();

        assert_eq!(
            playing_entry(&r).as_deref(),
            Some(round[1].episode_id.as_str())
        );
        assert_eq!(r.resume_pos(&round[1].episode_id).unwrap(), Some(600.0));
    }

    #[test]
    fn an_idle_window_leaves_the_marker_where_another_computer_put_it() {
        let r = replica(&[show("s1", "nelson", &["a"]), show("s2", "nelson", &["b"])]);
        let p = Arc::new(FakePlayer::default());
        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        let round = run.compute_and_save_new_round("nelson").unwrap();
        run.inner.lock().unwrap().round = Some(round.clone());
        run.on_file_loaded(0);
        *p.time.lock().unwrap() = Some(300.0);
        run.save_resume();
        // Another computer moves on to round[1]; this window sits paused.
        r.set_round_playing(&round[1].episode_id, "nelson").unwrap();

        run.save_resume();

        assert_eq!(
            playing_entry(&r).as_deref(),
            Some(round[1].episode_id.as_str())
        );
    }

    #[test]
    fn an_idle_window_never_overwrites_another_computers_place() {
        let r = replica(&[show("s1", "nelson", &["a", "b"])]);
        let p = Arc::new(FakePlayer::default());
        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        set_round(&run);
        let cur = run.current().unwrap();
        r.set_resume(&cur.episode_id, Some(300.0)).unwrap();

        // Loaded here at 300 and left paused there.
        run.on_file_loaded(0);
        *p.time.lock().unwrap() = Some(300.0);
        run.save_resume();
        // Another computer watches on to 1200.
        r.set_resume(&cur.episode_id, Some(1200.0)).unwrap();
        run.save_resume();
        assert_eq!(r.resume_pos(&cur.episode_id).unwrap(), Some(1200.0));

        // Watching here again writes this computer's place.
        *p.time.lock().unwrap() = Some(330.0);
        run.save_resume();
        assert_eq!(r.resume_pos(&cur.episode_id).unwrap(), Some(330.0));
        // ...once: unmoved since, it is not written over the other computer.
        r.set_resume(&cur.episode_id, Some(1300.0)).unwrap();
        run.save_resume();
        assert_eq!(r.resume_pos(&cur.episode_id).unwrap(), Some(1300.0));
    }

    #[test]
    fn save_resume_persists_position() {
        let r = replica(&[show("s1", "nelson", &["a", "b"])]);
        let p = Arc::new(FakePlayer::default());
        *p.time.lock().unwrap() = Some(100.0);
        let run = runner(
            r.clone(),
            p,
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        set_round(&run);
        run.on_file_loaded(0);
        let cur = run.current().unwrap();
        run.save_resume();
        assert_eq!(r.resume_pos(&cur.episode_id).unwrap(), Some(100.0));
    }

    // -- SHOWS-38: a round that went back to an unwatched entry --

    /// Three shows' round, saved, with entries `watched` marked watched and
    /// the rest pending, read back as the run loop reads it and loaded.
    fn round_with_watched(run: &Runner, watched: &[usize]) -> (Vec<RoundEntry>, usize) {
        let round = run.compute_and_save_new_round("nelson").unwrap();
        for &i in watched {
            run.record_watched(&round[i], None).unwrap();
        }
        run.apply_pending().unwrap();
        let (round, pos) = run.load_round_from_db("nelson").unwrap();
        run.adopt_round(&round, pos);
        (round, pos)
    }

    fn three_shows() -> Arc<Replica> {
        replica(&[
            show("s1", "nelson", &["a", "b"]),
            show("s2", "nelson", &["c", "d"]),
            show("s3", "nelson", &["e", "f"]),
        ])
    }

    fn runner_on(r: &Arc<Replica>, cb: Callbacks) -> Arc<Runner> {
        runner(
            r.clone(),
            Arc::new(FakePlayer::default()),
            "nelson",
            StopFlag::new(),
            cb,
        )
    }

    fn sorted(mut ids: Vec<String>) -> Vec<String> {
        ids.sort();
        ids
    }

    #[test]
    fn the_round_goes_back_to_an_entry_left_unwatched() {
        let r = three_shows();
        let run = runner_on(&r, Callbacks::default());
        let (round, pos) = round_with_watched(&run, &[0, 2]);
        assert_eq!(pos, 1);
        assert!(round[0].watched && !round[1].watched && round[2].watched);
        assert_eq!(
            sorted(run.round_watched()),
            sorted(vec![
                round[0].episode_id.clone(),
                round[2].episode_id.clone()
            ])
        );
    }

    #[test]
    fn a_load_after_the_window_closes_is_not_the_playing_entry() {
        // Dec 2: the playing entry moved off an unfinished episode as the
        // window closed for an update, and the round left it unwatched.
        let r = three_shows();
        let p = Arc::new(FakePlayer::default());
        *p.time.lock().unwrap() = Some(3477.0);
        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        let (round, pos) = round_with_watched(&run, &[0]);
        run.on_load(pos, &round[pos].absolute_path, 1);
        run.on_file_loaded(pos);
        run.close();
        // The closing player opens the next file.
        *p.time.lock().unwrap() = Some(5.0);
        run.on_file_loaded(pos + 1);
        run.save_resume();
        let (_, resumed) = run.load_round_from_db("nelson").unwrap();
        assert_eq!(resumed, pos);
        assert_eq!(r.resume_pos(&round[pos].episode_id).unwrap(), Some(3477.0));
        assert_eq!(r.resume_pos(&round[pos + 1].episode_id).unwrap(), None);
    }

    #[test]
    fn marks_reach_the_overlay_from_here_and_from_other_computers() {
        let r = three_shows();
        let seen = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let sink = seen.clone();
        let cb = Callbacks {
            on_watched: Some(Box::new(move |ids| sink.lock().unwrap().push(ids.to_vec()))),
            ..Callbacks::default()
        };
        let run = runner_on(&r, cb);
        let (round, pos) = round_with_watched(&run, &[]);
        run.check_database();
        run.on_load(pos, &round[pos].absolute_path, 1);
        play_sim(&run, pos);
        let last = || seen.lock().unwrap().last().unwrap().clone();
        assert_eq!(last(), vec![round[0].episode_id.clone()]);

        // Another computer watches entry 2.
        r.advance(&[(round[2].show_id.clone(), round[2].episode_id.clone())])
            .unwrap();
        run.check_database();
        assert_eq!(
            sorted(last()),
            sorted(vec![
                round[0].episode_id.clone(),
                round[2].episode_id.clone()
            ])
        );
    }

    #[test]
    fn the_next_round_is_projected_from_this_one_watched() {
        let r = three_shows();
        let run = runner_on(&r, Callbacks::default());
        let (round, _) = round_with_watched(&run, &[0]);
        let ahead = run.project_next_round("nelson", &round).unwrap();
        let ids = sorted(ahead.iter().map(|e| e.episode_id.clone()).collect());
        assert_eq!(ids, ["b", "d", "f"]);
        // Nothing is saved: the round is still this one.
        let (still, _) = run.load_round_from_db("nelson").unwrap();
        let ids = sorted(still.iter().map(|e| e.episode_id.clone()).collect());
        assert_eq!(ids, ["a", "c", "e"]);
    }

    #[test]
    fn on_file_loaded_seeks_to_resume() {
        let r = replica(&[show("s1", "nelson", &["a", "b"])]);
        let p = Arc::new(FakePlayer::default());
        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        set_round(&run);
        run.set_pos(0);
        let cur = run.current().unwrap();
        r.set_resume(&cur.episode_id, Some(200.0)).unwrap();
        run.on_file_loaded(0);
        assert_eq!(*p.seeked.lock().unwrap(), Some(200.0));
        assert_eq!(
            run.inner
                .lock()
                .unwrap()
                .playing
                .as_ref()
                .unwrap()
                .episode_id,
            cur.episode_id
        );
    }

    #[test]
    fn an_episode_loaded_again_for_its_copy_keeps_its_spot_and_is_left_once() {
        // The NAS couldn't keep up at 1234 s; the last saved spot is older.
        let r = replica(&[show("s1", "nelson", &["a", "b"])]);
        let p = Arc::new(FakePlayer::default());
        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        set_round(&run);
        let cur = run.current().unwrap();
        r.set_resume(&cur.episode_id, Some(200.0)).unwrap();
        run.on_file_loaded(0);
        *p.time.lock().unwrap() = Some(1234.0);
        load_again(&*p, &run.return_to, &cur.episode_id);
        assert_eq!(p.reloads.load(Ordering::SeqCst), 1);

        // While it waits for its copy the player has no time, but the place
        // is still known, to save and to skip from.
        *p.time.lock().unwrap() = None;
        run.save_resume();
        assert_eq!(r.resume_pos(&cur.episode_id).unwrap(), Some(1234.0));
        assert!(run.inner.lock().unwrap().visit.is_some(), "it wasn't left");

        r.set_resume(&cur.episode_id, Some(200.0)).unwrap();
        run.on_file_loaded(0);
        assert_eq!(*p.seeked.lock().unwrap(), Some(1234.0));
        assert!(run.return_to.lock().unwrap().is_none());

        // Loaded again and skipped before its copy is here.
        *p.time.lock().unwrap() = Some(1300.0);
        load_again(&*p, &run.return_to, &cur.episode_id);
        *p.time.lock().unwrap() = None;
        run.skip();
        assert_eq!(r.resume_pos(&cur.episode_id).unwrap(), Some(1300.0));
    }

    #[test]
    fn track_controls_persist_for_current_episode() {
        let r = replica(&[show("s1", "nelson", &["a", "b"])]);
        let p = Arc::new(FakePlayer::default());
        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        set_round(&run);
        run.set_pos(0);
        let cur = run.current().unwrap();

        assert_eq!(
            run.set_current_subtitle_track("no").status(),
            "subtitle_updated"
        );
        assert_eq!(run.set_current_audio_track("2").status(), "audio_updated");
        assert_eq!(*p.sub.lock().unwrap(), Some("no".into()));
        assert_eq!(*p.audio.lock().unwrap(), Some("2".into()));

        let prefs = r.playback_preferences(&cur.episode_id).unwrap();
        assert_eq!(prefs.subtitle_track.as_deref(), Some("no"));
        assert_eq!(prefs.audio_track.as_deref(), Some("2"));
    }

    #[test]
    fn on_file_loaded_applies_episode_track_preferences() {
        let r = replica(&[show("s1", "nelson", &["a", "b"])]);
        let p = Arc::new(FakePlayer::default());
        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        set_round(&run);
        run.set_pos(0);
        let cur = run.current().unwrap();
        r.set_subtitle_track(&cur.episode_id, "3").unwrap();
        r.set_audio_track(&cur.episode_id, "1").unwrap();

        run.on_file_loaded(0);

        assert_eq!(*p.sub.lock().unwrap(), Some("3".into()));
        assert_eq!(*p.audio.lock().unwrap(), Some("1".into()));
    }

    #[test]
    fn track_choices_carry_into_the_shows_next_episode() {
        let r = replica(&[show("s1", "nelson", &["a", "b"])]);
        let p = Arc::new(FakePlayer::default());
        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        set_round(&run);
        run.on_file_loaded(0);
        assert_eq!(run.current().unwrap().episode_id, "a");
        run.set_current_subtitle_track("2");
        run.set_current_audio_track("3");
        run.on_natural_end();

        // The player opens the next round's file with its own defaults.
        *p.sub.lock().unwrap() = None;
        *p.audio.lock().unwrap() = None;
        set_round(&run);
        run.on_file_loaded(0);

        assert_eq!(run.current().unwrap().episode_id, "b");
        assert_eq!(p.sub.lock().unwrap().as_deref(), Some("2"));
        assert_eq!(p.audio.lock().unwrap().as_deref(), Some("3"));
    }

    #[test]
    fn a_choice_the_file_has_no_track_for_leaves_its_default() {
        // A show's files can differ: English is track 2 of 2 in some and the
        // only track in others.
        let r = replica(&[show("s1", "nelson", &["a", "b"])]);
        let p = Arc::new(FakePlayer::default());
        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        set_round(&run);
        r.set_audio_track("b", "2").unwrap();
        r.set_subtitle_track("b", "4").unwrap();
        *p.track_count.lock().unwrap() = Some(1);
        run.on_file_loaded(0);
        assert_eq!(*p.audio.lock().unwrap(), None);
        assert_eq!(*p.sub.lock().unwrap(), None);

        // Subtitles off needs no track.
        r.set_subtitle_track("b", "no").unwrap();
        run.on_file_loaded(0);
        assert_eq!(p.sub.lock().unwrap().as_deref(), Some("no"));
    }

    // ── round-end detection (playlist-pos -> -1) ───────────────────────
    #[test]
    fn startup_idle_minus_one_is_not_a_round_end() {
        // mpv's observe fires once with the initial value; before anything
        // plays that value is -1. It must not count as a round ending.
        let mut t = RoundEndTracker::default();
        assert!(!t.observe(-1));
        assert_eq!(t.ended_count(), 0);
    }

    #[test]
    fn playing_then_exhausted_ends_exactly_one_round() {
        let mut t = RoundEndTracker::default();
        assert!(!t.observe(0)); // first entry
        assert!(!t.observe(1)); // second entry
        assert!(t.observe(-1)); // playlist exhausted -> round end
        assert_eq!(t.ended_count(), 1);
    }

    #[test]
    fn back_navigation_does_not_miscount_the_round() {
        // skip forward then step back (playlist-prev) revisits earlier
        // positions; only the final exhaustion ends the round.
        let mut t = RoundEndTracker::default();
        for pos in [0, 1, 2, 1, 0, 1, 2] {
            assert!(!t.observe(pos));
        }
        assert!(t.observe(-1));
        assert_eq!(t.ended_count(), 1);
    }

    #[test]
    fn repeated_idle_minus_one_counts_only_once() {
        // After exhaustion mpv may report -1 again while idle; the round
        // boundary is edge-triggered, so the extra -1 is ignored.
        let mut t = RoundEndTracker::default();
        assert!(!t.observe(0));
        assert!(t.observe(-1));
        assert!(!t.observe(-1));
        assert!(!t.observe(-1));
        assert_eq!(t.ended_count(), 1);
    }

    #[test]
    fn consecutive_rounds_each_end_once() {
        let mut t = RoundEndTracker::default();
        assert!(!t.observe(0));
        assert!(t.observe(-1));
        assert!(!t.observe(0)); // next round starts
        assert!(t.observe(-1));
        assert_eq!(t.ended_count(), 2);
    }

    #[test]
    fn play_episode_navigates_within_existing_round() {
        let r = replica(&[
            show("s1", "nelson", &["a", "b"]),
            show("s2", "nelson", &["c"]),
        ]);
        let p = Arc::new(FakePlayer::default());
        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );

        // Compute and save round
        let round = run.fetch_round("nelson").unwrap();
        assert_eq!(round.len(), 2);

        let idx_c = round.iter().position(|r| r.episode_id == "c").unwrap();
        let idx_a = round.iter().position(|r| r.episode_id == "a").unwrap();

        let entries: Vec<(String, String, i32, String)> = round
            .iter()
            .enumerate()
            .map(|(i, r)| {
                (
                    r.episode_id.clone(),
                    r.show_id.clone(),
                    i as i32,
                    if i == idx_a {
                        "playing".to_string()
                    } else {
                        "pending".to_string()
                    },
                )
            })
            .collect();
        r.save_round_queue("nelson", &entries, "2026-05-31T00:00:00Z")
            .unwrap();

        // Populate inner.round and inner.pos (start playing "a")
        {
            let mut inner = run.inner.lock().unwrap();
            inner.round = Some(round.clone());
            inner.pos = idx_a;
        }

        // Manual play for s2's "c" (which is in the existing queue at idx_c)
        let s2 = r.show("s2").unwrap().unwrap();

        let outcome = run.play_show(&s2.id);
        assert!(outcome.ok());
        assert_eq!(outcome.status(), "playing_selected_show");
        run.on_file_loaded(idx_c);

        // Verify that:
        // 1. inner.pos is now idx_c
        assert_eq!(run.inner.lock().unwrap().pos, idx_c);
        // 2. FakePlayer received set_playlist_pos(idx_c)
        assert_eq!(*p.playlist_pos.lock().unwrap(), Some(idx_c));
        // 3. Database queue was NOT modified (order matches the round computed)
        let q = r.get_round_queue().unwrap();
        assert_eq!(q.len(), 2);
        assert_eq!(q[0].0, round[0].episode_id);
        assert_eq!(q[1].0, round[1].episode_id);
        // 4. "playing" moved from s1's "a" (back to "pending") to s2's "c"
        assert_eq!(q[idx_a].3, "pending");
        assert_eq!(q[idx_c].3, "playing");
    }

    #[test]
    fn restart_resumes_at_last_loaded_entry_after_revisiting_a_finished_one() {
        let r = replica(&[
            show("s1", "nelson", &["a", "b"]),
            show("s2", "nelson", &["c"]),
        ]);
        let p = Arc::new(FakePlayer::default());
        let run = runner(
            r.clone(),
            p,
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        let round = run.compute_and_save_new_round("nelson").unwrap();
        run.inner.lock().unwrap().round = Some(round.clone());
        let idx_a = round.iter().position(|e| e.episode_id == "a").unwrap();
        let idx_c = round.iter().position(|e| e.episode_id == "c").unwrap();

        // Finish "a", step back to it, then move on to "c" without finishing.
        play_sim(&run, idx_a);
        run.on_file_loaded(idx_a);
        run.on_file_loaded(idx_c);

        let (_, pos) = run.load_round_from_db("nelson").unwrap();
        assert_eq!(pos, idx_c);
        assert!(watched(&r, "a").is_some());
        assert!(watched(&r, "c").is_none());

        // Stepping back to the finished "a" is where playback last was.
        run.on_file_loaded(idx_a);
        let (_, pos) = run.load_round_from_db("nelson").unwrap();
        assert_eq!(pos, idx_a);
        assert!(watched(&r, "a").is_some());
    }

    // ── database outages ─────────────────────────────────────────────
    #[test]
    fn a_skip_during_an_outage_moves_on_and_lands_when_the_nas_returns() {
        let nas = Nas::new();
        let r = nas.replica(&[show("s1", "nelson", &["a", "b"])]);
        let p = Arc::new(FakePlayer::default());
        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        set_round(&run);
        let cur = run.current().unwrap();

        *p.time.lock().unwrap() = Some(420.0);
        nas.go_down(&r);
        assert!(run.skip().ok());
        assert_eq!(p.skips.load(Ordering::SeqCst), 1);
        assert_eq!(run.pending.count(), 1);
        assert_eq!(run.check_database(), None);

        nas.come_back();
        assert!(run.check_database().is_some());
        assert_eq!(run.pending.count(), 0);
        assert!(watched(&r, &cur.episode_id).is_some());
        assert_eq!(r.resume_pos(&cur.episode_id).unwrap(), Some(420.0));
    }

    #[test]
    fn a_mark_that_cant_be_recorded_leaves_playback_where_it_is() {
        let r = replica(&[show("s1", "nelson", &["a", "b"])]);
        let p = Arc::new(FakePlayer::default());
        let dir = tempfile::tempdir().unwrap();
        let run = Runner::new(
            r.clone(),
            Arc::new(PendingWatches::open(dir.path().to_path_buf())),
            leave_log(),
            p.clone(),
            Arc::new(PlaylistChoice::in_memory(Some("nelson"))),
            StopFlag::new(),
            watching(),
            Callbacks::default(),
        );
        set_round(&run);
        let cur = run.current().unwrap();

        let outcome = run.skip();

        assert!(outcome.is_failure());
        assert_eq!(outcome.status(), "watch_not_recorded");
        assert_eq!(p.skips.load(Ordering::SeqCst), 0);
        assert!(watched(&r, &cur.episode_id).is_none());
    }

    #[test]
    fn an_episode_finished_during_an_outage_keeps_the_time_it_was_watched() {
        let nas = Nas::new();
        let r = nas.replica(&[show("s1", "nelson", &["a", "b"])]);
        let p = Arc::new(FakePlayer::default());
        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        set_round(&run);
        let cur = run.current().unwrap();

        nas.go_down(&r);
        run.check_database();
        play_sim(&run, 0);
        let finished = chrono::Utc::now().to_rfc3339();
        std::thread::sleep(Duration::from_millis(5));

        nas.come_back();
        run.check_database();
        let watched_at = watched(&r, &cur.episode_id).unwrap();
        assert!(watched_at <= finished, "{watched_at} after {finished}");
    }

    #[test]
    fn the_playing_entry_is_restored_after_an_outage() {
        let nas = Nas::new();
        let r = nas.replica(&[show("s1", "nelson", &["a"]), show("s2", "nelson", &["b"])]);
        let p = Arc::new(FakePlayer::default());
        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        let round = run.compute_and_save_new_round("nelson").unwrap();
        run.inner.lock().unwrap().round = Some(round.clone());

        nas.go_down(&r);
        run.check_database();
        run.on_file_loaded(1);
        nas.come_back();
        run.check_database();

        let queue = r.get_round_queue().unwrap();
        let playing: Vec<_> = queue.iter().filter(|row| row.3 == "playing").collect();
        assert_eq!(playing.len(), 1);
        assert_eq!(playing[0].0, round[1].episode_id);
    }

    #[test]
    fn navigation_works_during_an_outage_and_defer_fails_explicitly() {
        let nas = Nas::new();
        let r = nas.replica(&[show("s1", "nelson", &["a"]), show("s2", "nelson", &["b"])]);
        let p = Arc::new(FakePlayer::default());
        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        set_round(&run);
        let other = run.inner.lock().unwrap().round.as_ref().unwrap()[1].clone();

        nas.go_down(&r);

        assert!(run.play_show(&other.show_id).ok());
        assert_eq!(*p.playlist_pos.lock().unwrap(), Some(1));
        let deferred = run.defer();
        assert!(deferred.is_failure());
        assert_eq!(deferred.status(), "database_unavailable");
        assert_eq!(p.skips.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn two_computers_watching_the_same_episode_offline_reconcile_to_one_watch() {
        let nas = Nas::new();
        let first = nas.replica(&[show("s1", "nelson", &["a", "b"])]);
        let second = Arc::new(Replica::new(nas.path().to_str().unwrap()));
        let p = Arc::new(FakePlayer::default());
        let on_first = runner(
            first.clone(),
            p.clone(),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        let on_second = runner(
            second.clone(),
            p,
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        set_round(&on_first);
        set_round(&on_second);
        first.drop_connection_for_test();
        second.drop_connection_for_test();

        assert!(on_first.skip().ok());
        assert!(on_second.skip().ok());
        on_first.check_database();
        on_second.check_database();

        assert_eq!(on_first.pending.count() + on_second.pending.count(), 0);
        assert_eq!(first.show_history("s1").unwrap().len(), 1);
    }

    #[test]
    fn marks_left_by_a_closed_app_land_before_the_next_round_is_picked() {
        let r = replica(&[show("s1", "nelson", &["a", "b"])]);
        let run = runner(
            r.clone(),
            Arc::new(FakePlayer::default()),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        let first_pick = run.fetch_round("nelson").unwrap()[0].clone();
        run.pending
            .add(&PendingWatch {
                show_id: first_pick.show_id.clone(),
                episode_id: first_pick.episode_id.clone(),
                playlist: first_pick.playlist.clone(),
                watched_at: chrono::Utc::now().to_rfc3339(),
                resume_pos: None,
            })
            .unwrap();

        let (_, round, _) = run.next_round_from_db().unwrap();

        assert_ne!(round[0].episode_id, first_pick.episode_id);
    }

    /// Plays every round to its end, from where it resumes, and records the
    /// episodes of each that weren't already watched, until `rounds` rounds
    /// have played.
    fn record_rounds(
        r: Arc<Replica>,
        inbox: Option<Arc<Inbox>>,
        rounds: usize,
    ) -> Vec<Vec<String>> {
        let p = Arc::new(FakePlayer::default());
        let stop = StopFlag::new();
        let played = Arc::new(Mutex::new(Vec::new()));
        let (seen, reader) = (played.clone(), r.clone());
        let cb = Callbacks {
            on_round: Some(Box::new(move |round, pos| {
                let unwatched = round[pos..]
                    .iter()
                    .filter(|e| {
                        let show = reader.show(&e.show_id).unwrap().unwrap();
                        show.episodes
                            .iter()
                            .any(|x| x.id == e.episode_id && x.watched_at.is_none())
                    })
                    .map(|e| e.episode_id.clone())
                    .collect();
                seen.lock().unwrap().push(unwatched);
            })),
            ..Default::default()
        };
        let mut run = Runner::new(
            r,
            pending(),
            leave_log(),
            p.clone(),
            Arc::new(PlaylistChoice::in_memory(Some("nelson"))),
            stop.clone(),
            watching(),
            cb,
        );
        if let Some(inbox) = inbox {
            run = run.with_inbox(inbox);
        }
        let run = Arc::new(run);
        let (run2, stop2, count) = (run.clone(), stop.clone(), played.clone());
        p.set_on_wait(Box::new(move || {
            let (n, pos) = {
                let inner = run2.inner.lock().unwrap();
                (inner.round.as_ref().map(Vec::len).unwrap_or(0), inner.pos)
            };
            for i in pos..n {
                play_sim(&run2, i);
            }
            if count.lock().unwrap().len() >= rounds {
                stop2.set();
            }
        }));
        run.run_loop();
        played.lock().unwrap().clone()
    }

    #[test]
    fn the_phones_rounds_are_the_ones_the_desktop_plays_once_its_marks_land() {
        // Trip contract: the same database gives the phone the rounds a desktop
        // plays, with the phone's marks landed through the inbox.
        let nas = Nas::new();
        let eps = |p: &str| [1, 2, 3].map(|i| format!("{p}{i}"));
        let library: Vec<Show> = ["s1", "s2", "s3", "s4"]
            .iter()
            .map(|sid| {
                let e = eps(sid);
                show(
                    sid,
                    "nelson",
                    &e.iter().map(String::as_str).collect::<Vec<_>>(),
                )
            })
            .chain([show("s5", "couple", &["x1"])])
            .collect();
        let r = nas.replica(&library);

        // A desktop finishes the round's first episode and stops in the second.
        let p = Arc::new(FakePlayer::default());
        let stop = StopFlag::new();
        let first = runner(
            r.clone(),
            p.clone(),
            "nelson",
            stop.clone(),
            Callbacks::default(),
        );
        let (run2, stop2) = (first.clone(), stop.clone());
        p.set_on_wait(Box::new(move || {
            play_sim(&run2, 0);
            run2.on_file_loaded(1);
            stop2.set();
        }));
        first.run_loop();
        drop(first);
        let round: Vec<String> = r
            .get_round_queue()
            .unwrap()
            .into_iter()
            .filter(|row| row.4 == "nelson")
            .map(|row| row.0)
            .collect();
        assert_eq!(round.len(), 4);

        // The phone's snapshot, and the two episodes it watched from it: the
        // one the desktop stopped in, and the next.
        let snapshot = nas.dir.path().join("snapshot.db");
        std::fs::copy(nas.path(), &snapshot).unwrap();
        let trip = crate::trip::Trip::open(snapshot.to_str().unwrap()).unwrap();
        let phone_watched: HashSet<String> = round[1..3].iter().cloned().collect();
        let phone: Vec<Vec<String>> = trip
            .rounds("nelson", &phone_watched, 3)
            .into_iter()
            .map(|round| round.into_iter().map(|e| e.episode_id).collect())
            .collect();

        // Its marks come home, and a desktop plays on.
        let inbox_dir = nas.dir.path().join("inbox");
        std::fs::create_dir(&inbox_dir).unwrap();
        let mut file = Vec::new();
        for episode_id in &round[1..3] {
            let show_id = r
                .all_shows()
                .unwrap()
                .into_iter()
                .find(|s| s.episodes.iter().any(|e| &e.id == episode_id))
                .unwrap()
                .id;
            crate::inbox::write_line(
                &mut file,
                &crate::inbox::Entry::Watched {
                    show_id,
                    episode_id: episode_id.clone(),
                    playlist: "nelson".into(),
                    watched_at: chrono::Utc::now().to_rfc3339(),
                    resume_pos: None,
                },
            )
            .unwrap();
        }
        std::fs::write(inbox_dir.join(crate::inbox::new_file_name()), file).unwrap();
        let desktop = record_rounds(r, Some(Arc::new(Inbox::new(inbox_dir.clone()))), 3);

        assert_eq!(phone, desktop);
        assert_eq!(phone[0], round[3..].to_vec());
        assert_eq!(phone.len(), 3);
        assert!(std::fs::read_dir(&inbox_dir).unwrap().next().is_none());
    }

    fn holding_run(
        r: Arc<Replica>,
    ) -> (
        Arc<Runner>,
        Arc<AtomicUsize>,
        std::sync::mpsc::Receiver<String>,
    ) {
        let stop = StopFlag::new();
        let drained = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = std::sync::mpsc::channel();
        let (d, round_stop) = (drained.clone(), stop.clone());
        let tx_round = tx.clone();
        let tx = Mutex::new(tx);
        let tx_round = Mutex::new(tx_round);
        let cb = Callbacks {
            on_drained: Some(Box::new(move || {
                d.fetch_add(1, Ordering::SeqCst);
            })),
            on_status: Some(Box::new(move |_, message| {
                tx.lock().unwrap().send(message.to_string()).unwrap();
            })),
            on_round: Some(Box::new(move |_, _| {
                tx_round.lock().unwrap().send("round".to_string()).unwrap();
                round_stop.set();
            })),
            ..Default::default()
        };
        let run = runner(r, Arc::new(FakePlayer::default()), "nelson", stop, cb);
        (run, drained, rx)
    }

    fn next_message(rx: &std::sync::mpsc::Receiver<String>) -> String {
        rx.recv_timeout(Duration::from_secs(5)).unwrap()
    }

    #[test]
    fn an_outage_holds_for_the_nas_instead_of_declaring_the_playlist_drained() {
        let nas = Nas::new();
        let r = nas.replica(&[show("s1", "nelson", &["a", "b"])]);
        nas.go_down(&r);
        let (run, drained, rx) = holding_run(r);
        run.check_database();
        let looping = run.clone();
        let worker = std::thread::spawn(move || looping.run_loop());

        assert_eq!(next_message(&rx), "waiting for home");
        assert_eq!(drained.load(Ordering::SeqCst), 0);

        nas.come_back();
        run.check_database();
        assert_eq!(next_message(&rx), "round");
        worker.join().unwrap();
        assert_eq!(drained.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_connection_lost_and_regained_between_checks_still_releases_the_hold() {
        let nas = Nas::new();
        let r = nas.replica(&[show("s1", "nelson", &["a", "b"])]);
        r.drop_connection_for_test();
        let (run, _, rx) = holding_run(r);
        let looping = run.clone();
        let worker = std::thread::spawn(move || looping.run_loop());
        assert_eq!(next_message(&rx), "waiting for home");

        // No check saw it down: this one reconnects on its own first read.
        run.check_database();

        assert_eq!(next_message(&rx), "round");
        worker.join().unwrap();
    }

    // ── leaves: where playback left each episode ─────────────────────
    fn left(r: &Replica, episode_id: &str) -> Vec<(LeaveReason, Option<f64>)> {
        r.leaves(episode_id)
            .unwrap()
            .into_iter()
            .map(|l| (l.reason, l.position))
            .collect()
    }

    /// A runner over two shows' round, with the first entry loaded.
    fn loaded(shows: &[Show]) -> (Arc<Replica>, Arc<FakePlayer>, Arc<Runner>, Vec<RoundEntry>) {
        let r = replica(shows);
        let p = Arc::new(FakePlayer::default());
        *p.length.lock().unwrap() = Some(1320.0);
        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        let round = run.compute_and_save_new_round("nelson").unwrap();
        run.inner.lock().unwrap().round = Some(round.clone());
        run.on_file_loaded(0);
        (r, p, run, round)
    }

    fn two_shows() -> Vec<Show> {
        vec![
            show("s1", "nelson", &["a", "b"]),
            show("s2", "nelson", &["c"]),
        ]
    }

    #[test]
    fn a_skip_leaves_its_episode_once_with_everything_about_it() {
        let (r, p, run, round) = loaded(&two_shows());
        *p.time.lock().unwrap() = Some(612.0);

        assert!(run.skip().ok());
        // A stray end of the skipped file, and later saves of the place,
        // add nothing.
        run.on_natural_end();
        run.save_resume();

        let leaves = r.leaves(&round[0].episode_id).unwrap();
        assert_eq!(leaves.len(), 1);
        let leave = &leaves[0];
        assert_eq!(leave.reason, LeaveReason::Skip);
        assert_eq!(leave.position, Some(612.0));
        assert_eq!(leave.duration, Some(1320.0));
        assert_eq!(leave.show_id, round[0].show_id);
        assert_eq!(leave.relative_path, round[0].relative_path);
        assert_eq!(leave.playlist, "nelson");
        assert_eq!(leave.computer, "TESTPC");
        assert!(!leave.left_at.is_empty());
        assert_eq!(run.leaves.count(), 0);
    }

    #[test]
    fn a_natural_end_leaves_at_the_episodes_length() {
        let (r, _p, run, round) = loaded(&two_shows());
        run.on_natural_end();
        assert_eq!(
            left(&r, &round[0].episode_id),
            [(LeaveReason::NaturalEnd, Some(1320.0))]
        );
    }

    #[test]
    fn previous_leaves_the_entry_it_steps_back_from_but_not_the_first() {
        let (r, p, run, round) = loaded(&two_shows());
        assert!(run.previous().ok());
        assert!(left(&r, &round[0].episode_id).is_empty());

        run.on_file_loaded(1);
        *p.time.lock().unwrap() = Some(50.0);
        assert!(run.previous().ok());
        assert_eq!(
            left(&r, &round[1].episode_id),
            [(LeaveReason::Previous, Some(50.0))]
        );
    }

    #[test]
    fn play_show_leaves_the_playing_episode_for_another_show_only() {
        let (r, p, run, round) = loaded(&two_shows());
        *p.time.lock().unwrap() = Some(75.0);
        assert!(run.play_show(&round[0].show_id).ok());
        assert!(left(&r, &round[0].episode_id).is_empty());

        assert!(run.play_show(&round[1].show_id).ok());
        assert_eq!(
            left(&r, &round[0].episode_id),
            [(LeaveReason::PlayShow, Some(75.0))]
        );
    }

    #[test]
    fn a_defer_leaves_its_episode() {
        let (r, p, run, round) = loaded(&two_shows());
        *p.time.lock().unwrap() = Some(30.0);
        assert!(run.defer().ok());
        assert_eq!(
            left(&r, &round[0].episode_id),
            [(LeaveReason::Defer, Some(30.0))]
        );
    }

    #[test]
    fn switching_playlists_leaves_the_episode_and_reselecting_does_not() {
        let r = replica(&[
            show("s1", "nelson", &["a"]),
            show("s3", "interesting", &["c"]),
        ]);
        let p = Arc::new(FakePlayer::default());
        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        let (_, round, _) = run.next_round_from_db().unwrap();
        run.inner.lock().unwrap().round = Some(round.clone());
        run.on_file_loaded(0);
        *p.time.lock().unwrap() = Some(400.0);

        assert!(run.select_playlist("nelson").ok());
        assert!(left(&r, "a").is_empty());
        assert!(run.select_playlist("interesting").ok());
        assert_eq!(left(&r, "a"), [(LeaveReason::PlaylistSwitch, Some(400.0))]);
    }

    #[test]
    fn catching_up_leaves_the_episode_and_offline_it_does_not() {
        let nas = Nas::new();
        let r = nas.replica(&two_shows());
        let p = Arc::new(FakePlayer::default());
        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        set_round(&run);
        run.on_file_loaded(0);
        let cur = run.current().unwrap();
        *p.time.lock().unwrap() = Some(90.0);

        nas.go_down(&r);
        run.check_database();
        assert!(run.reload_round().is_failure());
        assert_eq!(run.leaves.count(), 0);

        nas.come_back();
        run.check_database();
        assert!(run.reload_round().ok());
        assert_eq!(
            left(&r, &cur.episode_id),
            [(LeaveReason::RoundReload, Some(90.0))]
        );
    }

    #[test]
    fn closing_the_window_saves_the_place_and_leaves_the_episode() {
        let (r, p, run, round) = loaded(&two_shows());
        *p.time.lock().unwrap() = Some(700.0);
        run.close();
        assert_eq!(r.resume_pos(&round[0].episode_id).unwrap(), Some(700.0));
        assert_eq!(
            left(&r, &round[0].episode_id),
            [(LeaveReason::Close, Some(700.0))]
        );
    }

    #[test]
    fn a_leave_during_an_outage_lands_when_the_nas_returns_with_its_time() {
        let nas = Nas::new();
        let r = nas.replica(&two_shows());
        let p = Arc::new(FakePlayer::default());
        let run = runner(
            r.clone(),
            p.clone(),
            "nelson",
            StopFlag::new(),
            Callbacks::default(),
        );
        set_round(&run);
        run.on_file_loaded(0);
        let cur = run.current().unwrap();

        nas.go_down(&r);
        run.check_database();
        *p.time.lock().unwrap() = Some(420.0);
        assert!(run.skip().ok());
        assert_eq!(run.leaves.count(), 1);
        let skipped = chrono::Utc::now().to_rfc3339();
        std::thread::sleep(Duration::from_millis(5));

        nas.come_back();
        assert!(run.check_database().is_some());
        assert_eq!(run.leaves.count(), 0);
        let leaves = r.leaves(&cur.episode_id).unwrap();
        assert_eq!(leaves.len(), 1);
        assert_eq!(leaves[0].position, Some(420.0));
        assert!(
            leaves[0].left_at <= skipped,
            "{} after {skipped}",
            leaves[0].left_at
        );
    }

    #[test]
    fn leaves_left_by_a_closed_app_land_at_the_next_start() {
        let dir = tempfile::tempdir().unwrap();
        let list = dir.path().join("pending-leaves.jsonl");
        let r = replica(&two_shows());
        crate::pending::PendingList::open(list.clone())
            .add(&PlaybackLeave {
                id: "l1".into(),
                episode_id: "a".into(),
                show_id: "s1".into(),
                relative_path: "a.mkv".into(),
                playlist: "nelson".into(),
                position: Some(1200.0),
                duration: Some(1320.0),
                reason: LeaveReason::Close,
                computer: "TESTPC".into(),
                left_at: "2026-12-01T00:00:00Z".into(),
            })
            .unwrap();

        let run = Runner::new(
            r.clone(),
            pending(),
            Arc::new(LeaveLog::new(
                crate::pending::PendingList::open(list),
                "TESTPC",
            )),
            Arc::new(FakePlayer::default()),
            Arc::new(PlaylistChoice::in_memory(Some("nelson"))),
            StopFlag::new(),
            watching(),
            Callbacks::default(),
        );
        run.next_round_from_db().unwrap();

        assert_eq!(left(&r, "a"), [(LeaveReason::Close, Some(1200.0))]);
        assert_eq!(run.leaves.count(), 0);
    }
}
