//! Playing an episode that isn't in the watching cache yet: its bytes come
//! from the NAS, and from the copy being made of it as far as that has got.
//!
//! [`DirectFile`] is what the player reads. The copy runs far ahead of
//! playback, so after the first moments nearly every read is from this
//! computer's disk and the NAS serves the copy alone. When the NAS goes away,
//! playback goes on through what was copied, and then waits: a read never
//! fails and never ends early, since either would look to the player like the
//! end of the episode, which marks it watched.

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::copier::partial_path;

/// How long after a failed read the NAS is asked again.
const ASK_AGAIN: Duration = Duration::from_secs(1);
/// How often a read the NAS hasn't answered looks at the copy again.
const LOOK_AGAIN: Duration = Duration::from_millis(250);

/// A link must be able to deliver the whole file in this time to be played
/// from. Lengths aren't known before a file is opened; for a 22-minute episode
/// this is over twice its average rate, for a 45-minute one over four times.
const WHOLE_FILE_IN: f64 = 600.0;
/// No file needs more than this: a 4K Blu-ray's highest rate, 128 Mbit/s.
const MOST_NEEDED: f64 = 16e6;
/// How much is read to measure the link, and for how long at most.
const PROBE_BYTES: u64 = 4 << 20;
const PROBE_TIME: Duration = Duration::from_secs(1);

/// An episode to be played before its copy is whole.
#[derive(Debug, Clone, PartialEq)]
pub struct Direct {
    pub source: PathBuf,
    pub local: PathBuf,
    pub size: u64,
}

/// The bytes per second a link must give for a file of `size` to play from it.
pub fn needed_rate(size: u64) -> f64 {
    (size as f64 / WHOLE_FILE_IN).min(MOST_NEEDED)
}

/// The bytes per second `source` can be read at now. It reads from a place
/// that changes each time, so what this computer remembers of the file from
/// an earlier look doesn't pass for a fast link.
pub fn link_rate(source: &Path, size: u64) -> io::Result<f64> {
    let mut file = File::open(source)?;
    let spare = size.saturating_sub(PROBE_BYTES);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::from(d.subsec_nanos()));
    file.seek(SeekFrom::Start(
        (spare as f64 * (nanos as f64 / 1e9)) as u64,
    ))?;
    let started = Instant::now();
    let mut buf = vec![0u8; 256 << 10];
    let mut read = 0;
    while read < PROBE_BYTES && started.elapsed() < PROBE_TIME {
        match file.read(&mut buf)? {
            0 => break,
            n => read += n as u64,
        }
    }
    Ok(read as f64 / started.elapsed().as_secs_f64().max(1e-6))
}

type Answer = io::Result<Vec<u8>>;

#[derive(Default)]
struct Shared {
    cancelled: bool,
    /// Numbers what is asked of the NAS. An answer to an earlier question,
    /// which the copy has served meanwhile, is dropped.
    asked: u64,
    answer: Option<Answer>,
}

/// One opening of a [`Direct`], read by the player from one thread;
/// [`DirectFile::cancel`] may come from another.
pub struct DirectFile {
    direct: Direct,
    pos: Mutex<u64>,
    copy: Mutex<Option<File>>,
    /// Asks the thread that reads the NAS for (question, offset, length). It has its own
    /// thread because a read of a share that has gone can hang for minutes,
    /// and leaving the episode must not wait for it.
    ask: Mutex<Sender<(u64, u64, usize)>>,
    shared: Arc<(Mutex<Shared>, Condvar)>,
}

impl DirectFile {
    pub fn open(direct: Direct) -> io::Result<DirectFile> {
        let (ask, asked) = channel::<(u64, u64, usize)>();
        let shared = Arc::new((Mutex::new(Shared::default()), Condvar::new()));
        let (source, answers) = (direct.source.clone(), shared.clone());
        std::thread::Builder::new()
            .name("nas-reader".into())
            .spawn(move || {
                let mut file = None;
                for (question, at, len) in asked {
                    let answer = read_at(&mut file, &source, at, len);
                    if answer.is_err() {
                        file = None;
                    }
                    let mut shared = answers.0.lock().unwrap();
                    if shared.asked == question {
                        shared.answer = Some(answer);
                        answers.1.notify_all();
                    }
                }
            })?;
        Ok(DirectFile {
            direct,
            pos: Mutex::new(0),
            copy: Mutex::new(None),
            ask: Mutex::new(ask),
            shared,
        })
    }

