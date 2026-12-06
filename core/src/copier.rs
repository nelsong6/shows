//! The watching cache's copier: keeps the loaded round's episodes copied from
//! the NAS, a few ahead of playback, on its own thread.
//!
//! Playback never waits for a whole round. The player holds each episode's
//! load until [`Copier::hold`] says its file is on disk, and the copier works
//! in this order: the episode a load is waiting on, then the window (the
//! episode playing and the [`WINDOW`] − 1 after it, in play order), then a
//! check of every other round entry, so the overlay can say which are already
//! here. A copy in flight always finishes, whatever playback does meanwhile.
//!
//! A copy goes to `<file>.partial` and is renamed into place once whole, so a
//! file under its own name is complete; a copy cut short (the app closing) is
//! carried on from where it stopped, never started over.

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
    round: Vec<CopyItem>,
    states: Vec<FileState>,
    pos: usize,
    held: Option<Held>,
    copying: Option<CopyProgress>,
    /// Files this round copied.
    copied: usize,
    stopped: bool,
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
    Ready { copied: bool },
    Absent,
    Missing(String),
    Failed(String),
    Stopped,
}

impl Copier {
    pub fn new(release: Release) -> Arc<Copier> {
        Arc::new(Copier {
            state: Mutex::new(State {
                generation: 0,
                round: Vec::new(),
                states: Vec::new(),
                pos: 0,
                held: None,
                copying: None,
                copied: 0,
                stopped: false,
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

    /// The round now loaded, with playback starting at `pos`. Files of the old
    /// round still being copied finish; nothing of theirs is waited on.
    pub fn set_round(&self, round: Vec<CopyItem>, pos: usize) {
        {
            let mut s = self.state.lock().unwrap();
            s.generation += 1;
            s.states = vec![FileState::Unknown; round.len()];
            s.round = round;
            s.pos = pos;
            s.held = None;
            s.copied = 0;
        }
        self.cv.notify_all();
        self.report();
    }

    /// The player is about to load round entry `index`, the file at `path`,
    /// and holds the load as `hook`. Released at once when the file is whole
    /// on disk, isn't the round's, or is missing from the NAS (the load then
    /// fails as it would have); otherwise released once it has been copied.
    pub fn hold(&self, index: usize, path: &str, hook: u64) {
        let release_now = {
            let mut s = self.state.lock().unwrap();
            s.held = None;
            match s.round.get(index) {
                Some(item) if item.local == Path::new(path) => {
                    s.pos = index;
                    match s.states[index] {
                        FileState::Ready | FileState::Missing(_) => true,
                        _ => {
                            s.held = Some(Held { index, hook });
                            false
                        }
                    }
                }
                _ => true,
            }
        };
        // Wake the copier either way: playback has moved, so the window has
        // too, and the episodes now ahead may be uncopied (SHOWS-35).
        self.cv.notify_all();
        if release_now {
            (self.release)(hook);
        } else {
            log::info!("load held for its copy: entry {index} {path}");
        }
        self.report();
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
            let fetched = self.fetch(&item, copy);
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
                        Fetched::Absent => FileState::Absent,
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

    /// Check `item`'s file, and copy it when `copy` and it isn't whole here.
    fn fetch(&self, item: &CopyItem, copy: bool) -> Fetched {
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
        match self.copy(item, total) {
            Ok(true) => {
                log::info!("copy done: {:?}", item.local);
                Fetched::Ready { copied: true }
            }
            Ok(false) => Fetched::Stopped,
            Err(e) => Fetched::Failed(format!("The copy to this PC stopped: {}", plain(&e))),
        }
    }

    /// Copy `item` into place through its `.partial` file, carrying on from
    /// what an earlier copy left there. False when stopped part way.
    fn copy(&self, item: &CopyItem, total: u64) -> io::Result<bool> {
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
            if self.state.lock().unwrap().stopped {
                return Ok(false);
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
        Ok(true)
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
    let end = (s.pos + WINDOW).min(s.round.len());
    if let Some(i) = (s.pos..end).find(|&i| wants_copy(&s.states[i])) {
        return Some((i, true));
    }
    s.states
        .iter()
        .position(|state| matches!(state, FileState::Unknown))
        .map(|i| (i, false))
}

/// How long until a failed copy that is still wanted is due again.
fn next_retry(s: &State, now: Instant) -> Option<Duration> {
    let end = (s.pos + WINDOW).min(s.round.len());
    let held = s.held.as_ref().map(|h| h.index);
    s.states
        .iter()
        .enumerate()
        .filter(|(i, _)| (s.pos..end).contains(i) || Some(*i) == held)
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
    for (item, state) in s.round.iter().zip(&s.states) {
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

    struct Rig {
        _dir: tempfile::TempDir,
        nas: PathBuf,
        cache: PathBuf,
        copier: Arc<Copier>,
        released: Arc<Mutex<Vec<u64>>>,
        reports: Arc<AtomicU64>,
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
        rig.copier.set_round(round, 0);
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
        rig.copier.set_round(round, 1);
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
        rig.copier.set_round(round, 0);
        rig.copier.spawn();
        rig.wait_until("the first window and the check", || {
            let s = rig.copier.state.lock().unwrap();
            !s.states
                .iter()
                .any(|st| matches!(st, FileState::Unknown | FileState::Copying))
        });
        assert!(!locals[WINDOW].exists());

        rig.copier.hold(2, &locals[2].to_string_lossy(), 9);
        assert_eq!(rig.released(), vec![9]);
        rig.wait_until("the window two on", || {
            locals[WINDOW].exists() && locals[WINDOW + 1].exists()
        });
        rig.copier.stop();
    }

    #[test]
    fn a_file_already_whole_releases_its_load_at_once() {
        let rig = Rig::new();
        let round = rig.round(1, 10);
        let local = round[0].local.clone();
        fs::create_dir_all(local.parent().unwrap()).unwrap();
        fs::write(&local, vec![0u8; 10]).unwrap();
        rig.copier.set_round(round, 0);
        rig.copier.spawn();
        rig.wait_until("the check", || {
            matches!(rig.copier.state.lock().unwrap().states[0], FileState::Ready)
        });

        rig.copier.hold(0, &local.to_string_lossy(), 3);
        assert_eq!(rig.released(), vec![3]);
        rig.copier.stop();
    }

    #[test]
    fn a_truncated_cached_file_is_copied_again() {
        let rig = Rig::new();
        let round = rig.round(1, 100);
        let local = round[0].local.clone();
        fs::create_dir_all(local.parent().unwrap()).unwrap();
        fs::write(&local, vec![0u8; 40]).unwrap();
        rig.copier.set_round(round, 0);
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
        rig.copier.set_round(round, 0);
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
        rig.copier.set_round(round, 0);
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
        rig.copier.set_round(round, 0);
        rig.copier.hold(0, "somewhere-else.mkv", 4);
        rig.copier.hold(9, "out-of-the-round.mkv", 6);
        assert_eq!(rig.released(), vec![4, 6]);
    }

    #[test]
    fn a_new_hold_replaces_one_navigation_left_behind() {
        let rig = Rig::new();
        let round = rig.round(2, 10);
        let (a, b) = (round[0].local.clone(), round[1].local.clone());
        rig.copier.set_round(round, 0);
        rig.copier.hold(0, &a.to_string_lossy(), 1);
        rig.copier.hold(1, &b.to_string_lossy(), 2);
        rig.copier.spawn();

        // The newer hold is the one waited on; the one before it was let go
        // by the player when it moved on.
        rig.wait_until("the release", || rig.released() == vec![2]);
        assert!(b.exists());
        assert!(!a.exists());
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
        rig.copier.set_round(round, 0);
        rig.copier.hold(0, &local.to_string_lossy(), 8);
        rig.copier.stop();
        assert_eq!(rig.released(), vec![8]);
        assert!(rig.reports.load(Ordering::SeqCst) > 0);
    }
}
