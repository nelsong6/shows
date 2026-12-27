//! The watching cache's copier: keeps the loaded round's episodes copied from
//! the NAS, a few ahead of playback, on its own thread.
//!
//! Playback never waits for a whole round, nor for a copy when the NAS can be
//! played from. The player holds each episode's load for the moment it takes
//! to tell where to open it from ([`Copier::hold`]): its copy when that is
//! whole, else the NAS ([`crate::direct`]), and only when the link is too slow
//! for that does the load wait for the copy. The copier works in this order: the episode a load is waiting on, then the window (the
//! episode playing and the [`WINDOW`] − 1 after it, in list order), then a
//! check of every other entry, so the overlay can say which are already here.
//!
//! Near the round's end the window carries on into the next round as
//! [`Plan::ahead`] projects it, so a round's end never waits on a copy
//! (SHOWS-38).
//!
//! A copy goes on only while its episode is wanted: the one a load waits on,
//! or in the window when no load waits on another. Playback passing it, a
//! load waiting on another episode, or another round loading stops it at its
//! next chunk, so skipping never waits on an episode left behind (Nelson,
//! 2026-12-05, kb `shows-skip-never-waits-on-passed-copy`).
//!
//! A copy goes to `<file>.partial` and is renamed into place once whole, so a
//! file under its own name is complete; a copy cut short (stopped for another,
//! or the app closing) is kept and carried on from where it stopped if its
//! episode is wanted again, never started over.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::direct::{Direct, link_rate, needed_rate};
use crate::downloads::Downloads;
use crate::runner::{FileSyncProblem, FileSyncReport};

/// Episodes kept copied: the one playing and the four after it.
pub const WINDOW: usize = 5;
/// How long a failed copy waits before it is tried again.
pub const RETRY_AFTER: Duration = Duration::from_secs(10);
const REPORT_EVERY: Duration = Duration::from_millis(250);
const CHUNK: usize = 4 << 20;
/// How long a load waits for the NAS to answer before it counts as away.
const NAS_ANSWERS_IN: Duration = Duration::from_secs(5);
/// The same when a copy is here to play: its size is worth a check, not a wait.
const NAS_CONFIRMS_IN: Duration = Duration::from_secs(1);
/// While an episode plays from the NAS, copies go on only with this many
/// seconds of it already read ahead.
const FED: f64 = 10.0;
/// How long, added up, playback from the NAS may stand still for want of data
/// before the episode waits for its copy instead.
const STARVED_FOR: Duration = Duration::from_secs(5);

/// A round entry's file: where it is on the NAS and where playback reads it.
#[derive(Debug, Clone)]
pub struct CopyItem {
    pub episode_id: String,
    pub show_name: String,
    pub source: PathBuf,
    pub local: PathBuf,
}

/// What the copier works from: the loaded round, the next round's entries as
/// far as they can be told now, and where playback starts.
#[derive(Debug, Clone, Default)]
pub struct Plan {
    pub round: Vec<CopyItem>,
    /// The next round, projected from the library with every entry of this
    /// round counted watched. Only ever a copy target: a projection that turns
    /// out wrong (a defer, a show added) costs a copy, nothing else.
    pub ahead: Vec<CopyItem>,
    pub pos: usize,
}

/// What the copier knows of one round entry's file.
#[derive(Debug, Clone)]
enum FileState {
    /// Not checked yet.
    Unknown,
    /// Whole on disk when last looked at, with this many bytes. Anything can
    /// delete a cached file, so this is never taken as so when a file is about
    /// to be opened: see [`Copier::recheck`].
    Ready(u64),
    /// Downloaded, and deleted since by something other than Shows. Nothing
    /// brings it back until a person says so ([`Copier::download_again`]).
    Gone,
    /// On the NAS, not (wholly) on disk.
    Absent,
    /// Being copied now.
    Copying,
    /// The NAS answers and the file is not on it: nothing to wait for.
    Missing(String),
    /// The copy failed (the NAS unreachable, a disk error); tried again
    /// [`RETRY_AFTER`] after `at`.
    Failed { reason: String, at: Instant },
}

/// The copy in flight.
#[derive(Debug, Clone, PartialEq)]
pub struct CopyProgress {
    pub episode_id: String,
    pub show_name: String,
    pub copied: u64,
    pub total: u64,
    pub bytes_per_sec: f64,
}

/// The episode whose load is held until its file is copied.
#[derive(Debug, Clone, PartialEq)]
pub struct Waiting {
    pub episode_id: String,
    pub show_name: String,
    /// Why its last copy failed; it is tried again.
    pub problem: Option<String>,
}

/// The cache as the overlay shows it.
#[derive(Debug, Clone, Default)]
pub struct CacheReport {
    pub copying: Option<CopyProgress>,
    pub waiting: Option<Waiting>,
    /// The round's episodes whole on disk.
    pub ready: Vec<String>,
    pub sync: FileSyncReport,
}

/// Let the player open the held load of this number: its own file, or the
/// NAS's as [`Direct`] says.
pub type Release = Box<dyn Fn(u64, Option<Direct>) + Send + Sync>;
/// Playback from the NAS can't keep up: load the episode of this ID again,
/// which then waits for its copy.
pub type OnStarved = Box<dyn Fn(&str) + Send + Sync>;
/// How fast a file of this size on the NAS can be read, in bytes a second.
type Probe = Box<dyn Fn(&Path, u64) -> io::Result<f64> + Send + Sync>;
pub type OnReport = Box<dyn Fn(&CacheReport) + Send + Sync>;

struct Held {
    index: usize,
    hook: u64,
    /// Where to open it from isn't settled yet; until it is, nothing copies.
    /// Settled, a load still held waits for its copy.
    judging: bool,
}

/// The episode playing from the NAS.
struct Playing {
    index: usize,
    load: u64,
    /// The player has enough read ahead that copying can't starve it.
    fed: bool,
    /// Since when the player has stood still for want of data, and for how
    /// long it did before that.
    starved_since: Option<Instant>,
    starved: Duration,
}

/// Where a load is to be opened from.
enum Verdict {
    /// The copy here, of this many bytes.
    Local(u64),
    Direct(Direct),
    /// The link is too slow: wait for the copy.
    Copy,
    Missing(String),
    Failed(String),
}

struct State {
    /// Counts [`Copier::set_round`] calls, so a copy that finishes after the
    /// round changed is not recorded against the new one.
    generation: u64,
    /// The loaded round's entries, then the projected next round's.
    round: Vec<CopyItem>,
    /// How many of `round` are the loaded round's; only those are loaded.
    round_len: usize,
    states: Vec<FileState>,
    pos: usize,
    held: Option<Held>,
    direct: Option<Playing>,
    /// The entry the NAS couldn't keep up with. It waits for its copy until
    /// another entry is loaded.
    too_slow: Option<usize>,
    copying: Option<CopyProgress>,
    /// Files this round copied.
    copied: usize,
    stopped: bool,
    /// Something the overlay shows changed outside the copier's thread, which
    /// reports it: [`Copier::hold`] and [`Copier::abandon`] run inside the
    /// player's hand-over of a load and call nothing outside the copier.
    changed: bool,
}

/// The size of the file at `local`, if there is one with anything in it.
fn whole_here(local: &Path) -> Option<u64> {
    fs::metadata(local)
        .ok()
        .filter(|m| m.is_file() && m.len() > 0)
        .map(|m| m.len())
}

pub struct Copier {
    downloads: Arc<Downloads>,
    state: Mutex<State>,
    cv: Condvar,
    /// Let the player load the file a hold was waiting for.
    release: Release,
    on_report: Mutex<Option<OnReport>>,
    on_starved: Mutex<Option<OnStarved>>,
    probe: Probe,
    retry_after: Duration,
    starved_for: Duration,
}

