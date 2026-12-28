//! Hearing on this computer what another device plays ("Following the sound" in
//! docs/feature-contracts/one-leader.md): a second libmpv, without a picture, that plays
//! the same episode in step with the other player ([`shows_core::follow`]). The window's
//! own player, its place and the lead have no part in it.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use serde_json::{Value, json};
use shows_control::{Client, Frame, TokenSource};
use shows_core::follow::{Clock, Follower, Seen, Step};
use shows_core::home::{Home, Standing};
use shows_core::replica::Replica;
use shows_core::runner::StopFlag;

use crate::mpv::{
    Api, Handle, MPV_END_FILE_REASON_ERROR, MPV_EVENT_END_FILE, MPV_EVENT_FILE_LOADED,
    MPV_EVENT_NONE, MPV_EVENT_PLAYBACK_RESTART, MpvEventEndFile,
};

const TICK: f64 = 0.1;
/// While the other plays, its feed speaks several times a second.
const SILENT: f64 = 5.0;
/// Paused, it speaks every 30 seconds.
const DEAD: f64 = 45.0;
const AGAIN: f64 = 2.0;
/// A load or seek that takes longer than this isn't waited for.
const STUCK: f64 = 8.0;
const TELL_EVERY: f64 = 60.0;
/// The furthest the sound is set earlier or later, in milliseconds.
const LATER_MOST: i64 = 2_000;
const DEFAULT_VOLUME: f64 = 70.0;

/// Where another device's player is reached.
pub type Reach = Box<dyn Fn(&str) -> Result<Client, String> + Send + Sync>;

/// The players' network ports, signed in to as this PC. `SHOWS_FOLLOW_ADDRESS` names a
/// test's player on this computer instead, whose loopback port asks for no token.
pub fn reach(token: TokenSource) -> Reach {
    Box::new(move |device| match std::env::var("SHOWS_FOLLOW_ADDRESS") {
        Ok(address) if !address.is_empty() => Client::connect_to(&address),
        _ => {
            let port = shows_control::REMOTE_PORT;
            Client::connect_remote(
                &format!("{}.home.romaine.life:{port}", device.to_lowercase()),
                token.clone(),
            )
        }
    })
}

/// What is remembered from one time to the next: how loud, and for each device how much
/// later than its player says its sound is really heard, in milliseconds.
#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Kept {
    volume: Option<f64>,
    later: BTreeMap<String, i64>,
}

#[derive(Default)]
struct State {
    kept: Kept,
    volume: f64,
    /// Set while following.
    running: Option<Arc<StopFlag>>,
    device: String,
    doing: &'static str,
    trouble: Option<String>,
    /// "Earlier" or "later" was pressed since the sound was last put in step.
    nudged: bool,
}

pub struct FollowSound {
    api: Arc<Api>,
    home: Arc<Home>,
    replica: Arc<Replica>,
    reach: Reach,
    file: PathBuf,
    /// Options for the sound's own libmpv beyond the usual ones: a test's.
    options: Vec<(&'static str, &'static str)>,
    state: Mutex<State>,
    on_change: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
}

impl FollowSound {
    pub fn new(
        api: Arc<Api>,
        home: Arc<Home>,
        replica: Arc<Replica>,
        reach: Reach,
        file: PathBuf,
    ) -> FollowSound {
        let kept = std::fs::read(&file)
            .ok()
            .and_then(|text| serde_json::from_slice(&text).ok())
            .unwrap_or_default();
        FollowSound {
            api,
            home,
            replica,
            reach,
            file,
            options: Vec::new(),
            state: Mutex::new(State {
                kept,
                ..State::default()
            }),
            on_change: Mutex::new(None),
        }
    }