    pub fn size(&self) -> u64 {
        self.direct.size
    }

    pub fn seek(&self, to: u64) {
        *self.pos.lock().unwrap() = to;
    }

    /// End the read under way and every later one: the player is leaving.
    pub fn cancel(&self) {
        self.shared.0.lock().unwrap().cancelled = true;
        self.shared.1.notify_all();
    }

    /// The next bytes; `Some(0)` only at the file's end, `None` once cancelled.
    /// Until one of those it waits for the NAS or the copy to have them.
    pub fn read(&self, buf: &mut [u8]) -> Option<usize> {
        let mut pos = self.pos.lock().unwrap();
        if *pos >= self.direct.size || buf.is_empty() {
            return Some(0);
        }
        let (lock, cv) = &*self.shared;
        let mut asked = false;
        let mut failing = false;
        loop {
            if lock.lock().unwrap().cancelled {
                return None;
            }
            if let Some(n) = self.read_copy(*pos, buf) {
                *pos += n as u64;
                return Some(n);
            }
            if !asked {
                let question = {
                    let mut shared = lock.lock().unwrap();
                    shared.asked += 1;
                    shared.answer = None;
                    shared.asked
                };
                let _ = self.ask.lock().unwrap().send((question, *pos, buf.len()));
                asked = true;
            }
            let shared = lock.lock().unwrap();
            let (mut shared, _) = cv
                .wait_timeout_while(shared, LOOK_AGAIN, |s| !s.cancelled && s.answer.is_none())
                .unwrap();
            let why = match shared.answer.take() {
                None => continue,
                Some(Ok(bytes)) if !bytes.is_empty() => {
                    buf[..bytes.len()].copy_from_slice(&bytes);
                    *pos += bytes.len() as u64;
                    if failing {
                        log::info!("reading the NAS again: {:?}", self.direct.source);
                    }
                    return Some(bytes.len());
                }
                Some(Ok(_)) => "the file there is shorter than it was".to_string(),
                Some(Err(e)) => e.to_string(),
            };
            asked = false;
            if !failing {
                failing = true;
                log::warn!(
                    "can't read {:?} at {}, still trying: {why}",
                    self.direct.source,
                    *pos
                );
            }
            drop(
                cv.wait_timeout_while(shared, ASK_AGAIN, |s| !s.cancelled)
                    .unwrap(),
            );
        }
    }

    /// The bytes at `at` from this computer's copy, whole or under way, as far
    /// as it has them.
    fn read_copy(&self, at: u64, buf: &mut [u8]) -> Option<usize> {
        let mut copy = self.copy.lock().unwrap();
        if let Some(file) = copy.as_mut()
            && let Ok(n) = read_here(file, at, buf)
            && n > 0
        {
            return Some(n);
        }
        *copy = None;
        let size = self.direct.size;
        let partial = partial_path(&self.direct.local);
        let holds = |path: &Path, enough: fn(u64, u64, u64) -> bool| {
            fs::metadata(path).is_ok_and(|m| m.is_file() && enough(m.len(), at, size))
        };
        let path = if holds(&self.direct.local, |len, _, size| len == size) {
            &self.direct.local
        } else if holds(&partial, |len, at, size| len > at && len <= size) {
            &partial
        } else {
            return None;
        };
        let mut file = File::open(path).ok()?;
        let n = read_here(&mut file, at, buf).ok().filter(|n| *n > 0)?;
        *copy = Some(file);
        Some(n)
    }
}

fn read_here(file: &mut File, at: u64, buf: &mut [u8]) -> io::Result<usize> {
    file.seek(SeekFrom::Start(at))?;
    file.read(buf)
}