/// What a copy pass ended with.
enum Fetched {
    Ready {
        copied: bool,
        bytes: u64,
    },
    Absent,
    Missing(String),
    /// Downloaded before, and deleted by something other than Shows.
    Gone,
    Failed(String),
    /// The copy stopped because its episode is no longer wanted; its
    /// `.partial` stays.
    Unwanted,
    Stopped,
}

/// How a copy ended.
enum CopyEnd {
    Done,
    /// Not wanted any more, for this reason.
    Unwanted(&'static str),
    /// The app is closing.
    Stopped,
}

impl Copier {
    pub fn new(release: Release, downloads: Arc<Downloads>) -> Arc<Copier> {
        Self::with(
            release,
            downloads,
            Box::new(link_rate),
            RETRY_AFTER,
            STARVED_FOR,
        )
    }

    fn with(
        release: Release,
        downloads: Arc<Downloads>,
        probe: Probe,
        retry_after: Duration,
        starved_for: Duration,
    ) -> Arc<Copier> {
        Arc::new(Copier {
            downloads,
            state: Mutex::new(State {
                generation: 0,
                round: Vec::new(),
                round_len: 0,
                states: Vec::new(),
                pos: 0,
                held: None,
                direct: None,
                too_slow: None,
                copying: None,
                copied: 0,
                stopped: false,
                changed: false,
            }),
            cv: Condvar::new(),
            release,
            on_report: Mutex::new(None),
            on_starved: Mutex::new(None),
            probe,
            retry_after,
            starved_for,
        })
    }

    pub fn set_on_starved(&self, f: OnStarved) {
        *self.on_starved.lock().unwrap() = Some(f);
    }

    pub fn set_on_report(&self, f: OnReport) {
        *self.on_report.lock().unwrap() = Some(f);
    }

    /// Start the copier's thread; it runs until [`Copier::stop`].
    pub fn spawn(self: &Arc<Self>) {
        let copier = self.clone();
        std::thread::Builder::new()
            .name("cache-copier".into())
            .spawn(move || copier.run())
            .expect("spawn cache copier");
    }

    /// The round now loaded, as `plan` lays it out. A copy of the old round
    /// stops at its next chunk, its `.partial` kept.
    pub fn set_round(&self, plan: Plan) {
        {
            let mut s = self.state.lock().unwrap();
            s.generation += 1;
            s.round_len = plan.round.len();
            s.round = plan.round;
            s.round.extend(plan.ahead);
            s.states = vec![FileState::Unknown; s.round.len()];
            for i in 0..s.round.len() {
                self.notice_gone(&mut s, i);
            }
            s.pos = plan.pos;
            s.held = None;
            s.direct = None;
            s.too_slow = None;
            s.copied = 0;
        }
        self.cv.notify_all();
        self.report();
    }

    /// The player is about to load round entry `index`, the file at `path`,
    /// and holds the load numbered `load`. True when it may open now: the file
    /// is whole on disk, looked at now, or isn't the round's. Otherwise the
    /// load goes through
    /// [`Release`] once it is settled where to open it from
    /// ([`Copier::settle`]), or is forgotten on [`Copier::abandon`].
    ///
    /// The player calls this inside its hand-over of the load, which
    /// navigation waits on, so it only records the load and wakes the
    /// threads that work on it. Playback has moved, so the window has too
    /// (SHOWS-35).
    pub fn hold(self: &Arc<Self>, index: usize, path: &str, load: u64) -> bool {
        let (open_now, why) = {
            let mut s = self.state.lock().unwrap();
            s.held = None;
            s.direct = None;
            if s.too_slow != Some(index) {
                s.too_slow = None;
            }
            s.changed = true;
            match s.round.get(index) {
                Some(item) if index < s.round_len && item.local == Path::new(path) => {
                    s.pos = index;
                    self.recheck(&mut s, index);
                    match s.states[index] {
                        // It fails to open, and playback stops there (A2, C13).
                        FileState::Gone => (true, "downloaded before, and gone"),
                        FileState::Ready(_) => (true, "on disk"),
                        _ => {
                            let settle = s.too_slow.is_none();
                            s.held = Some(Held {
                                index,
                                hook: load,
                                judging: settle,
                            });
                            match settle {
                                true => (false, "not known to be on disk"),
                                false => (false, "waiting for its copy"),
                            }
                        }
                    }
                }
                _ => (true, "not this round's entry"),
            }
        };
        self.cv.notify_all();
        log::info!("load {load}: entry {index} {path}: {why}");
        if !open_now {
            let copier = self.clone();
            std::thread::Builder::new()
                .name("load-settler".into())
                .spawn(move || copier.settle(load))
                .expect("spawn load settler");
        }
        open_now
    }

    /// Settle where the held load numbered `load` opens from, and see it
    /// through: a NAS that is away is asked again until it answers, and
    /// playback from it is watched for starving. Each load has its own thread
    /// for this, since a share that has gone can hang whoever asks it.
    fn settle(self: Arc<Self>, load: u64) {
        if self.state.lock().unwrap().too_slow.is_some() {
            // Settled already: it waits for its copy. Said from here, as the
            // copier may be hanging on a NAS that has gone.
            return self.report();
        }
        let mine = |s: &State| s.held.as_ref().is_some_and(|h| h.hook == load && h.judging);
        loop {
            let item = {
                let s = self.state.lock().unwrap();
                match &s.held {
                    Some(h) if h.hook == load && h.judging => s.round[h.index].clone(),
                    _ => return,
                }
            };
            let verdict = self.judge(&item);
            let mut s = self.state.lock().unwrap();
            if !mine(&s) {
                return;
            }
            let index = s.held.as_ref().map(|h| h.index).unwrap_or_default();
            let open = match verdict {
                Verdict::Local(bytes) => {
                    s.states[index] = FileState::Ready(bytes);
                    self.downloads.add(&item.local);
                    log::info!("load {load}: plays the copy here");
                    None
                }
                Verdict::Missing(reason) => {
                    s.states[index] = FileState::Missing(reason);
                    None
                }
                Verdict::Direct(direct) => {
                    s.direct = Some(Playing {
                        index,
                        load,
                        fed: false,
                        // Opening it waits on the NAS as well.
                        starved_since: Some(Instant::now()),
                        starved: Duration::ZERO,
                    });
                    log::info!("load {load}: plays from the NAS: {:?}", direct.source);
                    Some(direct)
                }
                Verdict::Copy => {
                    if let Some(held) = s.held.as_mut() {
                        held.judging = false;
                    }
                    drop(s);
                    self.cv.notify_all();
                    self.report();
                    log::info!(
                        "load {load}: waits for its copy, the NAS being too slow to play from"
                    );
                    return;
                }
                Verdict::Failed(reason) => {
                    log::warn!("load {load}: {:?}: {reason}", item.source);
                    s.states[index] = FileState::Failed {
                        reason,
                        at: Instant::now(),
                    };
                    drop(s);
                    self.report();
                    let s = self.state.lock().unwrap();
                    drop(
                        self.cv
                            .wait_timeout_while(s, self.retry_after, |s| mine(s) && !s.stopped)
                            .unwrap(),
                    );
                    continue;
                }
            };
            s.held = None;
            drop(s);
            self.cv.notify_all();
            let direct = open.is_some();
            (self.release)(load, open);
            self.report();
            if direct {
                self.watch(load);
            }
            return;
        }
    }