    pub fn set_on_change(&self, f: Box<dyn Fn() + Send + Sync>) {
        *self.on_change.lock().unwrap() = Some(f);
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn changed(&self) {
        if let Some(f) = self.on_change.lock().unwrap().as_ref() {
            f();
        }
    }

    fn keep(&self, state: &State) {
        let text = serde_json::to_string(&state.kept).unwrap_or_default();
        if let Err(e) = std::fs::write(&self.file, text) {
            log::warn!("how the sound is followed was not saved: {e}");
        }
    }

    /// For the window: null unless following.
    pub fn status(&self) -> Value {
        let state = self.state();
        if state.running.is_none() {
            return Value::Null;
        }
        json!({
            "device": state.device,
            "state": state.doing,
            "trouble": state.trouble,
            "volume": state.volume,
            "later_ms": state.kept.later.get(&state.device).copied().unwrap_or(0),
        })
    }

    pub fn is_on(&self) -> bool {
        self.state().running.is_some()
    }

    /// Start, as loud as last time, or as the window's own player.
    pub fn start(self: &Arc<Self>, window_volume: Option<f64>) -> Result<String, String> {
        let Standing::Following { device, .. } = self.home.standing() else {
            return Err("no other device has Shows open".into());
        };
        let handle = Handle::sound_only(self.api.clone(), &self.options)?;
        let stop = StopFlag::new();
        {
            let mut state = self.state();
            if state.running.is_some() {
                return Ok(state.device.clone());
            }
            state.volume = (state.kept.volume)
                .or(window_volume.filter(|v| *v > 0.0))
                .unwrap_or(DEFAULT_VOLUME);
            handle.set_property("volume", &state.volume.to_string());
            state.device = device.clone();
            state.doing = "finding";
            state.trouble = None;
            state.running = Some(stop.clone());
        }
        let this = self.clone();
        std::thread::Builder::new()
            .name("follow-sound".into())
            .spawn(move || {
                Ear::new(&this, handle).run(&stop);
                this.ended(&stop);
            })
            .map_err(|e| {
                self.state().running = None;
                e.to_string()
            })?;
        log::info!("following the sound of {device}");
        self.changed();
        Ok(device)
    }

    pub fn stop(&self) {
        let running = self.state().running.take();
        if let Some(stop) = running {
            stop.set();
            log::info!("no longer following the sound");
            self.changed();
        }
    }

    /// The thread ended by itself.
    fn ended(&self, stop: &Arc<StopFlag>) {
        let mine = self
            .state()
            .running
            .take_if(|running| Arc::ptr_eq(running, stop))
            .is_some();
        if mine {
            self.changed();
        }
    }

    /// How loud it is here. The other device's volume is its own.
    pub fn set_volume(&self, volume: f64) {
        {
            let mut state = self.state();
            state.volume = volume.clamp(0.0, 130.0);
            // Muted is for now; next time it is to be heard again.
            if state.volume > 0.0 {
                state.kept.volume = Some(state.volume);
                self.keep(&state);
            }
        }
        self.changed();
    }

    /// Sound that much later than the other's player says, or earlier if negative.
    pub fn nudge(&self, by_ms: i64) {
        {
            let mut state = self.state();
            let device = state.device.clone();
            let later = state.kept.later.entry(device).or_default();
            *later = (*later + by_ms).clamp(-LATER_MOST, LATER_MOST);
            state.nudged = true;
            self.keep(&state);
        }
        self.changed();
    }

    /// Whether the episode's file is there, and where.
    fn file_of(&self, show_id: &str, episode_id: &str) -> Result<PathBuf, String> {
        let show = self
            .replica
            .show(show_id)
            .map_err(|e| format!("can't ask home for the episode: {e}"))?
            .ok_or("the show isn't in the library")?;
        let episode = show
            .episodes
            .iter()
            .find(|e| e.id == episode_id)
            .ok_or("the episode isn't in the library")?;
        let path = shows_core::nas::local(&shows_core::ordering::join_path(
            &show.root_path,
            &episode.relative_path,
        ));
        match path.is_file() {
            true => Ok(path),
            false => Err("can't get the episode from the NAS".into()),
        }
    }
}

/// What one connection to the other player has said.
struct Heard {
    seen: Option<Seen>,
    clock: Clock,
    /// When it last said anything.
    alive: f64,
    ended: Option<String>,
    /// Nobody listens to this connection any more.
    dropped: bool,
}

type Feed = Arc<Mutex<Heard>>;

fn heard(feed: &Feed) -> MutexGuard<'_, Heard> {
    feed.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The following itself, on its own thread.
struct Ear<'a> {
    of: &'a Arc<FollowSound>,
    mpv: Handle,
    began: Instant,
    feed: Option<Feed>,
    /// When to connect again.
    connect_at: f64,
    follower: Follower,
    opened: Option<String>,
    loaded: bool,
    /// The episode that can't be played here, and when to look again.
    failed: Option<(String, f64)>,
    track: Option<String>,
    volume: f64,
    paused: bool,
    /// When the load or the seek under way began; mpv's position until then is old.
    busy_since: Option<f64>,
    seeking: bool,
    told_at: f64,
}

