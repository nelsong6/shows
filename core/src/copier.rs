//! The watching cache's copier: keeps the loaded round's episodes copied from
//! the NAS, a few ahead of playback, on its own thread.
//!
//! Playback never waits for a whole round. The player holds each episode's
//! load until [`Copier::hold`] says its file is on disk, and the copier works
//! in this order: the episode a load is waiting on, then the window (the
//! episode playing and the [`WINDOW`] − 1 that will play after it), then a
//! check of every other entry, so the overlay can say which are already here.
//!
//! The window follows what will actually play, not the round's list order
//! (SHOWS-38): it passes over entries already watched or deferred, which
//! playback passes over too, takes the round's unwatched entries before the
//! playing one next (the round goes back to them before it ends), and then
//! carries on into the next round as [`Plan::ahead`] projects it, so a round's
//! end never waits on a copy.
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

use crate::runner::{FileSyncProblem, FileSyncReport};

/// Episodes kept copied: the one playing and the four after it.
pub const WINDOW: usize = 5;
/// How long a failed copy waits before it is tried again.
pub const RETRY_AFTER: Duration = Duration::from_secs(10);
const REPORT_EVERY: Duration = Duration::from_millis(250);
const CHUNK: usize = 4 << 20;

/// A round entry's file: where it is on the NAS and where playback reads it.
#[derive(Debug, Clone)]
pub struct CopyItem {
    pub episode_id: String,
    pub show_name: String,
    pub source: PathBuf,
    pub local: PathBuf,
}

/// What the copier works from: the loaded round, which of its entries
/// playback will pass over, the next round's entries as far as they can be
/// told now, and where playback starts.
#[derive(Debug, Clone, Default)]
pub struct Plan {
    pub round: Vec<CopyItem>,
    /// Per round entry: already watched or deferred, so forward playback
    /// passes over it. Missing entries count as not passed.
    pub passed: Vec<bool>,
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
    /// Whole on disk.
    Ready,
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

/// Let the player open the held load numbered by its argument.
pub type Release = Box<dyn Fn(u64) + Send + Sync>;
pub type OnReport = Box<dyn Fn(&CacheReport) + Send + Sync>;

struct Held {
    index: usize,
    hook: u64,
}

struct State {
    /// Counts [`Copier::set_round`] calls, so a copy that finishes after the
    /// round changed is not recorded against the new one.
    generation: u64,
    /// The loaded round's entries, then the projected next round's.
    round: Vec<CopyItem>,
    /// How many of `round` are the loaded round's; only those are loaded.
    round_len: usize,
    /// Per loaded round entry: forward playback passes over it.
    passed: Vec<bool>,
    states: Vec<FileState>,
    pos: usize,
    held: Option<Held>,
    copying: Option<CopyProgress>,
    /// Files this round copied.
    copied: usize,
    stopped: bool,
    /// Something the overlay shows changed outside the copier's thread, which
    /// reports it: [`Copier::hold`] and [`Copier::abandon`] run inside the
    /// player's hand-over of a load and call nothing outside the copier.
    changed: bool,
}

pub struct Copier {
    state: Mutex<State>,
    cv: Condvar,
    /// Let the player load the file a hold was waiting for.
    release: Release,
    on_report: Mutex<Option<OnReport>>,
}

/// What a copy pass ended with.
enum Fetched {
    Ready {
        copied: bool,
    },
    Absent,
    Missing(String),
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
    pub fn new(release: Release) -> Arc<Copier> {
        Arc::new(Copier {
            state: Mutex::new(State {
                generation: 0,
                round: Vec::new(),
                round_len: 0,
                passed: Vec::new(),
                states: Vec::new(),
                pos: 0,
                held: None,
                copying: None,
                copied: 0,
                stopped: false,
                changed: false,
            }),
            cv: Condvar::new(),
            release,
            on_report: Mutex::new(None),
        })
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
            let round_len = plan.round.len();
            s.round_len = round_len;
            s.passed = plan.passed;
            s.passed.resize(round_len, false);
            s.round = plan.round;
            s.round.extend(plan.ahead);
            s.states = vec![FileState::Unknown; s.round.len()];
            s.pos = plan.pos;
            s.held = None;
            s.copied = 0;
        }
        self.cv.notify_all();
        self.report();
    }

    /// Which loaded round entries forward playback now passes over: a mark
    /// landed, or another computer's did. The window moves to match.
    pub fn set_passed(&self, mut passed: Vec<bool>) {
        {
            let mut s = self.state.lock().unwrap();
            passed.resize(s.round_len, false);
            if s.passed == passed {
                return;
            }
            s.passed = passed;
        }
        self.cv.notify_all();
    }