    /// Where `item`'s file is best opened from now.
    fn judge(self: &Arc<Self>, item: &CopyItem) -> Verdict {
        let here = whole_here(&item.local);
        let (answer, answers) = std::sync::mpsc::channel();
        let (copier, source) = (self.clone(), item.source.clone());
        std::thread::Builder::new()
            .name("nas-look".into())
            .spawn(move || {
                let size = fs::metadata(&source).map(|m| m.len()).map_err(|e| {
                    let gone = e.kind() == io::ErrorKind::NotFound && share_answers(&source);
                    (e, gone)
                });
                let rate = size.as_ref().ok().copied();
                let _ = answer.send(Look::Size(size));
                if let Some(size) = rate {
                    let _ = answer.send(Look::Rate((copier.probe)(&source, size)));
                }
            })
            .expect("spawn NAS look");
        let wait = match here {
            Some(_) => NAS_CONFIRMS_IN,
            None => NAS_ANSWERS_IN,
        };
        let cant_read = |e: &io::Error| {
            Verdict::Failed(format!("This PC can't read it from the NAS: {}", plain(e)))
        };
        let silent = || Verdict::Failed("The NAS isn't answering".into());
        let size = match (answers.recv_timeout(wait), here) {
            (Ok(Look::Size(Ok(size))), here) if here != Some(size) => size,
            // The NAS is away, or agrees: what was copied before plays.
            (_, Some(here)) => return Verdict::Local(here),
            (Ok(Look::Size(Err((_, true)))), None) => return Verdict::Missing(NOT_THERE.into()),
            (Ok(Look::Size(Err((e, false)))), None) => return cant_read(&e),
            _ => return silent(),
        };
        if size == 0 {
            return Verdict::Copy;
        }
        match answers.recv_timeout(NAS_ANSWERS_IN) {
            Ok(Look::Rate(Ok(rate))) => {
                let needed = needed_rate(size);
                log::info!(
                    "the NAS gives {:.1} MB/s, {:.1} needed: {:?}",
                    rate / 1e6,
                    needed / 1e6,
                    item.source
                );
                match rate >= needed {
                    true => Verdict::Direct(Direct {
                        source: item.source.clone(),
                        local: item.local.clone(),
                        size,
                    }),
                    false => Verdict::Copy,
                }
            }
            Ok(Look::Rate(Err(e))) => cant_read(&e),
            _ => silent(),
        }
    }

    /// Watch the load numbered `load` play from the NAS until playback leaves
    /// it. Starved too long, it is loaded again and waits for its copy.
    fn watch(&self, load: u64) {
        let playing = |s: &State| s.direct.as_ref().is_some_and(|d| d.load == load) && !s.stopped;
        let mut s = self.state.lock().unwrap();
        while playing(&s) {
            let Some(d) = &s.direct else { return };
            let starved = d.starved + d.starved_since.map_or(Duration::ZERO, |at| at.elapsed());
            if starved < self.starved_for {
                s = match d.starved_since {
                    Some(_) => {
                        self.cv
                            .wait_timeout(s, self.starved_for - starved)
                            .unwrap()
                            .0
                    }
                    None => self.cv.wait(s).unwrap(),
                };
                continue;
            }
            let index = d.index;
            let episode = s.round[index].episode_id.clone();
            s.too_slow = Some(index);
            s.direct = None;
            drop(s);
            log::warn!("load {load}: the NAS can't keep up; {episode} waits for its copy");
            if let Some(cb) = self.on_starved.lock().unwrap().as_ref() {
                cb(&episode);
            }
            return;
        }
    }

    /// How the player's reading ahead stands: the seconds it has, whether it
    /// has all it wants (or the rest of the file), and whether it stands still
    /// for want of data.
    pub fn buffered(&self, ahead: f64, full: bool, starving: bool) {
        let mut s = self.state.lock().unwrap();
        let Some(d) = s.direct.as_mut() else { return };
        let fed = !starving && (full || ahead >= FED);
        if d.fed == fed && d.starved_since.is_some() == starving {
            return;
        }
        d.fed = fed;
        match (starving, d.starved_since) {
            (true, None) => d.starved_since = Some(Instant::now()),
            (false, Some(at)) => {
                d.starved += at.elapsed();
                d.starved_since = None;
            }
            _ => {}
        }
        drop(s);
        self.cv.notify_all();
    }

    /// What is known to be wrong with entry `index`'s file, in words.
    pub fn problem(&self, index: usize) -> Option<String> {
        match self.state.lock().unwrap().states.get(index)? {
            FileState::Missing(reason) | FileState::Failed { reason, .. } => Some(reason.clone()),
            _ => None,
        }
    }

    /// When entry `index`'s downloaded file is gone: how many of the round's
    /// are, it included.
    pub fn gone(&self, index: usize) -> Option<usize> {
        let s = self.state.lock().unwrap();
        matches!(s.states.get(index)?, FileState::Gone).then(|| {
            let round = &s.states[..s.round_len];
            round
                .iter()
                .filter(|f| matches!(f, FileState::Gone))
                .count()
        })
    }

    /// A person was told entry `index`'s file is gone and pressed play: it is
    /// fetched like one that was never here.
    pub fn download_again(&self, index: usize) {
        let mut s = self.state.lock().unwrap();
        if matches!(s.states.get(index), Some(FileState::Gone)) {
            let local = s.round[index].local.clone();
            log::info!("fetching the lost {local:?} again, as asked");
            self.downloads.forget(|p| p == local);
            s.states[index] = FileState::Unknown;
        }
    }

    /// Look again at what was found on disk: entry `index`, about to be
    /// opened, and the window's.
    fn recheck(&self, s: &mut State, index: usize) {
        let mut look: Vec<usize> = window(s).collect();
        look.push(index);
        for i in look {
            self.notice_gone(s, i);
            if let FileState::Ready(bytes) = s.states[i]
                && whole_here(&s.round[i].local) != Some(bytes)
            {
                log::warn!("the downloaded file was changed: {:?}", s.round[i].local);
                s.states[i] = FileState::Unknown;
            }
        }
    }

    fn notice_gone(&self, s: &mut State, i: usize) {
        let was = matches!(s.states[i], FileState::Gone);
        let lost = self.downloads.lost(&s.round[i].local);
        if lost && !was {
            log::error!(
                "the downloaded {} is gone, and Shows didn't delete it: {:?}",
                s.round[i].show_name,
                s.round[i].local
            );
            s.states[i] = FileState::Gone;
        } else if was && !lost {
            s.states[i] = FileState::Unknown;
        }
    }

    /// The player dropped the held load numbered `load`: playback moved on
    /// before it opened, so it is no longer waited on.
    pub fn abandon(&self, load: u64) {
        let index = {
            let mut s = self.state.lock().unwrap();
            if !s.held.as_ref().is_some_and(|held| held.hook == load) {
                return;
            }
            s.changed = true;
            s.held.take().map(|held| held.index)
        };
        self.cv.notify_all();
        log::info!("load {load}: entry {index:?} dropped by the player");
    }

    /// Stop copying and let a held load go: the app is closing.
    pub fn stop(&self) {
        let held = {
            let mut s = self.state.lock().unwrap();
            s.stopped = true;
            s.direct = None;
            s.held.take()
        };
        self.cv.notify_all();
        if let Some(held) = held {
            (self.release)(held.hook, None);
        }
    }

