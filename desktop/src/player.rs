//! The libmpv player: wraps an [`mpv::Handle`] with the queue/wait/clear/OSD
//! operations the runner needs (via [`shows_core::runner::PlayerOps`]) and the
//! seek/volume/track controls the control server needs. An event-pump thread
//! turns libmpv's C events into the runner's callbacks.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use shows_core::direct::{Direct, DirectFile};
use shows_core::runner::{PlayerOps, PlayerShutdown, RoundEndTracker, StopFlag};

use crate::mpv::{
    Handle, MPV_END_FILE_REASON_EOF, MPV_END_FILE_REASON_ERROR, MPV_EVENT_END_FILE,
    MPV_EVENT_FILE_LOADED, MPV_EVENT_HOOK, MPV_EVENT_LOG_MESSAGE, MPV_EVENT_SHUTDOWN,
    MpvEventEndFile, MpvEventHook,
};

const MPV_EVENT_PROPERTY_CHANGE: c_int = 22;
const MPV_FORMAT_STRING: c_int = 1;

#[repr(C)]
struct MpvEventProperty {
    name: *const c_char,
    format: c_int,
    data: *mut c_void,
}

type Cb = Box<dyn Fn() + Send + Sync>;
type PosCb = Box<dyn Fn(usize) + Send + Sync>;
/// The entry that failed, where it was if it had played, and mpv's reason.
type ErrorCb = Box<dyn Fn(usize, Option<f64>, &str) + Send + Sync>;
/// A load's entry, path and number; true when it may open now.
type LoadCb = Box<dyn Fn(usize, String, u64) -> bool + Send + Sync>;
/// The number of a held load the player dropped.
type DroppedCb = Box<dyn Fn(u64) + Send + Sync>;
/// How reading ahead stands: seconds read, all there is to read, starving.
type BufferCb = Box<dyn Fn(f64, bool, bool) + Send + Sync>;

/// mpv's name for a file read through [`DirectFile`], then `://`, the load's
/// number and the file's name.
const DIRECT_PROTOCOL: &str = "shows-nas";
/// What tells how reading ahead stands, beside `paused-for-cache`.
const BUFFER_PROPERTIES: &[&str] = &["demuxer-cache-duration", "demuxer-cache-idle"];

/// After ytdl_hook's on_load (priority 10), so a redirected URL is what is
/// held; there is none today.
const ON_LOAD_PRIORITY: i32 = 50;

const PLAYBACK_OBSERVED_PROPERTIES: &[&str] = &[
    "time-pos",
    "duration",
    "percent-pos",
    "volume",
    "pause",
    "core-idle",
    "paused-for-cache",
    "sid",
    "aid",
    "track-list/count",
];

struct Shared {
    // Round boundary, driven by playlist-pos (-1 == exhausted). The tracker
    // counts a round end once per real exhaustion and ignores the startup/idle
    // -1, so in-round navigation (skip/prev) never miscounts the boundary.
    round: RoundEndTracker,
    shutdown: bool,
    interrupted: bool,
    /// The last `time-pos` mpv reported for the loaded file: where a file
    /// that ends in an error was, since by its end-file mpv has unloaded it.
    last_time_pos: Option<f64>,
}

pub struct Player {
    handle: Arc<Handle>,
    cv: Condvar,
    shared: Mutex<Shared>,
    on_natural_end: Mutex<Option<Cb>>,
    on_file_error: Mutex<Option<ErrorCb>>,
    on_file_loaded: Mutex<Option<PosCb>>,
    on_playback_change: Mutex<Option<Cb>>,
    on_pos: Mutex<Option<PosCb>>,
    on_load: Mutex<Option<LoadCb>>,
    on_load_dropped: Mutex<Option<DroppedCb>>,
    on_buffer: Mutex<Option<BufferCb>>,
    /// The file last let go to play from the NAS, by its [`DIRECT_PROTOCOL`]
    /// address.
    direct: Arc<Mutex<Option<(String, Direct)>>>,
    /// The load mpv's on_load hook is holding, if any: exactly one
    /// `hook_continue` is owed for it. Its lock is held across a load's whole
    /// hand-over (the check that mpv still wants it, then `on_load`) and
    /// across a drop (`release_if_moved`), so navigation can't drop a load
    /// between the check and the hand-over: whoever `on_load` told is told of
    /// the drop too.
    held_load: Mutex<Option<HeldLoad>>,
    /// The entry mpv opened last.
    opening: Mutex<Option<usize>>,
    /// The entry that failed and is stood on: its load is held, unopened, until
    /// [`PlayerOps::retry_load`] or until mpv is asked for another. Locked
    /// inside `held_load`'s lock or by itself.
    failed: Mutex<Option<usize>>,
    /// Numbers each held load: mpv's hook id names the handler, the same for
    /// every load, so it can't tell a stale release from a current one.
    loads: std::sync::atomic::AtomicU64,
}

#[derive(Clone, Copy, PartialEq)]
struct HeldLoad {
    /// This load's number, the one callers release.
    load: u64,
    /// mpv's id to continue it with.
    hook: u64,
}

impl Player {
    /// Wrap the handle and start the event pump. The handle is shared with the
    /// compositor's render context, so it's an `Arc`.
    pub fn new(handle: Arc<Handle>) -> Arc<Player> {
        let player = Arc::new(Player {
            handle,
            cv: Condvar::new(),
            shared: Mutex::new(Shared {
                round: RoundEndTracker::default(),
                shutdown: false,
                interrupted: false,
                last_time_pos: None,
            }),
            on_natural_end: Mutex::new(None),
            on_file_error: Mutex::new(None),
            on_file_loaded: Mutex::new(None),
            on_playback_change: Mutex::new(None),
            on_pos: Mutex::new(None),
            on_load: Mutex::new(None),
            on_load_dropped: Mutex::new(None),
            on_buffer: Mutex::new(None),
            direct: Arc::default(),
            held_load: Mutex::new(None),
            opening: Mutex::new(None),
            failed: Mutex::new(None),
            loads: std::sync::atomic::AtomicU64::new(0),
        });
        let direct = player.direct.clone();
        let open = move |address: &str| {
            let of = direct.lock().unwrap().clone();
            let (_, direct) = of.filter(|(known, _)| known == address)?;
            DirectFile::open(direct)
                .inspect_err(|e| log::error!("no thread to read the NAS with: {e}"))
                .ok()
        };
        if let Err(e) = player.handle.add_protocol(DIRECT_PROTOCOL, Box::new(open)) {
            log::error!("nothing will play from the NAS: {e}");
        }
        // Every file's load waits on on_load until it is settled where to
        // open it from (see `set_on_load`).
        if let Err(e) = player.handle.hook_add(0, "on_load", ON_LOAD_PRIORITY) {
            log::error!("loads will only open what is copied: {e}");
        }
        // Why a file won't open is in mpv's own errors, not in its error code.
        if let Err(e) = player.handle.request_log_messages("error") {
            log::error!("mpv's errors won't be in this log: {e}");
        }
        // Report which queued entry is playing so the runner routes skip/defer to
        // it and the overlay shows now-playing.
        player.handle.observe_property_string(1, "playlist-pos");
        for (i, name) in PLAYBACK_OBSERVED_PROPERTIES.iter().enumerate() {
            player.handle.observe_property_string(10 + i as u64, name);
        }
        for (i, name) in BUFFER_PROPERTIES.iter().enumerate() {
            player.handle.observe_property_string(50 + i as u64, name);
        }
        let pump = player.clone();
        std::thread::Builder::new()
            .name("mpv-events".into())
            .spawn(move || pump.event_loop())
            .expect("spawn mpv event pump");
        player
    }