    /// The player is about to load round entry `index`, the file at `path`,
    /// and holds the load numbered `load`. True when it may open now: the file
    /// is whole on disk, isn't the round's, or is missing from the NAS (the
    /// load then fails as it would have). Otherwise the copier lets it go
    /// through [`Release`] once its file is copied, or forgets it on
    /// [`Copier::abandon`].
    ///
    /// The player calls this inside its hand-over of the load, which
    /// navigation waits on, so it only records the load and wakes the
    /// copier's thread, which reports it. Playback has moved, so the window
    /// has too (SHOWS-35).
    pub fn hold(&self, index: usize, path: &str, load: u64) -> bool {
        let (open_now, why) = {
            let mut s = self.state.lock().unwrap();
            s.held = None;
            s.changed = true;
            match s.round.get(index) {
                Some(item) if index < s.round_len && item.local == Path::new(path) => {
                    s.pos = index;
                    match s.states[index] {
                        FileState::Ready => (true, "on disk"),
                        FileState::Missing(_) => (true, "not on the NAS"),
                        _ => {
                            s.held = Some(Held { index, hook: load });
                            (false, "waiting for its copy")
                        }
                    }
                }
                _ => (true, "not this round's entry"),
            }
        };
        self.cv.notify_all();
        log::info!("load {load}: entry {index} {path}: {why}");
        open_now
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
            s.held.take()
        };
        self.cv.notify_all();
        if let Some(held) = held {
            (self.release)(held.hook);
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
                    if let Some((index, copy)) = next_task(&s, now) {
                        s.states[index] = FileState::Copying;
                        break (s.generation, index, s.round[index].clone(), copy);
                    }
                    s = match next_retry(&s, now) {
                        Some(wait) => self.cv.wait_timeout(s, wait).unwrap().0,
                        None => self.cv.wait(s).unwrap(),
                    };
                }
            };
            let fetched = self.fetch(&item, copy, generation, index);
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
                        Fetched::Ready { copied } => {
                            if copied {
                                s.copied += 1;
                            }
                            FileState::Ready
                        }
                        Fetched::Absent | Fetched::Unwanted => FileState::Absent,
                        Fetched::Missing(reason) => FileState::Missing(reason),
                        Fetched::Failed(reason) => {
                            log::warn!("copy failed: {:?}: {reason}", item.source);
                            FileState::Failed {
                                reason,
                                at: Instant::now(),
                            }
                        }
                        Fetched::Stopped => unreachable!("returned above"),
                    };
                    let settled =
                        matches!(s.states[index], FileState::Ready | FileState::Missing(_));
                    match &s.held {
                        Some(held) if held.index == index && settled => {
                            s.held.take().map(|held| held.hook)
                        }
                        _ => None,
                    }
                }
            };
            if let Some(hook) = release {
                (self.release)(hook);
            }
            self.report();
        }
    }

    /// Check `item`'s file, entry `index` of round `generation`, and copy it
    /// when `copy` and it isn't whole here.
    fn fetch(&self, item: &CopyItem, copy: bool, generation: u64, index: usize) -> Fetched {
        let local_len = fs::metadata(&item.local)
            .ok()
            .filter(|m| m.is_file())
            .map(|m| m.len());
        let total = match fs::metadata(&item.source) {
            Ok(m) => m.len(),
            Err(e) => {
                if local_len.is_some_and(|len| len > 0) {
                    // The NAS is away: what was copied before plays on.
                    return Fetched::Ready { copied: false };
                }
                if e.kind() == io::ErrorKind::NotFound && share_answers(&item.source) {
                    return Fetched::Missing("It isn't on the NAS".into());
                }
                return Fetched::Failed(format!(
                    "This PC can't read it from the NAS: {}",
                    plain(&e)
                ));
            }
        };
        if total > 0 && local_len == Some(total) {
            return Fetched::Ready { copied: false };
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
                Fetched::Ready { copied: true }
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
        let started = Instant::now();
        let resumed_at = done;
        let mut last_report = Instant::now() - REPORT_EVERY;
        let mut buf = vec![0u8; CHUNK];
        loop {
            {
                let s = self.state.lock().unwrap();
                if s.stopped {
                    return Ok(CopyEnd::Stopped);
                }
                if let Err(why) = wanted(&s, generation, index) {
                    return Ok(CopyEnd::Unwanted(why));
                }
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

/// The next file to work on, and whether to copy it (or only check it): the
/// held load's, then the window's, then a check of the rest of the round.
fn next_task(s: &State, now: Instant) -> Option<(usize, bool)> {
    let wants_copy = |state: &FileState| match state {
        FileState::Unknown | FileState::Absent => true,
        FileState::Failed { at, .. } => now >= *at + RETRY_AFTER,
        _ => false,
    };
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

/// The entries kept copied, in the order they will play: the playing one,
/// then the loaded round's entries after it, then its entries before it (the
/// round returns to those before it ends), then the next round's; passing
/// over entries playback passes over, up to [`WINDOW`] in all.
fn window(s: &State) -> Vec<usize> {
    let mut out = Vec::with_capacity(WINDOW);
    if s.pos < s.round_len {
        out.push(s.pos);
    }
    let after = s.pos.saturating_add(1).min(s.round_len)..s.round_len;
    let before = 0..s.pos.min(s.round_len);
    let next_round = s.round_len..s.round.len();
    let plays = |i: &usize| *i >= s.round_len || !s.passed[*i];
    out.extend(
        after
            .chain(before)
            .chain(next_round)
            .filter(plays)
            .take(WINDOW - out.len()),
    );
    out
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
    if !window(s).contains(&index) {
        return Err("playback moved, and it is no longer among the next to play");
    }
    Ok(())
}

/// How long until a failed copy that is still wanted is due again.
fn next_retry(s: &State, now: Instant) -> Option<Duration> {
    let window = window(s);
    let held = s.held.as_ref().map(|h| h.index);
    s.states
        .iter()
        .enumerate()
        .filter(|(i, _)| window.contains(i) || Some(*i) == held)
        .filter_map(|(_, state)| match state {
            FileState::Failed { at, .. } => {
                Some((*at + RETRY_AFTER).saturating_duration_since(now))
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
            if matches!(state, FileState::Ready) {
                ready.push(item.episode_id.clone());
            }
            continue;
        }
        let problem = match state {
            FileState::Ready => {
                sync.cached += 1;
                ready.push(item.episode_id.clone());
                None
            }
            FileState::Missing(reason) => {
                sync.missing += 1;
                Some(reason.clone())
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
    let waiting = s.held.as_ref().map(|held| {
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
        fn new() -> Rig {
            let dir = tempfile::tempdir().unwrap();
            let nas = dir.path().join("nas");
            let cache = dir.path().join("cache");
            fs::create_dir_all(&nas).unwrap();
            let released = Arc::new(Mutex::new(Vec::new()));
            let sink = released.clone();
            let copier = Copier::new(Box::new(move |hook| sink.lock().unwrap().push(hook)));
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
            matches!(rig.copier.state.lock().unwrap().states[0], FileState::Ready)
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
        // The skip that moved on marked e0 watched first.
        rig.copier.set_passed(vec![true, false]);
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
            matches!(s.states[0], FileState::Ready)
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
        // The viewer skips to e1 while e0 copies: the skip marks e0 watched,
        // then e1 loads.
        rig.copier.set_passed(vec![true, false, false]);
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
    /// ones, at `pos`, with the entries in `passed` passed over.
    fn window_of(round: usize, ahead: usize, passed: &[usize], pos: usize) -> Vec<usize> {
        let item = |i: usize| CopyItem {
            episode_id: format!("e{i}"),
            show_name: String::new(),
            source: PathBuf::new(),
            local: PathBuf::new(),
        };
        let copier = Copier::new(Box::new(|_| {}));
        copier.set_round(Plan {
            round: (0..round).map(item).collect(),
            passed: (0..round).map(|i| passed.contains(&i)).collect(),
            ahead: (round..round + ahead).map(item).collect(),
            pos,
        });
        window(&copier.state.lock().unwrap())
    }

    #[test]
    fn the_window_passes_over_entries_playback_passes_over() {
        // SHOWS-38: Boys, entry 5 of 21, playing; everything else watched.
        // The window is Boys and the next round's first four, not Battlestar
        // and the other watched entries after it.
        let watched: Vec<usize> = (0..21).filter(|&i| i != 5).collect();
        assert_eq!(window_of(21, 21, &watched, 5), vec![5, 21, 22, 23, 24]);
    }

    #[test]
    fn the_window_returns_to_unwatched_entries_before_the_playing_one() {
        // The round goes back to them before it ends, ahead of the next round.
        assert_eq!(window_of(6, 6, &[0, 2, 4], 3), vec![3, 5, 1, 6, 7]);
    }

    #[test]
    fn the_window_carries_on_into_the_next_round() {
        assert_eq!(window_of(4, 6, &[], 2), vec![2, 3, 0, 1, 4]);
        assert_eq!(window_of(4, 6, &[0, 1], 3), vec![3, 2, 4, 5, 6]);
        // With no next round to project, the window is what is left.
        assert_eq!(window_of(4, 0, &[0, 1], 3), vec![3, 2]);
    }

    #[test]
    fn marks_landing_move_the_window_on() {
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

        // Another computer watched e1 and e2: the window reaches two further.
        let mut passed = vec![false; WINDOW + 2];
        passed[1] = true;
        passed[2] = true;
        rig.copier.set_passed(passed);
        rig.wait_until("the window two further", || {
            locals[WINDOW].exists() && locals[WINDOW + 1].exists()
        });
        rig.copier.stop();
    }

    #[test]
    fn the_next_rounds_files_are_not_counted_as_this_rounds() {
        let rig = Rig::new();
        let round = rig.round(2, 10);
        let ahead: Vec<_> = rig.round(4, 10).into_iter().skip(2).collect();
        let ahead_locals: Vec<_> = ahead.iter().map(|i| i.local.clone()).collect();
        rig.copier.set_round(Plan {
            round,
            passed: vec![],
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
}