    fn run(self: Arc<Self>) {
        loop {
            let (generation, index, item, copy) = {
                let mut s = self.state.lock().unwrap();
                loop {
                    if s.stopped {
                        return;
                    }
                    if s.changed {
                        s.changed = false;
                        drop(s);
                        self.report();
                        s = self.state.lock().unwrap();
                        continue;
                    }
                    let now = Instant::now();
                    if let Some((index, copy)) = next_task(&s, now, self.retry_after) {
                        s.states[index] = FileState::Copying;
                        break (s.generation, index, s.round[index].clone(), copy);
                    }
                    s = match next_retry(&s, now, self.retry_after) {
                        Some(wait) => self.cv.wait_timeout(s, wait).unwrap().0,
                        None => self.cv.wait(s).unwrap(),
                    };
                }
            };
            let fetched = self.fetch(&item, copy, generation, index);
            if matches!(fetched, Fetched::Ready { .. }) {
                self.downloads.add(&item.local);
            }
            if matches!(fetched, Fetched::Stopped) {
                return;
            }
            let release = {
                let mut s = self.state.lock().unwrap();
                s.copying = None;
                if s.generation != generation {
                    None
                } else {
                    s.states[index] = match fetched {
                        Fetched::Ready { copied, bytes } => {
                            if copied {
                                s.copied += 1;
                            }
                            FileState::Ready(bytes)
                        }
                        Fetched::Absent | Fetched::Unwanted => FileState::Absent,
                        Fetched::Missing(reason) => FileState::Missing(reason),
                        Fetched::Gone => FileState::Gone,
                        Fetched::Failed(reason) => {
                            log::warn!("copy failed: {:?}: {reason}", item.source);
                            FileState::Failed {
                                reason,
                                at: Instant::now(),
                            }
                        }
                        Fetched::Stopped => unreachable!("returned above"),
                    };
                    let settled = matches!(
                        s.states[index],
                        FileState::Ready(_) | FileState::Missing(_) | FileState::Gone
                    );
                    match &s.held {
                        Some(held) if held.index == index && settled => {
                            s.held.take().map(|held| held.hook)
                        }
                        _ => None,
                    }
                }
            };
            if let Some(hook) = release {
                (self.release)(hook, None);
            }
            self.report();
        }
    }

    /// Check `item`'s file, entry `index` of round `generation`, and copy it
    /// when `copy` and it isn't whole here.
    fn fetch(&self, item: &CopyItem, copy: bool, generation: u64, index: usize) -> Fetched {
        if self.downloads.lost(&item.local) {
            log::error!(
                "the downloaded {} is gone, and Shows didn't delete it: {:?}",
                item.show_name,
                item.local
            );
            return Fetched::Gone;
        }
        let local_len = whole_here(&item.local);
        let total = match fs::metadata(&item.source) {
            Ok(m) => m.len(),
            Err(e) => {
                if let Some(bytes) = local_len {
                    // The NAS is away: what was copied before plays on.
                    return Fetched::Ready {
                        copied: false,
                        bytes,
                    };
                }
                if e.kind() == io::ErrorKind::NotFound && share_answers(&item.source) {
                    return Fetched::Missing(NOT_THERE.into());
                }
                return Fetched::Failed(format!(
                    "This PC can't read it from the NAS: {}",
                    plain(&e)
                ));
            }
        };
        if total > 0 && local_len == Some(total) {
            return Fetched::Ready {
                copied: false,
                bytes: total,
            };
        }
        if !copy {
            return Fetched::Absent;
        }
        log::info!(
            "copy start: show={} episode={} source={:?} local={:?} bytes={total}",
            item.show_name,
            item.episode_id,
            item.source,
            item.local
        );
        match self.copy(item, total, generation, index) {
            Ok(CopyEnd::Done) => {
                log::info!("copy done: {:?}", item.local);
                Fetched::Ready {
                    copied: true,
                    bytes: total,
                }
            }
            Ok(CopyEnd::Unwanted(why)) => {
                log::info!("copy stopped, its part kept: {:?}: {why}", item.local);
                Fetched::Unwanted
            }
            Ok(CopyEnd::Stopped) => Fetched::Stopped,
            Err(e) => Fetched::Failed(format!("The copy to this PC stopped: {}", plain(&e))),
        }
    }

    /// Copy `item`, entry `index` of round `generation`, into place through its
    /// `.partial` file, carrying on from what an earlier copy left there. It
    /// checks before each chunk that the episode is still wanted.
    fn copy(
        &self,
        item: &CopyItem,
        total: u64,
        generation: u64,
        index: usize,
    ) -> io::Result<CopyEnd> {
        if let Some(parent) = item.local.parent() {
            fs::create_dir_all(parent)?;
        }
        let partial = partial_path(&item.local);
        let mut out = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&partial)?;
        let mut done = out.metadata()?.len();
        if done > total {
            out.set_len(0)?;
            done = 0;
        }
        let mut src = File::open(&item.source)?;
        src.seek(SeekFrom::Start(done))?;
        let mut started = Instant::now();
        let resumed_at = done;
        let mut last_report = Instant::now() - REPORT_EVERY;
        let mut buf = vec![0u8; CHUNK];
        loop {
            {
                let mut s = self.state.lock().unwrap();
                let asked = Instant::now();
                loop {
                    if s.stopped {
                        return Ok(CopyEnd::Stopped);
                    }
                    if let Err(why) = wanted(&s, generation, index) {
                        return Ok(CopyEnd::Unwanted(why));
                    }
                    if !gives_way(&s) {
                        break;
                    }
                    s = self.cv.wait(s).unwrap();
                }
                // Its speed is of the time it ran.
                started += asked.elapsed();
            }
            if last_report.elapsed() >= REPORT_EVERY {
                last_report = Instant::now();
                let elapsed = started.elapsed().as_secs_f64();
                let progress = CopyProgress {
                    episode_id: item.episode_id.clone(),
                    show_name: item.show_name.clone(),
                    copied: done,
                    total,
                    bytes_per_sec: if elapsed > 0.5 {
                        (done - resumed_at) as f64 / elapsed
                    } else {
                        0.0
                    },
                };
                self.state.lock().unwrap().copying = Some(progress);
                self.report();
            }
            let n = src.read(&mut buf)?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])?;
            done += n as u64;
        }
        out.flush()?;
        drop(out);
        if done != total {
            fs::remove_file(&partial)?;
            return Err(io::Error::other(format!(
                "the file on the NAS changed while it copied ({done} of {total} bytes)"
            )));
        }
        fs::rename(&partial, &item.local)?;
        Ok(CopyEnd::Done)
    }

    fn report(&self) {
        let report = {
            let s = self.state.lock().unwrap();
            build_report(&s)
        };
        if let Some(cb) = self.on_report.lock().unwrap().as_ref() {
            cb(&report);
        }
    }
}

/// Said of a downloaded file that is gone.
pub const GONE: &str = "It was downloaded to this PC, and the file is gone. Shows didn't delete it";
const NOT_THERE: &str = "It isn't on the NAS";

/// What a look at a file on the NAS finds, in this order. A file not found
/// says whether the share answers without it.
enum Look {
    Size(Result<u64, (io::Error, bool)>),
    Rate(io::Result<f64>),
}

/// Whether copying leaves the NAS to playback for now: a load is being
/// settled, or an episode plays from the NAS with little read ahead.
fn gives_way(s: &State) -> bool {
    s.held.as_ref().is_some_and(|h| h.judging) || s.direct.as_ref().is_some_and(|d| !d.fed)
}

/// The next file to work on, and whether to copy it (or only check it): the
/// held load's, then the window's, then a check of the rest of the round.
fn next_task(s: &State, now: Instant, retry_after: Duration) -> Option<(usize, bool)> {
    let wants_copy = |state: &FileState| match state {
        FileState::Unknown | FileState::Absent => true,
        FileState::Failed { at, .. } => now >= *at + retry_after,
        _ => false,
    };
    if gives_way(s) {
        return None;
    }
    if let Some(held) = &s.held
        && wants_copy(&s.states[held.index])
    {
        return Some((held.index, true));
    }
    if let Some(i) = window(s).into_iter().find(|&i| wants_copy(&s.states[i])) {
        return Some((i, true));
    }
    s.states
        .iter()
        .position(|state| matches!(state, FileState::Unknown))
        .map(|i| (i, false))
}

/// The entries kept copied: the playing one and the [`WINDOW`] − 1 after it
/// in list order, carrying on into the next round's.
fn window(s: &State) -> std::ops::Range<usize> {
    let start = s.pos.min(s.round.len());
    start..(start + WINDOW).min(s.round.len())
}