impl Ear<'_> {
    fn new(of: &Arc<FollowSound>, mpv: Handle) -> Ear<'_> {
        Ear {
            of,
            mpv,
            began: Instant::now(),
            feed: None,
            connect_at: 0.0,
            follower: Follower::default(),
            opened: None,
            loaded: false,
            failed: None,
            track: None,
            volume: f64::NAN,
            paused: true,
            busy_since: None,
            seeking: false,
            told_at: 0.0,
        }
    }

    fn now(&self) -> f64 {
        self.began.elapsed().as_secs_f64()
    }

    fn run(&mut self, stop: &StopFlag) {
        while !stop.is_set() {
            // Playing here took the lead, so there is nothing left to follow.
            if self.of.home.leads() {
                break;
            }
            self.volume();
            let (doing, trouble) = match self.tick() {
                Ok(doing) => (doing, None),
                Err(why) => ("trouble", Some(why)),
            };
            self.say(doing, trouble);
            self.events();
        }
        self.drop_feed();
    }

    fn say(&self, doing: &'static str, trouble: Option<String>) {
        let mut state = self.of.state();
        if state.doing == doing && state.trouble == trouble {
            return;
        }
        if let Some(why) = trouble.as_ref().filter(|why| state.trouble.as_ref() != Some(*why)) {
            log::warn!("following the sound of {}: {why}", state.device);
        }
        state.doing = doing;
        state.trouble = trouble;
        drop(state);
        self.of.changed();
    }

    fn volume(&mut self) {
        let wanted = self.of.state().volume;
        if wanted != self.volume {
            self.volume = wanted;
            self.mpv.set_property("volume", &wanted.to_string());
        }
    }

    fn drop_feed(&mut self) {
        if let Some(feed) = self.feed.take() {
            heard(&feed).dropped = true;
        }
    }

    /// Listen to `device` until the connection ends, on a thread of its own.
    fn connect(&mut self, device: String) {
        let feed: Feed = Arc::new(Mutex::new(Heard {
            seen: None,
            clock: Clock::default(),
            alive: self.now(),
            ended: None,
            dropped: false,
        }));
        self.feed = Some(feed.clone());
        let (of, began) = (self.of.clone(), self.began);
        let listening = std::thread::Builder::new()
            .name("follow-sound-feed".into())
            .spawn(move || {
                let ended = (of.reach)(&device).and_then(|client| {
                    client.watch(|frame| hear(&feed, frame, began.elapsed().as_secs_f64()))
                });
                heard(&feed).ended = Some(ended.err().unwrap_or_else(|| "it closed".into()));
            });
        if let Err(e) = listening {
            log::error!("no thread to follow the sound with: {e}");
            self.feed = None;
        }
    }

    /// One look at both sides. Answers what the window shows.
    fn tick(&mut self) -> Result<&'static str, String> {
        let now = self.now();
        let device = {
            let mut state = self.of.state();
            // Out of touch with home, the last known device is as good as any.
            if let Standing::Following { device, .. } = self.of.home.standing()
                && device != state.device
            {
                state.device = device;
                drop(state);
                self.drop_feed();
                self.connect_at = now;
                state = self.of.state();
            }
            state.device.clone()
        };
        let Some(feed) = self.feed.clone() else {
            if now >= self.connect_at {
                self.connect(device);
            }
            self.pause(true);
            return match &self.of.state().trouble {
                Some(why) => Err(why.clone()),
                None => Ok("finding"),
            };
        };
        let (seen, target, trouble) = {
            let heard = heard(&feed);
            let trouble = if let Some(why) = &heard.ended {
                Some(format!("can't hear from {device}: {why}"))
            } else if now - heard.alive > DEAD
                || heard.seen.as_ref().is_some_and(|s| s.moving) && now - heard.alive > SILENT
            {
                Some(format!("{device} went silent"))
            } else {
                None
            };
            let target = heard.seen.as_ref().and_then(|s| match s.moving {
                true => heard.clock.at(now),
                false => s.position,
            });
            (heard.seen.clone(), target, trouble)
        };
        if let Some(why) = trouble {
            self.connect_at = now + AGAIN;
            self.drop_feed();
            return Err(why);
        }
        let Some(seen) = seen else {
            return Ok("finding");
        };
        if !seen.leads {
            self.pause(true);
            return Err(format!("{device} isn't the one playing"));
        }
        let (Some((show, episode)), Some(target)) = (&seen.on, target) else {
            self.pause(true);
            return Ok("waiting");
        };
        let (later, nudged) = {
            let mut state = self.of.state();
            let later = state.kept.later.get(&device).copied().unwrap_or(0);
            (later as f64 / 1000.0, std::mem::take(&mut state.nudged))
        };
        if nudged {
            self.follower.moved();
        }
        // Paused, there is no delay to make up for.
        let target = (if seen.moving { target - later } else { target }).max(0.0);
        if self.opened.as_ref() != Some(episode) {
            self.open(show, episode, target, now)?;
            return Ok("opening");
        }
        if !self.loaded {
            return Ok("opening");
        }
        if seen.track.is_some() && seen.track != self.track {
            self.track = seen.track.clone();
            self.mpv
                .set_property("aid", self.track.as_deref().unwrap_or("auto"));
        }
        self.pause(!seen.moving);
        let doing = if seen.moving { "playing" } else { "paused" };
        if self.busy_since.is_some_and(|since| now - since < STUCK) {
            return Ok(doing);
        }
        let position = if seen.moving { "audio-pts" } else { "time-pos" };
        let Some(here) = self.number(position) else {
            return Ok(doing);
        };
        // Read after the property, which may have waited for mpv.
        let target = if seen.moving { target + self.now() - now } else { target };
        if seen.moving && now - self.told_at > TELL_EVERY {
            self.told_at = now;
            log::info!(
                "the sound is {:+.3} s from {device}'s, speed {}, set {later:+.2} s later",
                here - target,
                self.follower.speed()
            );
        }
        match self.follower.step(target, here, seen.moving, now) {
            Step::Stay => {}
            Step::Speed(speed) => self.mpv.set_property("speed", &speed.to_string()),
            Step::Seek(to) => {
                self.busy_since = Some(now);
                self.seeking = true;
                self.mpv
                    .command(&["seek", &format!("{to:.3}"), "absolute+exact"]);
            }
        }
        Ok(doing)
    }

    fn number(&self, name: &str) -> Option<f64> {
        self.mpv.get_property(name)?.parse().ok()
    }

    fn pause(&mut self, paused: bool) {
        if self.paused != paused {
            self.paused = paused;
            self.follower.fresh();
            self.mpv
                .set_property("pause", if paused { "yes" } else { "no" });
        }
    }

    fn open(&mut self, show: &str, episode: &str, at: f64, now: f64) -> Result<(), String> {
        if let Some((failed, again)) = &self.failed
            && failed == episode
            && now < *again
        {
            return Err(self.of.state().trouble.clone().unwrap_or_default());
        }
        self.pause(true);
        self.failed = Some((episode.into(), now + 5.0));
        let path = self.of.file_of(show, episode).inspect_err(|_| {
            // The old episode's sound isn't what plays there any more.
            self.mpv.command(&["stop"]);
            self.opened = None;
            self.loaded = false;
        })?;
        self.failed = None;
        self.opened = Some(episode.into());
        self.loaded = false;
        self.track = None;
        self.seeking = false;
        self.busy_since = Some(now);
        self.follower.fresh();
        self.mpv.set_property("start", &format!("{at:.3}"));
        self.mpv
            .command(&["loadfile", &path.to_string_lossy(), "replace"]);
        Ok(())
    }

    /// What mpv says until the next look.
    fn events(&mut self) {
        let until = self.now() + TICK;
        loop {
            let event = self.mpv.wait_event((until - self.now()).max(0.0));
            if event.is_null() {
                return;
            }
            match unsafe { (*event).event_id } {
                MPV_EVENT_NONE => return,
                MPV_EVENT_FILE_LOADED => self.loaded = true,
                MPV_EVENT_PLAYBACK_RESTART => {
                    let took = self.busy_since.take().map(|since| self.now() - since);
                    match took.filter(|_| self.seeking) {
                        Some(took) => self.follower.sought(took),
                        None => self.follower.fresh(),
                    }
                    self.seeking = false;
                }
                MPV_EVENT_END_FILE => {
                    let end = unsafe { (*event).data as *const MpvEventEndFile };
                    if !end.is_null() && unsafe { (*end).reason } == MPV_END_FILE_REASON_ERROR {
                        let why = self.mpv.error_text(unsafe { (*end).error });
                        let episode = self.opened.take().unwrap_or_default();
                        self.loaded = false;
                        self.failed = Some((episode, self.now() + 30.0));
                        self.say("trouble", Some(format!("the episode won't play here: {why}")));
                    }
                }
                _ => {}
            }
        }
    }
}