    pub fn set_on_natural_end(&self, f: Cb) {
        *self.on_natural_end.lock().unwrap() = Some(f);
    }
    /// Called when entry `pos` can't be opened or played on. mpv would go on to
    /// the next; the player goes back to that entry and holds its load, so
    /// playback stands there until a person moves it (contract A2).
    pub fn set_on_file_error(&self, f: ErrorCb) {
        *self.on_file_error.lock().unwrap() = Some(f);
    }
    /// Called with the entry that loaded, read from mpv at the load.
    pub fn set_on_file_loaded(&self, f: PosCb) {
        *self.on_file_loaded.lock().unwrap() = Some(f);
    }
    pub fn set_on_playback_change(&self, f: Cb) {
        *self.on_playback_change.lock().unwrap() = Some(f);
    }
    pub fn set_on_pos(&self, f: PosCb) {
        *self.on_pos.lock().unwrap() = Some(f);
    }
    /// Called as mpv is about to open a file, with its playlist entry, its
    /// path and the number of the held load. True lets it open at once;
    /// otherwise it waits until [`Player::release_load`] gets that number, or
    /// is dropped when playback moves on. Without a callback every load goes
    /// ahead at once. It runs inside the load's hand-over, which navigation
    /// waits on: it must be quick and call nothing that reaches the player.
    pub fn set_on_load(&self, f: LoadCb) {
        *self.on_load.lock().unwrap() = Some(f);
    }

    /// Called with the number of a held load the player dropped because
    /// playback moved on before it opened; whatever waited on it can stop.
    /// It runs inside the drop, under the same rule as `set_on_load`'s.
    pub fn set_on_load_dropped(&self, f: DroppedCb) {
        *self.on_load_dropped.lock().unwrap() = Some(f);
    }

    /// Called as reading ahead of playback changes, while a file is open.
    pub fn set_on_buffer(&self, f: BufferCb) {
        *self.on_buffer.lock().unwrap() = Some(f);
    }

    fn notify_buffer(&self) {
        let cb = self.on_buffer.lock().unwrap();
        let Some(cb) = cb.as_ref() else { return };
        let ahead = self.prop_f64("demuxer-cache-duration");
        let full = self.handle.get_property("demuxer-cache-idle");
        // Neither is there while a file is still opening.
        if ahead.is_none() && full.is_none() {
            return;
        }
        let starving = self.handle.get_property("paused-for-cache").as_deref() == Some("yes");
        cb(
            ahead.unwrap_or(0.0),
            full.as_deref() == Some("yes"),
            starving,
        );
    }

    /// Have the load being held read `direct` instead of its own file. mpv
    /// goes on calling it by its own path; only what it opens changes. Reading
    /// ahead is asked for, since mpv does it by itself only for files it knows
    /// to be remote.
    fn open_directly(&self, load: u64, direct: Direct) {
        let name = direct.source.file_name().unwrap_or_default();
        let address = format!("{DIRECT_PROTOCOL}://{load}/{}", name.to_string_lossy());
        *self.direct.lock().unwrap() = Some((address.clone(), direct));
        let set = self
            .handle
            .set_property_checked("file-local-options/cache", "yes")
            .and_then(|()| {
                self.handle
                    .set_property_checked("stream-open-filename", &address)
            });
        if let Err(e) = set {
            log::error!("load {load} can't play from the NAS: {e}");
        }
    }

    /// Let the held load numbered `load` go ahead, from the NAS when `direct`
    /// says so; one already let go, or replaced by a newer load, is ignored.
    pub fn release_load(&self, load: u64, direct: Option<Direct>) {
        let mut held = self.held_load.lock().unwrap();
        if let Some(h) = *held
            && h.load == load
        {
            if let Some(direct) = direct {
                self.open_directly(load, direct);
            }
            *held = None;
            self.handle.hook_continue(h.hook);
        }
    }

    /// mpv waits on a held load even after it has been asked for another
    /// entry, and only then abandons it: let the load go once mpv's
    /// requested entry is no longer the one being opened.
    fn release_if_moved(&self) {
        let mut held = self.held_load.lock().unwrap();
        self.drop_if_moved(&mut held);
    }

    /// `release_if_moved` with the hand-over lock already held. True when it
    /// dropped the load.
    fn drop_if_moved(&self, held: &mut Option<HeldLoad>) -> bool {
        let Some(h) = *held else {
            return false;
        };
        let requested = self.handle.get_property("playlist-pos");
        let opening = self.handle.get_property("playlist-playing-pos");
        if requested == opening {
            return false;
        }
        log::info!(
            "held load {} dropped: mpv moved from entry {opening:?} to {requested:?}",
            h.load
        );
        *held = None;
        self.handle.hook_continue(h.hook);
        if let Some(cb) = self.on_load_dropped.lock().unwrap().as_ref() {
            cb(h.load);
        }
        true
    }

    fn on_load_hook(&self, hook: u64) {
        let load = self.loads.fetch_add(1, Ordering::SeqCst) + 1;
        let this = HeldLoad { load, hook };
        // The whole hand-over under one lock: navigation that moves mpv on
        // either does so before the check below, and the load is dropped
        // here untold, or after `on_load` has it, and its drop is told.
        let open_now = {
            let mut held = self.held_load.lock().unwrap();
            *held = Some(this);
            if self.drop_if_moved(&mut held) {
                return;
            }
            let pos = self.opening_pos();
            *self.opening.lock().unwrap() = pos;
            self.shared.lock().unwrap().last_time_pos = None;
            {
                let mut failed = self.failed.lock().unwrap();
                if failed.is_some() && *failed == pos {
                    return; // stood on: held, and nobody waits to release it
                }
                *failed = None;
            }
            self.hand_over(pos, load)
        };
        if open_now {
            self.release_load(load, None);
        }
    }