/// Whether entry `index` of round `generation` is still worth copying: the
/// load waiting is on it, or no load waits on another and it is in the window.
/// Playback passing it means the viewer won't watch it now, so it gets no
/// priority at all (kb `shows-skip-never-waits-on-passed-copy`).
fn wanted(s: &State, generation: u64, index: usize) -> Result<(), &'static str> {
    if s.generation != generation {
        return Err("another round loaded");
    }
    match &s.held {
        Some(held) if held.index == index => return Ok(()),
        Some(_) => return Err("a load is waiting on another episode"),
        None => {}
    }
    if index < s.pos {
        return Err("playback passed it");
    }
    if !window(s).contains(&index) {
        return Err("playback moved back, out of the window's reach");
    }
    Ok(())
}

/// How long until a failed copy that is still wanted is due again.
fn next_retry(s: &State, now: Instant, retry_after: Duration) -> Option<Duration> {
    if gives_way(s) {
        return None;
    }
    let window = window(s);
    let held = s.held.as_ref().map(|h| h.index);
    s.states
        .iter()
        .enumerate()
        .filter(|(i, _)| window.contains(i) || Some(*i) == held)
        .filter_map(|(_, state)| match state {
            FileState::Failed { at, .. } => {
                Some((*at + retry_after).saturating_duration_since(now))
            }
            _ => None,
        })
        .min()
}

fn build_report(s: &State) -> CacheReport {
    let mut sync = FileSyncReport {
        copied: s.copied,
        ..FileSyncReport::default()
    };
    let mut ready = Vec::new();
    // The sync counts are the loaded round's; the next round's entries only
    // add to `ready`.
    for (i, (item, state)) in s.round.iter().zip(&s.states).enumerate() {
        if i >= s.round_len {
            if matches!(state, FileState::Ready(_)) {
                ready.push(item.episode_id.clone());
            }
            continue;
        }
        let problem = match state {
            FileState::Ready(_) => {
                sync.cached += 1;
                ready.push(item.episode_id.clone());
                None
            }
            FileState::Missing(reason) => {
                sync.missing += 1;
                Some(reason.clone())
            }
            FileState::Gone => {
                sync.gone += 1;
                Some(GONE.into())
            }
            FileState::Failed { reason, .. } => {
                sync.failed += 1;
                Some(reason.clone())
            }
            _ => None,
        };
        if let Some(reason) = problem
            && sync.problems.len() < 5
        {
            sync.problems.push(FileSyncProblem {
                episode_id: item.episode_id.clone(),
                show_name: item.show_name.clone(),
                source_path: item.source.to_string_lossy().into_owned(),
                local_path: item.local.to_string_lossy().into_owned(),
                reason,
            });
        }
    }
    // A load being settled opens in a moment, unless the NAS is away.
    let waits = |h: &&Held| !h.judging || matches!(s.states[h.index], FileState::Failed { .. });
    let waiting = s.held.as_ref().filter(waits).map(|held| {
        let item = &s.round[held.index];
        Waiting {
            episode_id: item.episode_id.clone(),
            show_name: item.show_name.clone(),
            problem: match &s.states[held.index] {
                FileState::Failed { reason, .. } => Some(reason.clone()),
                _ => None,
            },
        }
    });
    CacheReport {
        copying: s.copying.clone(),
        waiting,
        ready,
        sync,
    }
}

/// An I/O error as a sentence for the screen: Windows' own description,
/// without the trailing "(os error N)" that means nothing to the reader.
fn plain(e: &io::Error) -> String {
    let text = e.to_string();
    let text = match text.rfind(" (os error ") {
        Some(at) if text.ends_with(')') => &text[..at],
        _ => &text,
    };
    text.trim_end_matches('.').to_string()
}

/// `local` with `.partial` after its whole name.
pub fn partial_path(local: &Path) -> PathBuf {
    let mut name = local.as_os_str().to_os_string();
    name.push(".partial");
    PathBuf::from(name)
}