fn read_at(open: &mut Option<File>, source: &Path, at: u64, len: usize) -> Answer {
    let file = match open {
        Some(file) => file,
        None => open.insert(File::open(source)?),
    };
    let mut buf = vec![0u8; len];
    let n = read_here(file, at, &mut buf)?;
    buf.truncate(n);
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rig(size: usize) -> (tempfile::TempDir, Direct, Vec<u8>) {
        let dir = tempfile::tempdir().unwrap();
        let bytes: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        let direct = Direct {
            source: dir.path().join("nas.mkv"),
            local: dir.path().join("here.mkv"),
            size: size as u64,
        };
        fs::write(&direct.source, &bytes).unwrap();
        (dir, direct, bytes)
    }

    fn read_all(file: &DirectFile) -> Vec<u8> {
        let mut all = Vec::new();
        let mut buf = [0u8; 700];
        while let Some(n) = file.read(&mut buf) {
            if n == 0 {
                break;
            }
            all.extend_from_slice(&buf[..n]);
        }
        all
    }

    #[test]
    fn it_reads_the_nas_with_no_copy_here() {
        let (_dir, direct, bytes) = rig(5000);
        let file = DirectFile::open(direct).unwrap();
        assert_eq!(read_all(&file), bytes);
        file.seek(4000);
        assert_eq!(read_all(&file), bytes[4000..]);
    }

    #[test]
    fn what_is_copied_is_read_here_and_the_rest_from_the_nas() {
        let (_dir, direct, mut bytes) = rig(5000);
        // Marked, so where each byte came from shows.
        fs::write(partial_path(&direct.local), vec![255u8; 2000]).unwrap();
        bytes[..2000].fill(255);
        assert_eq!(read_all(&DirectFile::open(direct).unwrap()), bytes);
    }

    #[test]
    fn with_the_nas_gone_it_plays_through_the_copy_then_waits_for_the_nas() {
        let (_dir, direct, bytes) = rig(5000);
        fs::write(partial_path(&direct.local), &bytes[..3000]).unwrap();
        fs::remove_file(&direct.source).unwrap();
        let file = Arc::new(DirectFile::open(direct.clone()).unwrap());
        let mut buf = vec![0u8; 5000];
        assert_eq!(file.read(&mut buf), Some(3000));

        let (done, waited) = channel();
        let reader = file.clone();
        std::thread::spawn(move || {
            let mut rest = vec![0u8; 5000];
            let n = reader.read(&mut rest).unwrap();
            done.send(rest[..n].to_vec()).unwrap();
        });
        assert!(
            waited.recv_timeout(Duration::from_millis(1500)).is_err(),
            "a lost NAS is never the end of the file"
        );
        fs::write(&direct.source, &bytes).unwrap();
        assert_eq!(
            waited.recv_timeout(Duration::from_secs(10)).unwrap(),
            bytes[3000..]
        );
    }

    #[test]
    fn a_copy_finished_while_the_nas_is_gone_serves_the_waiting_read() {
        let (_dir, direct, bytes) = rig(5000);
        fs::remove_file(&direct.source).unwrap();
        let file = Arc::new(DirectFile::open(direct.clone()).unwrap());
        let reader = file.clone();
        let all = std::thread::spawn(move || read_all(&reader));
        std::thread::sleep(Duration::from_millis(100));
        fs::write(&direct.local, &bytes).unwrap();
        assert_eq!(all.join().unwrap(), bytes);
    }

    #[test]
    fn leaving_ends_a_read_the_nas_never_answers() {
        let (_dir, direct, _) = rig(5000);
        fs::remove_file(&direct.source).unwrap();
        let file = Arc::new(DirectFile::open(direct).unwrap());
        let reader = file.clone();
        let read = std::thread::spawn(move || reader.read(&mut [0u8; 10]));
        std::thread::sleep(Duration::from_millis(100));
        let left = Instant::now();
        file.cancel();
        assert_eq!(read.join().unwrap(), None);
        assert!(left.elapsed() < Duration::from_millis(500));
        assert_eq!(file.read(&mut [0u8; 10]), None);
    }

    #[test]
    fn a_link_must_beat_the_files_own_rate() {
        // Away from home, 13 MB/s was measured: enough for an episode, not
        // for a 4K film. At 1 MB/s an episode waits for its copy.
        assert!(needed_rate(1_285_028_733) < 13e6);
        assert!(needed_rate(1_285_028_733) > 1e6);
        assert!(needed_rate(60_000_000_000) > 13e6);
        // Any file plays at the house's speed.
        assert!(needed_rate(u64::MAX) < 100e6);
    }
}