    fn opening_pos(&self) -> Option<usize> {
        self.handle
            .get_property("playlist-playing-pos")
            .and_then(|p| p.parse().ok())
    }

    /// Tell `on_load` of the load being held, `held_load`'s lock taken. True
    /// when it may open now.
    fn hand_over(&self, pos: Option<usize>, load: u64) -> bool {
        let path = self.handle.get_property("path");
        let cb = self.on_load.lock().unwrap();
        match (pos, path, cb.as_ref()) {
            (Some(pos), Some(path), Some(cb)) => cb(pos, path, load),
            _ => true,
        }
    }

    /// mpv ended the entry it opened last in an error and is moving on by
    /// itself: bring it back there, to be held by `on_load_hook`.
    fn stand_on_failed(&self, why: &str) {
        let Some(pos) = *self.opening.lock().unwrap() else {
            log::error!("mpv failed on a file it never said it was opening: {why}");
            return;
        };
        let at = self.shared.lock().unwrap().last_time_pos.take();
        *self.failed.lock().unwrap() = Some(pos);
        if let Err(e) = self
            .handle
            .command_checked(&["playlist-play-index", &pos.to_string()])
        {
            log::error!("mpv wouldn't go back to entry {pos}, which failed: {e}");
        }
        if let Some(cb) = self.on_file_error.lock().unwrap().as_ref() {
            cb(pos, at, why);
        }
    }

    fn notify_playback_change(&self) {
        if let Some(cb) = self.on_playback_change.lock().unwrap().as_ref() {
            cb();
        }
    }

    fn event_loop(self: Arc<Self>) {
        loop {
            let ev = self.handle.wait_event(-1.0); // block until the next event
            if ev.is_null() {
                continue;
            }
            let event_id = unsafe { (*ev).event_id };
            match event_id {
                MPV_EVENT_SHUTDOWN => {
                    {
                        let mut s = self.shared.lock().unwrap();
                        s.shutdown = true;
                    }
                    self.cv.notify_all();
                    return; // mpv core is going away; stop pumping
                }
                MPV_EVENT_HOOK => {
                    let hook = unsafe {
                        let d = (*ev).data as *const MpvEventHook;
                        if d.is_null() { None } else { Some((*d).id) }
                    };
                    match hook {
                        Some(hook) => self.on_load_hook(hook),
                        None => log::error!("mpv sent a hook event without its id"),
                    }
                }
                MPV_EVENT_END_FILE => {
                    // Only a natural end (played to completion) marks the episode
                    // watched. The round boundary is detected from playlist-pos
                    // -> -1 (below), not by counting end-file events, so a
                    // replayed entry (playlist-prev) never miscounts the round.
                    let (reason, error) = unsafe {
                        let d = (*ev).data as *const MpvEventEndFile;
                        if d.is_null() {
                            (None, 0)
                        } else {
                            (Some((*d).reason), (*d).error)
                        }
                    };
                    if reason == Some(MPV_END_FILE_REASON_EOF)
                        && let Some(cb) = self.on_natural_end.lock().unwrap().as_ref()
                    {
                        cb();
                    }
                    if reason == Some(MPV_END_FILE_REASON_ERROR) {
                        self.stand_on_failed(&self.handle.error_text(error));
                    }
                }
                MPV_EVENT_LOG_MESSAGE => {
                    if let Some(said) = unsafe { crate::mpv::log_text(ev) } {
                        log::warn!("mpv: {said}");
                    }
                }
                MPV_EVENT_FILE_LOADED => {
                    self.shared.lock().unwrap().last_time_pos = None;
                    // Read the position now: the playlist-pos notification
                    // comes only once the queue is empty, so after a slow
                    // end-file handler this load arrives before it.
                    let pos = self
                        .handle
                        .get_property("playlist-pos")
                        .and_then(|p| p.parse::<usize>().ok());
                    match pos {
                        Some(pos) => {
                            if let Some(cb) = self.on_file_loaded.lock().unwrap().as_ref() {
                                cb(pos);
                            }
                        }
                        None => log::error!("a file loaded but mpv reported no playlist position"),
                    }
                    self.notify_playback_change();
                }
                MPV_EVENT_PROPERTY_CHANGE => unsafe {
                    let prop = (*ev).data as *const MpvEventProperty;
                    if prop.is_null() {
                        continue;
                    }
                    let name = if (*prop).name.is_null() {
                        ""
                    } else {
                        CStr::from_ptr((*prop).name).to_str().unwrap_or("")
                    };
                    if name == "playlist-pos"
                        && (*prop).format == MPV_FORMAT_STRING
                        && !(*prop).data.is_null()
                    {
                        let sptr = *((*prop).data as *const *const c_char);
                        if !sptr.is_null()
                            && let Ok(i) = CStr::from_ptr(sptr).to_string_lossy().parse::<i64>()
                        {
                            // Feed the tracker: a -1 after real playback is
                            // the round boundary that wakes
                            // wait_for_round_end (keep-open=no lets the last
                            // entry advance past its end so this fires
                            // instead of pausing on the final frame). The
                            // startup/idle -1 returns false and is ignored.
                            // A failed last entry leaves the list for a moment
                            // before the player is back on it: no round end.
                            let ended = !(i < 0 && self.failed.lock().unwrap().is_some())
                                && self.shared.lock().unwrap().round.observe(i);
                            if ended {
                                self.cv.notify_all();
                            }
                            if i >= 0
                                && let Some(cb) = self.on_pos.lock().unwrap().as_ref()
                            {
                                cb(i as usize);
                            }
                        }
                    }
                    if name == "time-pos"
                        && (*prop).format == MPV_FORMAT_STRING
                        && !(*prop).data.is_null()
                    {
                        let sptr = *((*prop).data as *const *const c_char);
                        if !sptr.is_null()
                            && let Ok(t) = CStr::from_ptr(sptr).to_string_lossy().parse::<f64>()
                        {
                            self.shared.lock().unwrap().last_time_pos = Some(t);
                        }
                    }
                    if name == "paused-for-cache" || BUFFER_PROPERTIES.contains(&name) {
                        self.notify_buffer();
                    }
                    if PLAYBACK_OBSERVED_PROPERTIES.contains(&name) {
                        self.notify_playback_change();
                    }
                },
                _ => {}
            }
        }
    }