/// One thing the other player's feed said, at `at`.
fn hear(feed: &Feed, frame: Frame, at: f64) -> Result<(), String> {
    let mut heard = heard(feed);
    if heard.dropped {
        return Err("no longer listened to".into());
    }
    heard.alive = at;
    if let Frame::Status { status } = frame {
        let seen = Seen::of(&status);
        // A clock runs through one stretch of playing only.
        if (heard.seen.as_ref()).is_none_or(|was| was.on != seen.on || was.moving != seen.moving) {
            heard.clock.clear();
        }
        if let (true, Some(position)) = (seen.moving, seen.position) {
            heard.clock.hear(position, at);
        }
        heard.seen = Some(seen);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use shows_core::service::Service;
    use std::io::Read;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use tiny_http::{Header, Response, Server, StatusCode};

    /// Another device's player, on this computer: at `from` seconds when made.
    struct Tv {
        began: Instant,
        from: f64,
        playing: AtomicBool,
        episode: Mutex<String>,
    }

    impl Tv {
        fn position(&self) -> f64 {
            self.from + self.began.elapsed().as_secs_f64()
        }
        fn frame(&self) -> String {
            let playing = self.playing.load(Ordering::SeqCst);
            let status = json!({
                "round_pos": 0,
                "round": [{"show_id": self.episode.lock().unwrap().split('/').next(), "episode_id": self.episode.lock().unwrap().split('/').nth(1)}],
                "lead": {"standing": "leading"},
                // Muted: that is its own affair.
                "playback": {
                    "time_pos": if playing { self.position() } else { 30.0 },
                    "paused": !playing, "core_idle": !playing, "aid": "1", "volume": 0.0,
                },
            });
            format!("event: status\ndata: {status}\n\n")
        }
    }

    struct Feed(Arc<Tv>, Vec<u8>);

    impl Read for Feed {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            if self.1.is_empty() {
                std::thread::sleep(Duration::from_millis(100));
                // The comment pushes the frame out, as the player's own feed does.
                self.1 = format!("{}:{}\n\n", self.0.frame(), " ".repeat(1200)).into_bytes();
            }
            let n = out.len().min(self.1.len());
            out[..n].copy_from_slice(&self.1[..n]);
            self.1.drain(..n);
            Ok(n)
        }
    }

    /// The other player and the service in one: it leads, and says what it plays.
    fn serve(tv: Arc<Tv>) -> String {
        let server = Server::http("127.0.0.1:0").unwrap();
        let address = server.server_addr().to_string();
        std::thread::spawn(move || {
            for request in server.incoming_requests() {
                let tv = tv.clone();
                std::thread::spawn(move || {
                    let text = match request.url() {
                        "/status/stream" => {
                            let kind = Header::from_bytes("Content-Type", "text/event-stream");
                            let feed = Feed(tv, Vec::new());
                            let response =
                                Response::new(StatusCode(200), vec![kind.unwrap()], feed, None, None)
                                    .with_chunked_threshold(0);
                            let _ = request.respond(response);
                            return;
                        }
                        "/remote/info" => json!({"application": "shows-desktop", "protocol": 1}),
                        _ => json!({"value": {"answer": "elsewhere", "device": "tv", "playing": true}}),
                    };
                    let _ = request.respond(Response::from_string(text.to_string()));
                });
            }
        });
        address
    }

    struct Here {
        follow: Arc<FollowSound>,
        tv: Arc<Tv>,
        dir: tempfile::TempDir,
        episodes: Vec<String>,
    }

    fn here() -> Here {
        let dir = tempfile::tempdir().unwrap();
        let library = Arc::new(Replica::new(":memory:"));
        let mut episodes = Vec::new();
        for name in ["One", "Two"] {
            let root = dir.path().join(name);
            // As the library names a file: its folder and the file, joined by a backslash.
            let file = shows_core::ordering::join_path(root.to_str().unwrap(), "e.wav");
            if let Some(folder) = std::path::Path::new(&file).parent() {
                std::fs::create_dir_all(folder).unwrap();
            }
            crate::player::tests::wav(file.as_ref(), 300);
            library
                .create_show("p", name, root.to_str().unwrap(), &["e.wav".into()])
                .unwrap();
        }
        for show in library.all_shows().unwrap() {
            episodes.push(format!("{}/{}", show.id, show.episodes[0].id));
        }
        let tv = Arc::new(Tv {
            began: Instant::now(),
            from: 100.0,
            playing: true.into(),
            episode: Mutex::new(episodes[0].clone()),
        });
        let address = serve(tv.clone());
        let home = Arc::new(Home::new(Arc::new(Service::new(
            &format!("http://{address}"),
            Box::new(|| Ok(None)),
        ))));
        home.open();
        let mut follow = FollowSound::new(
            Api::load().unwrap(),
            home,
            library,
            Box::new(move |_| Client::connect_to(&address)),
            dir.path().join("follow.json"),
        );
        follow.options = vec![("ao", "null")];
        Here { follow: Arc::new(follow), tv, dir, episodes }
    }

    fn until(what: &str, seconds: u64, ready: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(seconds);
        while !ready() {
            assert!(Instant::now() < deadline, "never: {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Runs the following on this thread for `seconds`, and answers how far the sound is
    /// from the other player, by the middle of its last second.
    fn follow_for(ear: &mut Ear<'_>, tv: &Tv, seconds: f64) -> f64 {
        let end = ear.now() + seconds;
        let mut off = Vec::new();
        while ear.now() < end {
            ear.volume();
            ear.tick().unwrap();
            ear.events();
            if ear.now() > end - 1.0
                && let Some(here) = ear.number("audio-pts")
            {
                off.push(here - tv.position());
            }
        }
        off.sort_by(f64::total_cmp);
        off[off.len() / 2]
    }

    #[test]
    fn the_sound_keeps_step_and_goes_along_with_the_episode() {
        let h = here();
        h.follow.state().device = "tv".into();
        let mpv = Handle::sound_only(h.follow.api.clone(), &h.follow.options).unwrap();
        let mut ear = Ear::new(&h.follow, mpv);
        let off = follow_for(&mut ear, &h.tv, 14.0);
        assert!(off.abs() < 0.06, "{off} s off");

        h.follow.nudge(200);
        let off = follow_for(&mut ear, &h.tv, 14.0);
        assert!((off + 0.2).abs() < 0.06, "{off} s off, asked for 0.2 s later");
        h.follow.nudge(-200);

        *h.tv.episode.lock().unwrap() = h.episodes[1].clone();
        let off = follow_for(&mut ear, &h.tv, 14.0);
        assert!(off.abs() < 0.06, "{off} s off in the next episode");
        assert!(ear.mpv.get_property("path").unwrap().contains("Two"));

        h.tv.playing.store(false, Ordering::SeqCst);
        let end = ear.now() + 5.0;
        while ear.now() < end {
            ear.tick().unwrap();
            ear.events();
        }
        assert_eq!(ear.mpv.get_property("pause").as_deref(), Some("yes"));
        assert!((ear.number("time-pos").unwrap() - 30.0).abs() < 0.3);
    }

    #[test]
    fn how_loud_it_is_here_is_its_own_and_is_remembered() {
        let h = here();
        assert_eq!(h.follow.status(), Value::Null);
        assert_eq!(h.follow.start(Some(0.0)).unwrap(), "tv");
        assert_eq!(h.follow.status()["volume"], DEFAULT_VOLUME, "never silent at first");
        until("it plays", 10, || h.follow.status()["state"] == "playing");
        h.follow.set_volume(40.0);
        h.follow.set_volume(0.0);
        h.follow.nudge(-50);
        assert_eq!(h.follow.status()["volume"], 0.0);
        h.follow.stop();
        assert_eq!(h.follow.status(), Value::Null);

        let kept: Kept =
            serde_json::from_slice(&std::fs::read(h.dir.path().join("follow.json")).unwrap()).unwrap();
        assert_eq!((kept.volume, kept.later["tv"]), (Some(40.0), -50));
        h.follow.start(Some(90.0)).unwrap();
        assert_eq!(h.follow.status()["volume"], 40.0);
        h.follow.stop();
    }

    #[test]
    fn a_missing_file_is_said_and_looked_for_again() {
        let h = here();
        let files = ["One", "Two"].map(|name| {
            let root = h.dir.path().join(name);
            shows_core::ordering::join_path(root.to_str().unwrap(), "e.wav")
        });
        for file in &files {
            std::fs::rename(file, format!("{file}.away")).unwrap();
        }
        h.follow.start(None).unwrap();
        until("it says so", 10, || {
            h.follow.status()["trouble"] == "can't get the episode from the NAS"
        });
        for file in &files {
            std::fs::rename(format!("{file}.away"), file).unwrap();
        }
        until("it plays", 15, || h.follow.status()["state"] == "playing");
        h.follow.stop();
    }
}