/// Whether the share or drive `path` is on answers, so a file not found on it
/// is really not there rather than the NAS being away.
fn share_answers(path: &Path) -> bool {
    if !cfg!(windows) && path.starts_with(crate::nas::root()) {
        return crate::nas::answers();
    }
    path.ancestors()
        .filter(|a| !a.as_os_str().is_empty())
        .last()
        .is_some_and(|root| fs::metadata(root).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc;

    struct Rig {
        _dir: tempfile::TempDir,
        nas: PathBuf,
        cache: PathBuf,
        copier: Arc<Copier>,
        released: Arc<Mutex<Vec<u64>>>,
        /// What each release said to play from the NAS, if it did.
        direct: Arc<Mutex<Vec<Option<Direct>>>>,
        reports: Arc<AtomicU64>,
    }

    /// `round` loaded at `pos`, nothing passed, no next round projected.
    fn plan(round: Vec<CopyItem>, pos: usize) -> Plan {
        Plan {
            round,
            pos,
            ..Plan::default()
        }
    }

    impl Rig {
        /// A link too slow to play from: a load waits for its copy.
        fn new() -> Rig {
            Rig::with_link(0.0)
        }

        /// A link that gives `rate` bytes a second.
        fn with_link(rate: f64) -> Rig {
            let dir = tempfile::tempdir().unwrap();
            let nas = dir.path().join("nas");
            let cache = dir.path().join("cache");
            fs::create_dir_all(&nas).unwrap();
            let released = Arc::new(Mutex::new(Vec::new()));
            let sink = released.clone();
            let direct = Arc::new(Mutex::new(Vec::new()));
            let from = direct.clone();
            let copier = Copier::with(
                Box::new(move |load, direct| {
                    from.lock().unwrap().push(direct);
                    sink.lock().unwrap().push(load);
                }),
                Downloads::open(dir.path().join("downloads")),
                Box::new(move |_, _| Ok(rate)),
                Duration::from_millis(200),
                Duration::from_millis(300),
            );
            let reports = Arc::new(AtomicU64::new(0));
            let count = reports.clone();
            copier.set_on_report(Box::new(move |_| {
                count.fetch_add(1, Ordering::SeqCst);
            }));
            Rig {
                _dir: dir,
                nas,
                cache,
                copier,
                released,
                direct,
                reports,
            }
        }

        /// A round of `n` episodes of `bytes` each on the NAS.
        fn round(&self, n: usize, bytes: usize) -> Vec<CopyItem> {
            (0..n)
                .map(|i| {
                    let source = self.nas.join(format!("e{i}.mkv"));
                    fs::write(&source, vec![i as u8; bytes]).unwrap();
                    CopyItem {
                        episode_id: format!("e{i}"),
                        show_name: format!("Show {i}"),
                        source,
                        local: self.cache.join("Show").join(format!("e{i}.mkv")),
                    }
                })
                .collect()
        }

        fn wait_until(&self, what: &str, ready: impl Fn() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !ready() {
                assert!(Instant::now() < deadline, "timed out waiting for {what}");
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        fn released(&self) -> Vec<u64> {
            self.released.lock().unwrap().clone()
        }
    }

    #[test]
    fn a_held_load_is_released_once_its_file_is_copied() {
        let rig = Rig::new();
        let round = rig.round(3, 1000);
        let first = round[0].local.clone();
        rig.copier.set_round(plan(round, 0));
        rig.copier.hold(0, &first.to_string_lossy(), 7);
        rig.copier.spawn();

        rig.wait_until("the release", || rig.released() == vec![7]);
        assert_eq!(fs::read(&first).unwrap(), vec![0u8; 1000]);
        assert!(!partial_path(&first).exists());
        rig.copier.stop();
    }

    #[test]
    fn the_window_is_copied_ahead_and_the_rest_only_checked() {
        let rig = Rig::new();
        let round = rig.round(WINDOW + 3, 10);
        let locals: Vec<_> = round.iter().map(|i| i.local.clone()).collect();
        rig.copier.set_round(plan(round, 1));
        rig.copier.spawn();

        rig.wait_until("the window", || {
            locals[1..=WINDOW].iter().all(|p| p.exists())
        });
        // Every entry gets checked; none outside the window is copied.
        rig.wait_until("the check", || {
            let s = rig.copier.state.lock().unwrap();
            !s.states
                .iter()
                .any(|st| matches!(st, FileState::Unknown | FileState::Copying))
        });
        assert!(!locals[0].exists());
        assert!(!locals[WINDOW + 1].exists());
        assert!(!locals[WINDOW + 2].exists());
        rig.copier.stop();
    }

    #[test]
    fn playing_a_copied_episode_moves_the_window_ahead() {
        // SHOWS-35: the window was copied and the rest of the round checked,
        // so the copier sleeps. Playing on into episodes already copied must
        // wake it to copy the ones the window now reaches.
        let rig = Rig::new();
        let round = rig.round(WINDOW + 2, 10);
        let locals: Vec<_> = round.iter().map(|i| i.local.clone()).collect();
        rig.copier.set_round(plan(round, 0));
        rig.copier.spawn();
        rig.wait_until("the first window and the check", || {
            let s = rig.copier.state.lock().unwrap();
            !s.states
                .iter()
                .any(|st| matches!(st, FileState::Unknown | FileState::Copying))
        });
        assert!(!locals[WINDOW].exists());

        assert!(rig.copier.hold(2, &locals[2].to_string_lossy(), 9));
        rig.wait_until("the window two on", || {
            locals[WINDOW].exists() && locals[WINDOW + 1].exists()
        });
        rig.copier.stop();
    }

    #[test]
    fn a_file_already_whole_opens_at_once() {
        let rig = Rig::new();
        let round = rig.round(1, 10);
        let local = round[0].local.clone();
        fs::create_dir_all(local.parent().unwrap()).unwrap();
        fs::write(&local, vec![0u8; 10]).unwrap();
        rig.copier.set_round(plan(round, 0));
        rig.copier.spawn();
        rig.wait_until("the check", || {
            matches!(
                rig.copier.state.lock().unwrap().states[0],
                FileState::Ready(_)
            )
        });

        assert!(rig.copier.hold(0, &local.to_string_lossy(), 3));
        assert!(
            rig.released().is_empty(),
            "it opens now, not through a release"
        );
        rig.copier.stop();
    }

    #[test]
    fn a_truncated_cached_file_is_copied_again() {
        let rig = Rig::new();
        let round = rig.round(1, 100);
        let local = round[0].local.clone();
        fs::create_dir_all(local.parent().unwrap()).unwrap();
        fs::write(&local, vec![0u8; 40]).unwrap();
        rig.copier.set_round(plan(round, 0));
        rig.copier.hold(0, &local.to_string_lossy(), 1);
        rig.copier.spawn();

        rig.wait_until("the release", || rig.released() == vec![1]);
        assert_eq!(fs::metadata(&local).unwrap().len(), 100);
        rig.copier.stop();
    }

    #[test]
    fn a_partial_copy_carries_on_where_it_stopped() {
        let rig = Rig::new();
        let round = rig.round(1, 100);
        let local = round[0].local.clone();
        fs::create_dir_all(local.parent().unwrap()).unwrap();
        // An earlier copy stopped 30 bytes in; marked so a restart would show.
        fs::write(partial_path(&local), vec![9u8; 30]).unwrap();
        rig.copier.set_round(plan(round, 0));
        rig.copier.hold(0, &local.to_string_lossy(), 1);
        rig.copier.spawn();

        rig.wait_until("the release", || rig.released() == vec![1]);
        let bytes = fs::read(&local).unwrap();
        assert_eq!(bytes.len(), 100);
        assert_eq!(&bytes[..30], &[9u8; 30]);
        assert_eq!(&bytes[30..], &[0u8; 70]);
        rig.copier.stop();
    }

    /// Four downloaded episodes, then deleted by something other than Shows, as
    /// on Dec 24.
    fn deleted() -> (Rig, Vec<CopyItem>) {
        let rig = Rig::with_link(1e12);
        let round = rig.round(4, 100);
        rig.copier.set_round(plan(round.clone(), 0));
        rig.copier.spawn();
        rig.wait_until("the copies", || {
            let s = rig.copier.state.lock().unwrap();
            s.states.iter().all(|f| matches!(f, FileState::Ready(_)))
        });
        for item in &round {
            fs::remove_file(&item.local).unwrap();
        }
        (rig, round)
    }

    #[test]
    fn a_downloaded_file_that_is_gone_is_neither_fetched_again_nor_played_from_the_nas() {
        let (rig, round) = deleted();
        let next = round[1].local.to_string_lossy().into_owned();
        // It is let go to open the file that isn't there, which stops playback.
        assert!(rig.copier.hold(1, &next, 1));
        assert_eq!(rig.copier.gone(1), Some(3), "it and the window's");
        // Nor by another load of the round, which a restart is too.
        rig.copier.set_round(plan(round.clone(), 1));
        assert!(rig.copier.hold(1, &next, 2));
        assert_eq!(rig.copier.gone(1), Some(4));
        assert!(rig.released().is_empty(), "nothing was sent to the NAS");
        assert!(round.iter().all(|i| !i.local.exists()));
        rig.copier.stop();
    }

    #[test]
    fn a_person_who_presses_play_on_a_lost_episode_gets_that_one_back() {
        let (rig, round) = deleted();
        let next = round[1].local.to_string_lossy().into_owned();
        assert!(rig.copier.hold(1, &next, 1));
        rig.copier.download_again(1);
        assert!(!rig.copier.hold(1, &next, 2));
        rig.wait_until("the release", || rig.released() == vec![2]);
        assert!(rig.direct.lock().unwrap()[0].is_some());
        assert_eq!(rig.copier.gone(2), Some(2), "the others stay lost");
        rig.copier.stop();
    }

    #[test]
    fn a_file_missing_from_the_nas_releases_its_load_and_is_reported() {
        let rig = Rig::new();
        let round = rig.round(2, 10);
        fs::remove_file(&round[0].source).unwrap();
        let local = round[0].local.clone();
        rig.copier.set_round(plan(round, 0));
        rig.copier.hold(0, &local.to_string_lossy(), 5);
        rig.copier.spawn();

        rig.wait_until("the release", || rig.released() == vec![5]);
        let report = build_report(&rig.copier.state.lock().unwrap());
        assert_eq!(report.sync.missing, 1);
        assert_eq!(report.sync.problems[0].episode_id, "e0");
        rig.copier.stop();
    }

    #[test]
    fn a_load_of_another_file_is_never_held() {
        let rig = Rig::new();
        let round = rig.round(1, 10);
        rig.copier.set_round(plan(round, 0));
        assert!(rig.copier.hold(0, "somewhere-else.mkv", 4));
        assert!(rig.copier.hold(9, "out-of-the-round.mkv", 6));
        assert!(rig.copier.state.lock().unwrap().held.is_none());
    }

    #[test]
    fn a_new_hold_replaces_one_navigation_left_behind() {
        let rig = Rig::new();
        let round = rig.round(2, 10);
        let (a, b) = (round[0].local.clone(), round[1].local.clone());
        rig.copier.set_round(plan(round, 0));
        assert!(!rig.copier.hold(0, &a.to_string_lossy(), 1));
        assert!(!rig.copier.hold(1, &b.to_string_lossy(), 2));
        rig.copier.spawn();

        // The newer hold is the one waited on; the one before it was let go
        // by the player when it moved on, and playback has passed it.
        rig.wait_until("the release", || rig.released() == vec![2]);
        rig.wait_until("the check", || {
            let s = rig.copier.state.lock().unwrap();
            !s.states
                .iter()
                .any(|st| matches!(st, FileState::Unknown | FileState::Copying))
        });
        assert!(b.exists());
        assert!(!a.exists());
        rig.copier.stop();
    }

    #[test]
    fn an_abandoned_load_is_never_released() {
        let rig = Rig::new();
        let round = rig.round(1, 10);
        let local = round[0].local.clone();
        rig.copier.set_round(plan(round, 0));
        assert!(!rig.copier.hold(0, &local.to_string_lossy(), 4));
        rig.copier.abandon(4);
        rig.copier.spawn();

        // Still the window's, so it is copied; nothing waits on it.
        rig.wait_until("the copy", || local.exists());
        rig.wait_until("the check", || {
            let s = rig.copier.state.lock().unwrap();
            matches!(s.states[0], FileState::Ready(_))
        });
        assert!(rig.released().is_empty());
        rig.copier.stop();
    }

    /// Hold the copier's thread at the start of the first copy, until the
    /// test lets it read on: a copy in flight, caught without timing. The
    /// list is the order copies started in (each reports as it starts).
    fn gate_first_copy(
        rig: &Rig,
    ) -> (
        mpsc::Receiver<String>,
        mpsc::Sender<()>,
        Arc<Mutex<Vec<String>>>,
    ) {
        let (copying_tx, copying) = mpsc::channel();
        let (go, go_rx) = mpsc::channel::<()>();
        let (copying_tx, go_rx) = (Mutex::new(Some(copying_tx)), Mutex::new(go_rx));
        let started = Arc::new(Mutex::new(Vec::<String>::new()));
        let order = started.clone();
        rig.copier.set_on_report(Box::new(move |report| {
            let Some(progress) = &report.copying else {
                return;
            };
            {
                let mut order = order.lock().unwrap();
                if order.last() != Some(&progress.episode_id) {
                    order.push(progress.episode_id.clone());
                }
            }
            if let Some(tx) = copying_tx.lock().unwrap().take() {
                tx.send(progress.episode_id.clone()).unwrap();
                go_rx.lock().unwrap().recv().unwrap();
            }
        }));
        (copying, go, started)
    }

    #[test]
    fn skipping_past_an_episode_stops_its_copy_and_never_waits_on_it() {
        // Nelson, 2026-12-05: "skipping shouldn't mean you have to wait if the
        // user has indicated they aren't going to watch it."
        let rig = Rig::new();
        let round = rig.round(3, 10);
        // Bigger than a chunk, so the copy is caught part way.
        let total = CHUNK + 1000;
        fs::write(&round[0].source, vec![7u8; total]).unwrap();
        let locals: Vec<_> = round.iter().map(|i| i.local.clone()).collect();
        let (copying, go, _) = gate_first_copy(&rig);
        rig.copier.set_round(plan(round, 0));
        assert!(!rig.copier.hold(0, &locals[0].to_string_lossy(), 1));
        rig.copier.spawn();

        assert_eq!(copying.recv().unwrap(), "e0");
        // The viewer skips to e1 while e0 copies.
        assert!(!rig.copier.hold(1, &locals[1].to_string_lossy(), 2));
        go.send(()).unwrap();

        rig.wait_until("e1's release", || rig.released() == vec![2]);
        rig.wait_until("the check", || {
            let s = rig.copier.state.lock().unwrap();
            !s.states
                .iter()
                .any(|st| matches!(st, FileState::Unknown | FileState::Copying))
        });
        // e0 stopped part way; its part stays, and nothing takes it up.
        assert!(!locals[0].exists());
        let part = fs::metadata(partial_path(&locals[0])).unwrap().len();
        assert!(part > 0 && part < total as u64, "{part} of {total}");
        assert!(locals[1].exists() && locals[2].exists());
        rig.copier.stop();
    }

    #[test]
    fn a_window_copy_gives_way_to_a_waiting_load_and_then_carries_on() {
        let rig = Rig::new();
        let round = rig.round(WINDOW + 3, 10);
        let locals: Vec<_> = round.iter().map(|i| i.local.clone()).collect();
        // Playing e3: e3 and e4 are here, e5 is next to copy.
        for i in [3, 4] {
            fs::create_dir_all(locals[i].parent().unwrap()).unwrap();
            fs::write(&locals[i], vec![i as u8; 10]).unwrap();
        }
        let big = vec![5u8; CHUNK + 1000];
        fs::write(&round[5].source, &big).unwrap();
        let (copying, go, started) = gate_first_copy(&rig);
        rig.copier.set_round(plan(round, 3));
        rig.copier.spawn();

        assert_eq!(copying.recv().unwrap(), "e5");
        // The viewer steps back to e2, not on disk: e5 is still in the window.
        assert!(!rig.copier.hold(2, &locals[2].to_string_lossy(), 7));
        go.send(()).unwrap();

        rig.wait_until("e2's release", || rig.released() == vec![7]);
        rig.wait_until("e5 whole", || locals[5].exists());
        assert_eq!(fs::read(&locals[5]).unwrap(), big);
        // e2 went first, then e5 carried on.
        assert_eq!(started.lock().unwrap()[..3], ["e5", "e2", "e5"]);
        rig.copier.stop();
    }

    /// The window of a copier holding `round` entries plus `ahead` next-round
    /// ones, at `pos`.
    fn window_of(round: usize, ahead: usize, pos: usize) -> Vec<usize> {
        let item = |i: usize| CopyItem {
            episode_id: format!("e{i}"),
            show_name: String::new(),
            source: PathBuf::new(),
            local: PathBuf::new(),
        };
        let copier = Copier::new(
            Box::new(|_, _| {}),
            Downloads::open(tempfile::tempdir().unwrap().path().join("downloads")),
        );
        copier.set_round(Plan {
            round: (0..round).map(item).collect(),
            ahead: (round..round + ahead).map(item).collect(),
            pos,
        });
        window(&copier.state.lock().unwrap()).collect()
    }

    #[test]
    fn the_window_carries_on_into_the_next_round() {
        // SHOWS-38: near a round's end the next round's first episodes are
        // copied, so the round's end never waits on a copy.
        assert_eq!(window_of(21, 21, 19), vec![19, 20, 21, 22, 23]);
        assert_eq!(window_of(21, 21, 3), vec![3, 4, 5, 6, 7]);
        // With no next round to project, the window is what is left.
        assert_eq!(window_of(4, 0, 2), vec![2, 3]);
    }

    #[test]
    fn the_next_rounds_files_are_not_counted_as_this_rounds() {
        let rig = Rig::new();
        let round = rig.round(2, 10);
        let ahead: Vec<_> = rig.round(4, 10).into_iter().skip(2).collect();
        let ahead_locals: Vec<_> = ahead.iter().map(|i| i.local.clone()).collect();
        rig.copier.set_round(Plan {
            round,
            ahead,
            pos: 0,
        });
        rig.copier.spawn();
        rig.wait_until("the next round's copies", || {
            ahead_locals.iter().all(|p| p.exists())
        });
        rig.wait_until("the check", || {
            let s = rig.copier.state.lock().unwrap();
            !s.states
                .iter()
                .any(|st| matches!(st, FileState::Unknown | FileState::Copying))
        });
        let report = build_report(&rig.copier.state.lock().unwrap());
        assert_eq!(report.sync.cached, 2);
        assert_eq!(report.ready.len(), 4);
        // A load never takes a next-round entry for this round's.
        assert!(rig.copier.hold(2, &ahead_locals[0].to_string_lossy(), 1));
        rig.copier.stop();
    }

    #[test]
    fn a_failure_reads_without_its_os_error_number() {
        let e = io::Error::from_raw_os_error(53);
        let text = plain(&e);
        assert!(!text.contains("os error"), "{text}");
        assert!(!text.ends_with('.'), "{text}");
        assert_eq!(plain(&io::Error::other("disk full")), "disk full");
    }

    #[test]
    fn stopping_releases_a_held_load() {
        let rig = Rig::new();
        let round = rig.round(1, 10);
        let local = round[0].local.clone();
        rig.copier.set_round(plan(round, 0));
        rig.copier.hold(0, &local.to_string_lossy(), 8);
        rig.copier.stop();
        assert_eq!(rig.released(), vec![8]);
        assert!(rig.reports.load(Ordering::SeqCst) > 0);
    }

    /// A link as fast as the house's.
    const FAST: f64 = 100e6;

    #[test]
    fn an_uncached_episode_opens_from_the_nas_and_is_copied_once_fed() {
        let rig = Rig::with_link(FAST);
        let round = rig.round(2, 1000);
        let first = round[0].clone();
        let waited = Arc::new(AtomicU64::new(0));
        let count = waited.clone();
        rig.copier.set_on_report(Box::new(move |report| {
            if report.waiting.is_some() {
                count.fetch_add(1, Ordering::SeqCst);
            }
        }));
        rig.copier.set_round(plan(round, 0));
        rig.copier.spawn();
        assert!(!rig.copier.hold(0, &first.local.to_string_lossy(), 1));

        rig.wait_until("the release", || rig.released() == vec![1]);
        assert_eq!(
            rig.direct.lock().unwrap()[0],
            Some(Direct {
                source: first.source.clone(),
                local: first.local.clone(),
                size: 1000,
            })
        );
        assert_eq!(waited.load(Ordering::SeqCst), 0, "nobody is told to wait");
        // Little is read ahead yet, so the NAS is left to playback.
        rig.copier.buffered(1.0, false, false);
        std::thread::sleep(Duration::from_millis(100));
        assert!(!first.local.exists());
        rig.copier.buffered(FED, false, false);
        rig.wait_until("the copy", || first.local.exists());
        // Its next load is the copy's.
        rig.wait_until("the copy to count", || {
            matches!(
                rig.copier.state.lock().unwrap().states[0],
                FileState::Ready(_)
            )
        });
        assert!(rig.copier.hold(0, &first.local.to_string_lossy(), 2));
        rig.copier.stop();
    }

    #[test]
    fn a_cached_episode_not_checked_yet_opens_its_copy_with_or_without_the_nas() {
        for away in [false, true] {
            let rig = Rig::with_link(FAST);
            let round = rig.round(1, 10);
            let item = round[0].clone();
            fs::create_dir_all(item.local.parent().unwrap()).unwrap();
            fs::write(&item.local, vec![0u8; 10]).unwrap();
            if away {
                fs::remove_dir_all(&rig.nas).unwrap();
            }
            rig.copier.set_round(plan(round, 0));
            // The copier isn't even running: a load never waits on what it does.
            rig.copier.hold(0, &item.local.to_string_lossy(), 1);
            rig.wait_until("the release", || rig.released() == vec![1]);
            assert_eq!(rig.direct.lock().unwrap()[0], None, "NAS away: {away}");
        }
    }

    #[test]
    fn playback_the_nas_starves_waits_for_the_copy_until_another_episode_loads() {
        let rig = Rig::with_link(FAST);
        let round = rig.round(2, 1000);
        let locals: Vec<_> = round.iter().map(|i| i.local.clone()).collect();
        let (starved_tx, starved) = mpsc::channel();
        let starved_tx = Mutex::new(starved_tx);
        rig.copier.set_on_starved(Box::new(move |id| {
            starved_tx.lock().unwrap().send(id.to_string()).unwrap();
        }));
        // The copier's thread isn't running yet, as if it hung on the NAS.
        rig.copier.set_round(plan(round, 0));
        rig.copier.hold(0, &locals[0].to_string_lossy(), 1);
        rig.wait_until("the release", || rig.released() == vec![1]);
        rig.copier.buffered(1.0, false, false);

        // Short stops add up.
        rig.copier.buffered(0.0, false, true);
        std::thread::sleep(Duration::from_millis(200));
        rig.copier.buffered(1.0, false, false);
        assert!(starved.recv_timeout(Duration::from_millis(400)).is_err());
        rig.copier.buffered(0.0, false, true);
        assert_eq!(starved.recv_timeout(Duration::from_secs(5)).unwrap(), "e0");

        // The player loads it again: this time it waits, though the link
        // looks fast.
        let (waiting_tx, waiting) = mpsc::channel();
        let waiting_tx = Mutex::new(waiting_tx);
        rig.copier.set_on_report(Box::new(move |report| {
            if let Some(w) = &report.waiting {
                let _ = waiting_tx.lock().unwrap().send(w.episode_id.clone());
            }
        }));
        rig.copier.hold(0, &locals[0].to_string_lossy(), 2);
        assert_eq!(waiting.recv_timeout(Duration::from_secs(5)).unwrap(), "e0");
        rig.copier.spawn();
        rig.wait_until("the second release", || rig.released() == vec![1, 2]);
        assert_eq!(rig.direct.lock().unwrap()[1], None);
        assert!(locals[0].exists());
        // The copy of e1 may be here by now; what counts is that it is judged anew.
        rig.copier.hold(1, &locals[1].to_string_lossy(), 3);
        assert_eq!(rig.copier.state.lock().unwrap().too_slow, None);
        rig.copier.stop();
    }

    #[test]
    fn with_the_nas_away_a_load_says_why_and_plays_once_it_is_back() {
        let rig = Rig::with_link(FAST);
        let round = rig.round(1, 1000);
        let item = round[0].clone();
        let looked = Arc::new(AtomicU64::new(0));
        let count = looked.clone();
        let down = Copier::with(
            Box::new({
                let (released, direct) = (rig.released.clone(), rig.direct.clone());
                move |load, from| {
                    direct.lock().unwrap().push(from);
                    released.lock().unwrap().push(load);
                }
            }),
            Downloads::open(rig._dir.path().join("downloads-down")),
            Box::new(move |_, _| match count.fetch_add(1, Ordering::SeqCst) {
                0 => Err(io::Error::from(io::ErrorKind::HostUnreachable)),
                _ => Ok(FAST),
            }),
            Duration::from_millis(300),
            Duration::from_secs(5),
        );
        down.set_round(plan(round, 0));
        down.hold(0, &item.local.to_string_lossy(), 1);
        rig.wait_until("the reason", || {
            build_report(&down.state.lock().unwrap())
                .waiting
                .is_some_and(|w| w.problem.is_some())
        });
        assert!(rig.released().is_empty());
        rig.wait_until("the release", || rig.released() == vec![1]);
        assert!(rig.direct.lock().unwrap()[0].is_some());
        down.stop();
    }

    #[test]
    fn skipping_from_an_episode_on_the_nas_leaves_its_copy_and_its_watch() {
        let rig = Rig::with_link(FAST);
        let round = rig.round(2, 1000);
        let locals: Vec<_> = round.iter().map(|i| i.local.clone()).collect();
        let (starved_tx, starved) = mpsc::channel();
        let starved_tx = Mutex::new(starved_tx);
        rig.copier.set_on_starved(Box::new(move |id| {
            starved_tx.lock().unwrap().send(id.to_string()).unwrap();
        }));
        rig.copier.set_round(plan(round, 0));
        rig.copier.spawn();
        rig.copier.hold(0, &locals[0].to_string_lossy(), 1);
        rig.wait_until("the release", || rig.released() == vec![1]);
        rig.copier.buffered(0.0, false, true);
        // The viewer skips while e0 stands still.
        rig.copier.hold(1, &locals[1].to_string_lossy(), 2);
        rig.wait_until("e1's release", || rig.released() == vec![1, 2]);
        rig.copier.buffered(0.0, true, false);
        rig.wait_until("e1's copy", || locals[1].exists());
        assert!(!locals[0].exists(), "the passed episode isn't copied");
        assert!(
            starved.recv_timeout(Duration::from_millis(500)).is_err(),
            "the episode left is no longer watched"
        );
        rig.copier.stop();
    }
}