    // ── control-server playback controls ─────────────────────────────────
    pub fn toggle_pause(&self) {
        self.handle.command(&["cycle", "pause"]);
    }
    pub fn set_pause(&self, paused: bool) {
        self.handle
            .set_property("pause", if paused { "yes" } else { "no" });
    }
    pub fn set_pause_confirmed(&self, paused: bool) -> Result<(), String> {
        let value = if paused { "yes" } else { "no" };
        self.handle.set_property_checked("pause", value)?;
        if self.handle.get_property("pause").as_deref() != Some(value) {
            return Err("mpv did not confirm the requested pause state".into());
        }
        Ok(())
    }
    pub fn seek_confirmed(&self, seconds: f64) -> Result<(), String> {
        self.handle
            .command_checked(&["seek", &seconds.to_string(), "relative"])
    }
    pub fn set_volume_confirmed(&self, level: f64) -> Result<(), String> {
        self.handle
            .set_property_checked("volume", &level.to_string())?;
        let observed = self
            .prop_f64("volume")
            .ok_or("mpv did not report its volume")?;
        if (observed - level).abs() > 0.1 {
            return Err("mpv did not confirm the requested volume".into());
        }
        Ok(())
    }
    pub fn seek_relative(&self, seconds: f64) {
        self.handle
            .command(&["seek", &seconds.to_string(), "relative"]);
    }
    pub fn seek_percent(&self, pct: f64) {
        self.handle.command(&[
            "seek",
            &pct.clamp(0.0, 100.0).to_string(),
            "absolute-percent",
        ]);
    }
    pub fn set_volume(&self, vol: f64) {
        self.handle
            .set_property("volume", &vol.clamp(0.0, 130.0).to_string());
    }
    pub fn set_sub(&self, sid: &str) {
        self.handle.set_property("sid", sid); // an id, or "no" to disable
    }
    pub fn set_audio(&self, aid: &str) {
        self.handle.set_property("aid", aid);
    }
    pub fn reload_audio_output(&self) {
        use std::sync::Mutex;
        use std::time::{Duration, Instant};

        static LAST_RELOAD: Mutex<Option<Instant>> = Mutex::new(None);

        let mut last = LAST_RELOAD.lock().unwrap();
        if let Some(last_time) = *last
            && last_time.elapsed() < Duration::from_millis(500)
        {
            return;
        }
        *last = Some(Instant::now());
        self.handle.command(&["ao-reload"]);
    }

    fn prop_f64(&self, name: &str) -> Option<f64> {
        self.handle
            .get_property(name)
            .and_then(|s| s.parse::<f64>().ok())
    }

    fn tracks(&self, kind: &str) -> Vec<Value> {
        let count: i64 = self
            .handle
            .get_property("track-list/count")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let mut out = Vec::new();
        for i in 0..count {
            if self
                .handle
                .get_property(&format!("track-list/{i}/type"))
                .as_deref()
                != Some(kind)
            {
                continue;
            }
            let id = self
                .handle
                .get_property(&format!("track-list/{i}/id"))
                .unwrap_or_default();
            let title = self.handle.get_property(&format!("track-list/{i}/title"));
            let lang = self.handle.get_property(&format!("track-list/{i}/lang"));
            let selected = self
                .handle
                .get_property(&format!("track-list/{i}/selected"))
                .map(|s| s == "yes")
                .unwrap_or(false);
            out.push(json!({
                "id": id.parse::<i64>().ok(),
                "title": title.clone().or_else(|| lang.clone()).unwrap_or_else(|| format!("{kind} {id}")),
                "lang": lang,
                "selected": selected,
            }));
        }
        out
    }

    fn has_track(&self, kind: &str, id: &str) -> bool {
        id.parse::<i64>()
            .is_ok_and(|id| self.tracks(kind).iter().any(|t| t["id"] == id))
    }

    /// Snapshot of current playback for the overlay's scrub bar + track menus.
    pub fn playback_state(&self) -> Value {
        json!({
            "time_pos": self.prop_f64("time-pos"),
            "duration": self.prop_f64("duration"),
            "percent_pos": self.prop_f64("percent-pos"),
            "volume": self.prop_f64("volume"),
            "paused": self.handle.get_property("pause").map(|s| s == "yes").unwrap_or(false),
            "core_idle": self.handle.get_property("core-idle").map(|s| s == "yes").unwrap_or(false),
            "paused_for_cache": self.handle.get_property("paused-for-cache").map(|s| s == "yes").unwrap_or(false),
            "sub_tracks": self.tracks("sub"),
            "audio_tracks": self.tracks("audio"),
            "sid": self.handle.get_property("sid"),
            "aid": self.handle.get_property("aid"),
        })
    }

    /// Retrieve the width and height of the currently playing video.
    pub fn video_dimensions(&self) -> Option<(i32, i32)> {
        let w = self.prop_f64("video-params/w")? as i32;
        let h = self.prop_f64("video-params/h")? as i32;
        if w > 0 && h > 0 { Some((w, h)) } else { None }
    }
}

impl PlayerOps for Player {
    fn load_round(&self, paths: &[&str], start: usize) {
        *self.failed.lock().unwrap() = None;
        // One list, started at `start` through mpv's playlist-start: mpv
        // opens that entry and no other. Loading entry 0 and then moving to
        // `start` opened entry 0 first, a load nobody wanted (SHOWS-37).
        //
        // playlist-start stays set: an idle mpv reads it again when it starts
        // playing the list, after loadlist returns, so setting it back opened
        // entry 0 (shown with libmpv 2025-04-20, 3600c71). Every list the
        // player loads comes through here and sets it first.
        let mut list = String::from("memory://#EXTM3U\n");
        for path in paths {
            list.push_str(path);
            list.push('\n');
        }
        let loaded = self
            .handle
            .set_property_checked("playlist-start", &start.to_string())
            .and_then(|()| self.handle.command_checked(&["loadlist", &list, "replace"]));
        if let Err(e) = loaded {
            log::error!(
                "mpv refused the round ({} entries from {start}): {e}",
                paths.len()
            );
        }
        self.release_if_moved();
    }
    fn playlist_clear(&self) {
        {
            let mut s = self.shared.lock().unwrap();
            s.interrupted = true;
        }
        self.cv.notify_all();
        self.handle.command(&["playlist-clear"]);
    }
    fn show_text(&self, text: &str, duration_ms: i64) {
        self.handle
            .command(&["show-text", text, &duration_ms.to_string()]);
    }
    fn skip(&self) {
        *self.failed.lock().unwrap() = None;
        // Force-advance to the next queued entry. At the last entry this
        // exhausts the playlist (playlist-pos -> -1), which ends the round.
        self.handle.command(&["playlist-next", "force"]);
        self.release_if_moved();
    }
    fn previous(&self) {
        // Step back to the previous queued entry. "weak" so going back at the
        // first entry is a no-op rather than terminating playback.
        self.handle.command(&["playlist-prev", "weak"]);
        self.release_if_moved();
    }
    fn set_pause(&self, paused: bool) {
        Player::set_pause(self, paused);
    }
    fn paused(&self) -> bool {
        self.handle.get_property("pause").as_deref() == Some("yes")
    }
    fn time_pos(&self) -> Option<f64> {
        self.prop_f64("time-pos")
    }
    fn duration(&self) -> Option<f64> {
        self.prop_f64("duration")
    }
    fn seek_absolute(&self, seconds: f64) {
        self.handle
            .command(&["seek", &seconds.to_string(), "absolute"]);
    }
    fn set_sub(&self, sid: &str) {
        Player::set_sub(self, sid);
    }
    fn set_audio(&self, aid: &str) {
        Player::set_audio(self, aid);
    }
    fn has_sub(&self, sid: &str) -> bool {
        self.has_track("sub", sid)
    }
    fn has_audio(&self, aid: &str) -> bool {
        self.has_track("audio", aid)
    }
    fn set_playlist_pos(&self, idx: usize) {
        self.handle.set_property("playlist-pos", &idx.to_string());
        self.release_if_moved();
    }
    fn release_load(&self, load: u64, direct: Option<Direct>) {
        Player::release_load(self, load, direct);
    }
    fn reload_current(&self) {
        self.handle.command(&["playlist-play-index", "current"]);
        self.release_if_moved();
    }
    fn retry_load(&self) {
        let open = {
            let held = self.held_load.lock().unwrap();
            if self.failed.lock().unwrap().take().is_none() {
                return;
            }
            // Not held yet: it is about to be, and is then handed over as any.
            let Some(h) = *held else { return };
            self.hand_over(self.opening_pos(), h.load).then_some(h.load)
        };
        if let Some(load) = open {
            self.release_load(load, None);
        }
    }
    fn wait_for_round_end(&self, stop: &StopFlag) -> Result<(), PlayerShutdown> {
        let mut s = self.shared.lock().unwrap();
        s.interrupted = false; // Reset interrupted status before waiting
        let target = s.round.ended_count() + 1;
        while s.round.ended_count() < target {
            if s.shutdown {
                return Err(PlayerShutdown("mpv shutdown event".into()));
            }
            if stop.is_set() {
                return Err(PlayerShutdown("runner stopped".into()));
            }
            if s.interrupted {
                return Err(PlayerShutdown("interrupted".into()));
            }
            let (guard, _) = self.cv.wait_timeout(s, Duration::from_millis(500)).unwrap();
            s = guard;
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::mpsc;

    /// A real libmpv with no video, audio or window, playing generated tones.
    pub(crate) fn headless() -> Arc<Player> {
        let api = crate::mpv::Api::load().unwrap_or_else(|e| {
            panic!(
                "libmpv-2.dll isn't on PATH ({e}): CI and pull-request check put the release's \
                 there; by hand, use scripts/dev-shows.ps1 test (docs/development.md)"
            )
        });
        let handle = Arc::new(Handle::create(api).unwrap());
        handle.set_property_checked("vo", "null").unwrap();
        handle.set_property_checked("ao", "null").unwrap();
        handle.set_property_checked("pause", "no").unwrap();
        Player::new(handle)
    }

    fn tone(hz: u32) -> String {
        format!("av://lavfi:sine=frequency={hz}:duration=60")
    }

    /// Every load and every dropped load the player reports, each held.
    struct Watch {
        loads: mpsc::Receiver<(usize, String, u64)>,
        dropped: mpsc::Receiver<u64>,
        opened: mpsc::Receiver<usize>,
    }

    fn watch(player: &Player) -> Watch {
        let (loads_tx, loads) = mpsc::channel();
        let loads_tx = Mutex::new(loads_tx);
        player.set_on_load(Box::new(move |pos, path, load| {
            loads_tx.lock().unwrap().send((pos, path, load)).unwrap();
            false
        }));
        let (dropped_tx, dropped) = mpsc::channel();
        let dropped_tx = Mutex::new(dropped_tx);
        player.set_on_load_dropped(Box::new(move |load| {
            dropped_tx.lock().unwrap().send(load).unwrap();
        }));
        let (opened_tx, opened) = mpsc::channel();
        let opened_tx = Mutex::new(opened_tx);
        player.set_on_file_loaded(Box::new(move |pos| {
            opened_tx.lock().unwrap().send(pos).unwrap();
        }));
        Watch {
            loads,
            dropped,
            opened,
        }
    }

    const WAIT: Duration = Duration::from_secs(10);
    /// How long a held load is watched for not opening. mpv can't open it
    /// before its hook is continued, so the wait only bounds the check.
    const HELD: Duration = Duration::from_secs(1);

    #[test]
    fn a_round_opens_only_its_start_entry() {
        // SHOWS-37: the round goes to mpv with its start, so the saved episode
        // is the first and only load, including over a round already playing.
        let player = headless();
        let w = watch(&player);
        let round = [tone(440), tone(550), tone(660)];
        let paths: Vec<&str> = round.iter().map(String::as_str).collect();

        player.load_round(&paths, 2);
        let (pos, path, first) = w.loads.recv_timeout(WAIT).expect("the start is loaded");
        assert_eq!((pos, path.as_str()), (2, round[2].as_str()));
        assert!(
            w.loads.recv_timeout(HELD).is_err(),
            "no other entry is loaded"
        );

        player.release_load(first, None);
        assert_eq!(w.opened.recv_timeout(WAIT), Ok(2));
        let next = [tone(300), tone(350)];
        let paths: Vec<&str> = next.iter().map(String::as_str).collect();
        player.load_round(&paths, 1);
        let (pos, path, _) = w.loads.recv_timeout(WAIT).expect("the new start is loaded");
        assert_eq!((pos, path.as_str()), (1, next[1].as_str()));
        assert!(
            w.loads.recv_timeout(HELD).is_err(),
            "no other entry is loaded"
        );
    }

    #[test]
    fn a_load_dropped_after_its_hand_over_is_reported_dropped() {
        // SHOWS-37: navigation that moves mpv on while a load is being handed
        // over waits for the hand-over, then reports the drop, so nothing
        // waits on a load the player let go (contract C4).
        let player = headless();
        let (in_hand_over, entered) = mpsc::channel();
        let (finish, finish_rx) = mpsc::channel::<()>();
        let (in_hand_over, finish_rx) = (Mutex::new(in_hand_over), Mutex::new(finish_rx));
        player.set_on_load(Box::new(move |_pos, _path, load| {
            in_hand_over.lock().unwrap().send(load).unwrap();
            finish_rx.lock().unwrap().recv().unwrap();
            false
        }));
        let (dropped_tx, dropped) = mpsc::channel();
        let dropped_tx = Mutex::new(dropped_tx);
        player.set_on_load_dropped(Box::new(move |load| {
            dropped_tx.lock().unwrap().send(load).unwrap();
        }));
        let round = [tone(440), tone(660)];
        let paths: Vec<&str> = round.iter().map(String::as_str).collect();

        player.load_round(&paths, 0);
        let first = entered
            .recv_timeout(WAIT)
            .expect("the first load is handed over");
        // The viewer skips while the hand-over runs: mpv moves on now, and the
        // player's drop waits for the hand-over to finish.
        let skipper = player.clone();
        let skip = std::thread::spawn(move || PlayerOps::skip(&*skipper));
        let deadline = std::time::Instant::now() + WAIT;
        while player.handle.get_property("playlist-pos").as_deref() != Some("1") {
            assert!(std::time::Instant::now() < deadline, "mpv never moved on");
            std::thread::yield_now();
        }
        assert!(
            dropped.try_recv().is_err(),
            "the drop waits for the hand-over"
        );
        finish.send(()).unwrap();
        skip.join().unwrap();
        assert_eq!(dropped.recv_timeout(WAIT), Ok(first));
        finish.send(()).unwrap(); // the next entry's hand-over
    }

    #[test]
    fn a_held_load_opens_only_when_released_and_navigation_lets_it_go() {
        let player = headless();
        let w = watch(&player);
        let (loads, opened) = (&w.loads, &w.opened);
        let wait = WAIT;

        let round = [tone(440), tone(660)];
        player.load_round(&[round[0].as_str(), round[1].as_str()], 0);
        let (pos, path, first) = loads.recv_timeout(wait).expect("the first load is held");
        assert_eq!((pos, path.as_str()), (0, tone(440).as_str()));
        assert!(
            opened.recv_timeout(HELD).is_err(),
            "a held load must not open"
        );

        // Moving on lets the held load go without opening it, and says so.
        PlayerOps::skip(&*player);
        assert_eq!(w.dropped.recv_timeout(wait), Ok(first));
        let (pos, path, second) = loads.recv_timeout(wait).expect("the next load is held");
        assert_eq!((pos, path.as_str()), (1, tone(660).as_str()));
        assert_ne!(first, second, "each load has its own number");
        assert!(opened.recv_timeout(HELD).is_err());

        // A stale release changes nothing; the held one's opens the file.
        player.release_load(first, None);
        assert!(opened.recv_timeout(HELD).is_err());
        player.release_load(second, None);
        assert_eq!(opened.recv_timeout(wait), Ok(1));
    }

    #[test]
    fn a_step_back_at_the_first_entry_keeps_its_load_held() {
        let player = headless();
        let w = watch(&player);

        player.load_round(&[tone(440).as_str()], 0);
        let (_, _, load) = w.loads.recv_timeout(WAIT).unwrap();
        // mpv's weak step back does nothing at the first entry, so the load
        // stays held rather than opening a file that isn't copied.
        PlayerOps::previous(&*player);
        assert!(w.opened.recv_timeout(HELD).is_err());
        assert!(w.dropped.try_recv().is_err(), "nothing was dropped");
        player.release_load(load, None);
        assert_eq!(w.opened.recv_timeout(WAIT), Ok(0));
    }

    /// `seconds` of silence as a WAV file.
    pub(crate) fn wav(path: &std::path::Path, seconds: u32) {
        let rate: u32 = 8000;
        let data = vec![0u8; (rate * seconds) as usize];
        let mut b = Vec::new();
        b.extend_from_slice(b"RIFF");
        b.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
        b.extend_from_slice(b"WAVEfmt ");
        b.extend_from_slice(&16u32.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes()); // PCM
        b.extend_from_slice(&1u16.to_le_bytes()); // mono
        b.extend_from_slice(&rate.to_le_bytes());
        b.extend_from_slice(&rate.to_le_bytes()); // bytes per second
        b.extend_from_slice(&1u16.to_le_bytes()); // block align
        b.extend_from_slice(&8u16.to_le_bytes()); // bits per sample
        b.extend_from_slice(b"data");
        b.extend_from_slice(&(data.len() as u32).to_le_bytes());
        b.extend_from_slice(&data);
        std::fs::write(path, b).unwrap();
    }

    #[test]
    fn uncached_episodes_play_from_the_nas_while_they_are_copied() {
        use shows_core::copier::{Copier, CopyItem, Plan};

        let dir = tempfile::tempdir().unwrap();
        let nas = dir.path().join("nas");
        std::fs::create_dir_all(&nas).unwrap();
        let round: Vec<CopyItem> = (0..2)
            .map(|i| {
                let source = nas.join(format!("e{i}.wav"));
                wav(&source, 1);
                CopyItem {
                    episode_id: format!("e{i}"),
                    show_name: "Show".into(),
                    source,
                    local: dir.path().join("cache").join(format!("e{i}.wav")),
                }
            })
            .collect();
        let locals: Vec<String> = round
            .iter()
            .map(|i| i.local.to_string_lossy().into_owned())
            .collect();

        let player = headless();
        let releaser = player.clone();
        let copier = Copier::new(
            Box::new(move |load, direct| releaser.release_load(load, direct)),
            shows_core::downloads::Downloads::open(dir.path().join("downloads")),
        );
        let holder = copier.clone();
        player.set_on_load(Box::new(move |pos, path, load| {
            holder.hold(pos, &path, load)
        }));
        let dropper = copier.clone();
        player.set_on_load_dropped(Box::new(move |load| dropper.abandon(load)));
        let ahead = copier.clone();
        player.set_on_buffer(Box::new(move |a, f, s| ahead.buffered(a, f, s)));
        let (opened_tx, opened) = mpsc::channel();
        let opened_tx = Mutex::new(opened_tx);
        player.set_on_file_loaded(Box::new(move |pos| {
            opened_tx.lock().unwrap().send(pos).unwrap();
        }));
        copier.set_round(Plan {
            round,
            pos: 0,
            ..Plan::default()
        });
        copier.spawn();

        player.load_round(&[locals[0].as_str(), locals[1].as_str()], 0);
        // Both open and play out, and mpv keeps calling each by its path here.
        for (i, local) in locals.iter().enumerate() {
            assert_eq!(opened.recv_timeout(WAIT), Ok(i));
            assert_eq!(player.handle.get_property("path").as_ref(), Some(local));
        }
        let deadline = std::time::Instant::now() + WAIT;
        while !std::path::Path::new(&locals[1]).exists() {
            assert!(std::time::Instant::now() < deadline, "never copied");
            std::thread::sleep(Duration::from_millis(10));
        }
        copier.stop();
    }

    /// An episode playing from a NAS that went away after its first half,
    /// standing still for want of the rest, and the entry after it.
    struct Lost {
        _dir: tempfile::TempDir,
        player: Arc<Player>,
        direct: Direct,
        bytes: Vec<u8>,
        loads: mpsc::Receiver<(usize, String, u64)>,
        opened: mpsc::Receiver<usize>,
        ended: mpsc::Receiver<()>,
    }

    fn lose_the_nas() -> Lost {
        let dir = tempfile::tempdir().unwrap();
        let direct = Direct {
            source: dir.path().join("nas.wav"),
            local: dir.path().join("e0.wav"),
            size: 0,
        };
        // Longer than mpv reads to tell what it is, and played fast.
        wav(&direct.source, 120);
        let bytes = std::fs::read(&direct.source).unwrap();
        let direct = Direct {
            size: bytes.len() as u64,
            ..direct
        };
        std::fs::write(&direct.source, &bytes[..bytes.len() / 2]).unwrap();

        let player = headless();
        player.handle.set_property_checked("speed", "50").unwrap();
        let Watch { loads, opened, .. } = watch(&player);
        let (ended_tx, ended) = mpsc::channel();
        let ended_tx = Mutex::new(ended_tx);
        player.set_on_natural_end(Box::new(move || {
            let _ = ended_tx.lock().unwrap().send(());
        }));
        let (starving_tx, starving) = mpsc::channel();
        let starving_tx = Mutex::new(starving_tx);
        player.set_on_buffer(Box::new(move |_, _, starving| {
            if starving {
                let _ = starving_tx.lock().unwrap().send(());
            }
        }));
        let next = tone(440);
        let local = direct.local.to_string_lossy().into_owned();
        player.load_round(&[local.as_str(), next.as_str()], 0);
        let (_, path, load) = loads.recv_timeout(WAIT).unwrap();
        assert_eq!(path, local);
        player.release_load(load, Some(direct.clone()));
        assert_eq!(opened.recv_timeout(WAIT), Ok(0));
        starving.recv_timeout(WAIT).expect("it runs dry");
        assert!(ended.try_recv().is_err(), "a lost NAS isn't the end");
        Lost {
            _dir: dir,
            player,
            direct,
            bytes,
            loads,
            opened,
            ended,
        }
    }

    #[test]
    fn an_episode_the_nas_drops_goes_on_when_it_is_back_and_ends_once() {
        let lost = lose_the_nas();
        assert!(
            lost.ended.recv_timeout(HELD).is_err(),
            "it stands still rather than ending, which would mark it watched"
        );
        std::fs::write(&lost.direct.source, &lost.bytes).unwrap();
        assert_eq!(lost.ended.recv_timeout(WAIT), Ok(()));
        let (pos, ..) = lost.loads.recv_timeout(WAIT).unwrap();
        assert_eq!(pos, 1);
    }

    #[test]
    fn an_episode_the_nas_drops_is_loaded_again_from_its_copy() {
        let lost = lose_the_nas();
        PlayerOps::reload_current(&*lost.player);
        // mpv lets go of the read the NAS never answers.
        let (pos, path, load) = lost.loads.recv_timeout(WAIT).expect("loaded again");
        assert_eq!(
            (pos, path),
            (0, lost.direct.local.to_string_lossy().into_owned())
        );
        std::fs::write(&lost.direct.local, &lost.bytes).unwrap();
        lost.player.release_load(load, None);
        assert_eq!(lost.opened.recv_timeout(WAIT), Ok(0));
        assert_eq!(lost.ended.recv_timeout(WAIT), Ok(()));
        assert!(lost.ended.try_recv().is_err(), "it ended once");
    }

    #[test]
    fn a_skip_leaves_an_episode_the_nas_dropped_at_once() {
        let lost = lose_the_nas();
        let skipped = std::time::Instant::now();
        PlayerOps::skip(&*lost.player);
        let (pos, ..) = lost.loads.recv_timeout(WAIT).unwrap();
        assert_eq!(pos, 1);
        assert!(skipped.elapsed() < Duration::from_secs(1));
        assert!(lost.ended.try_recv().is_err(), "a skip isn't a natural end");
    }

    /// How long a jump to an episode takes to its first picture, and whether
    /// it then plays without standing still while it and the ones after it are
    /// copied. On real files: `SHOWS_BENCH_FILES`, a round of one path a line,
    /// copied into a temporary cache in `SHOWS_BENCH_CACHE`; each is jumped to
    /// in turn, or with `SHOWS_BENCH_PLAY` the first alone, played for that many
    /// seconds from its middle. Decodes with the player's own libmpv and no
    /// window.
    #[test]
    #[ignore = "measures real episodes on the NAS"]
    fn measure_jump_to_first_picture() {
        use shows_core::copier::{Copier, CopyItem, Plan};
        use std::time::Instant;

        let files = std::env::var("SHOWS_BENCH_FILES").expect("SHOWS_BENCH_FILES");
        let base = std::env::var("SHOWS_BENCH_CACHE").expect("SHOWS_BENCH_CACHE");
        let play = std::env::var("SHOWS_BENCH_PLAY").map(|s| s.parse::<u64>().unwrap());
        let sources: Vec<_> = files.lines().filter(|l| !l.is_empty()).collect();
        let jumps = if play.is_ok() { 1 } else { sources.len() };
        for start in 0..jumps {
            let dir = tempfile::tempdir_in(&base).unwrap();
            let round: Vec<CopyItem> = sources
                .iter()
                .enumerate()
                .map(|(i, source)| CopyItem {
                    episode_id: format!("e{i}"),
                    show_name: "Show".into(),
                    local: dir.path().join(format!("e{i}.mkv")),
                    source: source.into(),
                })
                .collect();
            let locals: Vec<_> = round.iter().map(|i| i.local.clone()).collect();
            let paths: Vec<_> = locals.iter().map(|p| p.to_string_lossy()).collect();
            let paths: Vec<&str> = paths.iter().map(|p| p.as_ref()).collect();

            let player = headless();
            let releaser = player.clone();
            let copier = Copier::new(
                Box::new(move |load, direct| releaser.release_load(load, direct)),
                shows_core::downloads::Downloads::open(dir.path().join("downloads")),
            );
            let holder = copier.clone();
            player.set_on_load(Box::new(move |pos, path, load| {
                holder.hold(pos, &path, load)
            }));
            let ahead = copier.clone();
            let stops = Arc::new(Mutex::new((false, 0)));
            let count = stops.clone();
            player.set_on_buffer(Box::new(move |a, full, starving| {
                ahead.buffered(a, full, starving);
                let mut stops = count.lock().unwrap();
                if starving && !stops.0 {
                    stops.1 += 1;
                }
                stops.0 = starving;
            }));
            copier.set_round(Plan {
                round,
                pos: start,
                ..Plan::default()
            });
            copier.spawn();
            let jumped = Instant::now();
            player.load_round(&paths, start);
            // time-pos is set once the first frame is up.
            while player.prop_f64("time-pos").is_none() || player.video_dimensions().is_none() {
                assert!(jumped.elapsed() < Duration::from_secs(60), "no picture");
                std::thread::sleep(Duration::from_millis(2));
            }
            println!(
                "first picture after {:.3} s: {}",
                jumped.elapsed().as_secs_f64(),
                sources[start]
            );
            if let Ok(seconds) = play {
                let middle = player.prop_f64("duration").unwrap() / 2.0;
                player.seek_absolute(middle);
                std::thread::sleep(Duration::from_secs(1));
                let (from, began) = (player.prop_f64("time-pos").unwrap(), Instant::now());
                std::thread::sleep(Duration::from_secs(seconds));
                println!(
                    "played {:.2} s in {:.2} s, stood still {} times, {} of {} copied",
                    player.prop_f64("time-pos").unwrap() - from,
                    began.elapsed().as_secs_f64(),
                    stops.lock().unwrap().1,
                    locals.iter().filter(|p| p.exists()).count(),
                    locals.len()
                );
            }
            copier.stop();
            // Leaving with a video decoding crashes in the graphics driver, so
            // mpv ends first: nothing may hold the player for that.
            player.set_on_load(Box::new(|_, _, _| true));
            player.set_on_buffer(Box::new(|_, _, _| {}));
            drop(copier);
            player.handle.command(&["quit"]);
            let held = Arc::downgrade(&player);
            drop(player);
            while held.strong_count() > 0 {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    /// Every entry's file is gone, as on Dec 24. Returns what failed.
    fn round_of_gone_files(
        n: usize,
        start: usize,
    ) -> (Arc<Player>, mpsc::Receiver<(usize, String)>) {
        let player = headless();
        let (tx, failed) = mpsc::channel();
        let tx = Mutex::new(tx);
        player.set_on_file_error(Box::new(move |pos, _at, why| {
            tx.lock().unwrap().send((pos, why.to_string())).unwrap();
        }));
        player.set_on_load(Box::new(|_, _, _| true));
        let paths: Vec<String> = (0..n).map(|i| format!("/nowhere/e{i}.mkv")).collect();
        let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
        player.load_round(&paths, start);
        (player, failed)
    }

    fn stands_on(player: &Player, pos: usize) {
        let deadline = std::time::Instant::now() + WAIT;
        while !(player.held_load.lock().unwrap().is_some()
            && player.opening_pos() == Some(pos)
            && player.handle.get_property("playlist-pos") == Some(pos.to_string()))
        {
            assert!(std::time::Instant::now() < deadline, "never stood on {pos}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn playback_stands_on_a_file_that_wont_open_and_only_a_person_moves_it() {
        let (player, failed) = round_of_gone_files(4, 0);
        let (pos, why) = failed.recv_timeout(WAIT).unwrap();
        assert_eq!((pos, why.as_str()), (0, "loading failed"));
        stands_on(&player, 0);
        assert!(
            failed.recv_timeout(HELD).is_err(),
            "nothing after it is tried"
        );
        // Tried again, it fails again, and is stood on again.
        player.retry_load();
        assert_eq!(failed.recv_timeout(WAIT).unwrap().0, 0);
        stands_on(&player, 0);
        // Moved on, it is the next one's turn, and no further.
        PlayerOps::skip(&*player);
        assert_eq!(failed.recv_timeout(WAIT).unwrap().0, 1);
        stands_on(&player, 1);
        PlayerOps::previous(&*player);
        assert_eq!(failed.recv_timeout(WAIT).unwrap().0, 0);
        stands_on(&player, 0);
        assert!(failed.recv_timeout(HELD).is_err());
    }

    #[test]
    fn a_rounds_last_file_that_wont_open_doesnt_end_the_round_until_moved_past() {
        let (player, failed) = round_of_gone_files(2, 1);
        assert_eq!(failed.recv_timeout(WAIT).unwrap().0, 1);
        stands_on(&player, 1);
        std::thread::sleep(HELD);
        assert_eq!(player.shared.lock().unwrap().round.ended_count(), 0);
        PlayerOps::skip(&*player);
        let deadline = std::time::Instant::now() + WAIT;
        while player.shared.lock().unwrap().round.ended_count() == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the round never ended"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_file_back_in_place_opens_when_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("e0.wav");
        let player = headless();
        let w = watch(&player);
        player.set_on_load(Box::new(|_, _, _| true));
        let (tx, failed) = mpsc::channel();
        let tx = Mutex::new(tx);
        player.set_on_file_error(Box::new(move |pos, _, _| {
            tx.lock().unwrap().send(pos).unwrap()
        }));
        player.load_round(&[file.to_str().unwrap(), tone(440).as_str()], 0);
        assert_eq!(failed.recv_timeout(WAIT), Ok(0));
        stands_on(&player, 0);
        wav(&file, 60);
        player.retry_load();
        assert_eq!(w.opened.recv_timeout(WAIT), Ok(0));
    }
}
