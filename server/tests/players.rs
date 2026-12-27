//! Whole players, less the window: two runners and the service, passing the
//! lead between them.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use shows_core::away::Kept;
use shows_core::home::{Home, Standing};
use shows_core::leaves::LeaveLog;
use shows_core::pending::{PendingList, PendingWatches};
use shows_core::playlist::PlaylistChoice;
use shows_core::replica::Replica;
use shows_core::runner::{Bring, Callbacks, CheckHome, ControlOutcome, PlayerOps, PlayerShutdown, Runner, StopFlag};
use shows_core::service::Service;
use shows_server::{Shows, routes};

/// A player that opens each file at once and plays only as far as it's told.
struct Screen {
    runner: OnceLock<Weak<Runner>>,
    paused: AtomicBool,
    /// The last load is done, its resume position included.
    loaded: AtomicBool,
    time: Mutex<f64>,
    cleared: Mutex<bool>,
    wake: Condvar,
}

impl PlayerOps for Screen {
    fn load_round(&self, _paths: &[&str], start: usize) {
        self.loaded.store(false, Ordering::SeqCst);
        *self.time.lock().unwrap() = 0.0;
        self.runner.get().unwrap().upgrade().unwrap().on_file_loaded(start);
        self.loaded.store(true, Ordering::SeqCst);
    }
    fn playlist_clear(&self) {
        *self.cleared.lock().unwrap() = true;
        self.wake.notify_all();
    }
    fn wait_for_round_end(&self, stop: &StopFlag) -> Result<(), PlayerShutdown> {
        let mut cleared = self.cleared.lock().unwrap();
        *cleared = false; // as the real one does
        while !*cleared && !stop.is_set() {
            cleared = self.wake.wait_timeout(cleared, Duration::from_millis(20)).unwrap().0;
        }
        *cleared = false;
        Err(PlayerShutdown("interrupted".into()))
    }
    fn set_pause(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
    }
    fn paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }
    fn time_pos(&self) -> Option<f64> {
        Some(*self.time.lock().unwrap())
    }
    fn duration(&self) -> Option<f64> {
        Some(1200.0)
    }
    fn seek_absolute(&self, seconds: f64) {
        *self.time.lock().unwrap() = seconds;
    }
    fn show_text(&self, _: &str, _: i64) {}
    fn skip(&self) {}
    fn previous(&self) {}
    fn set_sub(&self, _: &str) {}
    fn set_audio(&self, _: &str) {}
    fn has_sub(&self, _: &str) -> bool {
        true
    }
    fn has_audio(&self, _: &str) -> bool {
        true
    }
    fn set_playlist_pos(&self, _: usize) {}
    fn release_load(&self, _: u64, _: Option<shows_core::direct::Direct>) {}
    fn reload_current(&self) {}
    fn retry_load(&self) {}
}

struct House {
    dir: tempfile::TempDir,
    address: String,
    db: String,
    _runtime: tokio::runtime::Runtime,
}

fn house() -> House {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("shows.db").to_str().unwrap().to_string();
    let library = Replica::new(&db);
    for (playlist, name) in [("evening", "Alpha"), ("evening", "Beta"), ("morning", "Gamma")] {
        let files = ["1.mkv".to_string(), "2.mkv".to_string()];
        library.create_show(playlist, name, &format!("S:\\{name}"), &files).unwrap();
    }
    serve(dir, db)
}

fn serve(dir: tempfile::TempDir, db: String) -> House {
    let library = Replica::connect(&db);
    let sign_in = Box::new(|h: &axum::http::HeaderMap| {
        h.get("authorization")
            .and_then(|v| v.to_str().ok()?.strip_prefix("Bearer "))
            .map(str::to_string)
            .ok_or("no token".to_string())
    });
    let shows = Shows::new(library, sign_in).unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let listener = runtime.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    runtime.spawn(async move { axum::serve(listener, routes(shows)).await });
    House { dir, address, db, _runtime: runtime }
}

struct Pc {
    runner: Arc<Runner>,
    screen: Arc<Screen>,
    home: Arc<Home>,
    link: Arc<AtomicBool>,
    pending: Arc<PendingWatches>,
    stop: Arc<StopFlag>,
}

impl House {
    /// The service stopped and started again on the same library.
    fn restarted(self) -> House {
        self._runtime.shutdown_background();
        serve(self.dir, self.db)
    }

    fn pc(&self, name: &'static str, playlist: &str) -> Pc {
        self.pc_on(name, playlist, true)
    }

    /// `linked` says whether it can reach the service as it opens.
    fn pc_on(&self, name: &'static str, playlist: &str, linked: bool) -> Pc {
        let link = Arc::new(AtomicBool::new(linked));
        let up = link.clone();
        let service = Arc::new(Service::new(
            &self.address,
            Box::new(move || match up.load(Ordering::SeqCst) {
                true => Ok(Some(name.into())),
                false => Err("no network".into()),
            }),
        ));
        let home = Arc::new(Home::new(service.clone()));
        let screen = Arc::new(Screen {
            runner: OnceLock::new(),
            paused: AtomicBool::new(true),
            loaded: AtomicBool::new(false),
            time: Mutex::new(0.0),
            cleared: Mutex::new(false),
            wake: Condvar::new(),
        });
        let folder = self.dir.path().join(name);
        std::fs::create_dir_all(&folder).unwrap();
        let list = |kind: &str| self.dir.path().join(format!("{name}-{kind}.jsonl"));
        let pending = Arc::new(PendingList::open(list("watches")));
        let choice = PlaylistChoice::open(self.dir.path().join(format!("{name}.txt")));
        choice.save(playlist).unwrap();
        let stop = StopFlag::new();
        let runner = Arc::new(
            Runner::new(
                Arc::new(Replica::remote(service)),
                pending.clone(),
                Arc::new(LeaveLog::new(PendingList::open(list("leaves")), name)),
                screen.clone(),
                Arc::new(choice),
                stop.clone(),
                shows_core::runner::Watching::new(
                    self.dir.path().join(format!("{name}-watching")),
                    self.dir.path().join(format!("{name}-downloads")),
                ),
                Callbacks::default(),
            )
            .with_home(home.clone(), Kept::open(folder)),
        );
        screen.runner.set(Arc::downgrade(&runner)).unwrap();
        let running = runner.clone();
        std::thread::spawn(move || running.run());
        let pc = Pc { runner, screen, home, link, pending, stop };
        if linked || pc.runner.is_offline() {
            pc.loaded();
        }
        pc
    }

    fn library(&self) -> Replica {
        Replica::open_read_only(&self.db).unwrap()
    }
}

impl Pc {
    fn episode(&self) -> Option<String> {
        self.runner.playing_episode()
    }
    fn loaded(&self) {
        self.until("a round is loaded", |p| p.screen.loaded.load(Ordering::SeqCst));
    }
    /// Do `what`, which reloads the round, and wait for that.
    fn reloads<T>(&self, what: impl FnOnce(&Runner) -> T) -> T {
        self.screen.loaded.store(false, Ordering::SeqCst);
        let done = what(&self.runner);
        self.loaded();
        done
    }
    fn unplug(&self) {
        self.link.store(false, Ordering::SeqCst);
        self.runner.check_database();
    }
    fn plug_in(&self) {
        self.link.store(true, Ordering::SeqCst);
        self.runner.check_database();
    }
    fn close(self) {
        self.runner.close();
    }
    fn time(&self) -> f64 {
        *self.screen.time.lock().unwrap()
    }
    fn play_to(&self, seconds: f64) {
        *self.screen.time.lock().unwrap() = seconds;
    }
    /// What the push thread does with what the service last said.
    fn hears(&self) {
        let now = self.home.next(None).unwrap();
        self.runner.heard(&now);
    }
    fn until(&self, what: &str, done: impl Fn(&Pc) -> bool) {
        let began = Instant::now();
        while !done(self) {
            assert!(began.elapsed() < Duration::from_secs(5), "never: {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Pc {
    fn drop(&mut self) {
        self.stop.set();
        self.stop.wake();
    }
}

#[test]
fn a_second_pc_opens_on_the_leaders_playlist_and_spot_and_is_asked() {
    let house = house();
    let up = house.pc("upstairs", "evening");
    assert_eq!(up.runner.play().status(), "playing");
    up.play_to(300.0);
    up.runner.beat();

    let down = house.pc("downstairs", "morning");
    assert_eq!(down.episode(), up.episode());
    assert_eq!(down.time(), 300.0);
    assert_eq!(down.runner.play().status(), "playing_elsewhere");
    assert_eq!(down.runner.skip().status(), "playing_elsewhere");
    assert!(down.screen.paused());
    assert!(!up.screen.paused());
    assert_eq!(down.pending.count(), 0);
}

#[test]
fn taking_over_plays_from_the_exact_spot_and_back_again() {
    let house = house();
    let up = house.pc("upstairs", "evening");
    up.runner.play();
    up.play_to(300.0);
    up.runner.beat();
    let down = house.pc("downstairs", "evening");

    // Ten seconds on from the last report when downstairs takes over.
    up.play_to(310.0);
    std::thread::scope(|s| {
        s.spawn(|| up.until("upstairs hears", |p| {
            p.hears();
            p.screen.paused()
        }));
        assert!(down.runner.take_over().ok());
    });
    down.until("downstairs plays", |p| !p.screen.paused() && p.time() == 310.0);
    assert!(up.screen.paused());

    down.play_to(500.0);
    down.runner.pause();
    // Paused there, so upstairs needs no question; it catches up first.
    up.hears();
    assert!(up.runner.play().ok());
    up.until("upstairs plays", |p| !p.screen.paused() && p.time() == 500.0);
    down.hears();
    assert!(matches!(down.home.standing(), Standing::Following { .. }));
}

/// The leader finished its round and went quiet before drawing another.
#[test]
fn a_pc_that_doesnt_lead_shows_a_new_round_and_writes_it_once_it_plays() {
    let house = house();
    let library = Replica::new(&house.db);
    library
        .save_leadership(&serde_json::from_value(serde_json::json!({
            "leader": {"device": "phone", "term": 3, "playing": false, "seen_at": 0},
            "term": 3, "place": null, "version": 9, "handover": null
        })).unwrap())
        .unwrap();
    let house = house.restarted();
    let up = house.pc("upstairs", "evening");
    assert!(matches!(up.home.standing(), Standing::Following { .. }));
    let shown = up.episode();
    assert!(shown.is_some());
    assert!(house.library().get_round_queue().unwrap().is_empty());
    assert!(up.reloads(|r| r.play()).ok());
    assert_eq!(up.episode(), shown);
    up.until("it is written", |_| house.library().get_round_queue().unwrap().len() == 2);
    up.until("it plays", |p| !p.screen.paused());
}

struct Stop<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// The window's own timer reports the place, and a reload wakes it at once.
#[test]
fn a_pc_taking_over_never_reports_its_own_old_spot() {
    let house = house();
    let up = house.pc("upstairs", "evening");
    let down = house.pc("downstairs", "evening");
    let (mut leader, mut other) = (&up, &down);
    leader.runner.play();
    for turn in 1..=20 {
        let left = f64::from(turn) * 50.0;
        leader.play_to(left);
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                while !done.load(std::sync::atomic::Ordering::SeqCst) {
                    other.runner.beat();
                }
            });
            s.spawn(|| {
                leader.until("the leader hears", |p| {
                    p.hears();
                    p.screen.paused()
                })
            });
            // Ends the timer when this fails too.
            let _stop = Stop(&done);
            assert!(other.runner.take_over().ok());
            other.until("it plays on", |p| !p.screen.paused() && p.time() == left);
        });
        std::mem::swap(&mut leader, &mut other);
    }
}

#[test]
fn a_pc_cut_off_plays_on_and_sends_what_it_watched_if_nobody_took_over() {
    let house = house();
    let up = house.pc("upstairs", "evening");
    up.runner.play();
    up.play_to(100.0);
    up.runner.beat();
    let episode = up.episode().unwrap();

    up.link.store(false, Ordering::SeqCst);
    up.runner.check_database();
    up.runner.beat();
    assert_eq!(up.home.standing(), Standing::CutOff);
    assert!(!up.screen.paused());
    up.runner.on_natural_end();
    assert_eq!(up.pending.count(), 1);
    assert!(house.library().watched_among(std::slice::from_ref(&episode)).unwrap().is_empty());

    up.link.store(true, Ordering::SeqCst);
    up.runner.check_database();
    assert_eq!(up.home.standing(), Standing::Leading);
    assert_eq!(up.pending.count(), 0);
    assert!(house.library().watched_among(&[episode.clone()]).unwrap().contains(&episode));
}

#[test]
fn a_pc_replaced_while_cut_off_stops_and_sends_nothing_by_itself() {
    let house = house();
    let up = house.pc("upstairs", "evening");
    let down = house.pc("downstairs", "evening");
    up.runner.play();
    up.play_to(100.0);
    up.runner.beat();
    let episode = up.episode().unwrap();

    up.link.store(false, Ordering::SeqCst);
    up.runner.check_database();
    up.runner.on_natural_end();
    down.home.look().unwrap();
    down.home.take_over();
    down.runner.play();
    down.until("downstairs plays", |p| !p.screen.paused() && p.time() == 100.0);
    down.play_to(200.0);
    down.runner.beat();

    up.link.store(true, Ordering::SeqCst);
    up.runner.check_database();
    assert!(up.runner.is_apart());
    assert!(up.screen.paused());
    assert_eq!(up.pending.count(), 1);
    assert!(house.library().watched_among(std::slice::from_ref(&episode)).unwrap().is_empty());
    assert_eq!(house.library().resume_pos(&episode).unwrap(), Some(200.0));
}

fn status(outcome: ControlOutcome) -> &'static str {
    outcome.status()
}

impl House {
    fn watched(&self, episode: &str) -> bool {
        let id = [episode.to_string()];
        !self.library().watched_among(&id).unwrap().is_empty()
    }
    fn spot(&self, episode: &str) -> Option<f64> {
        self.library().resume_pos(episode).unwrap()
    }
    /// Upstairs at 100 s with its round kept, then closed: the state a device
    /// is in when it is next opened with no connection.
    fn left_at_100(&self) -> String {
        let up = self.pc("upstairs", "evening");
        up.runner.play();
        up.play_to(100.0);
        up.runner.beat();
        up.runner.check_database();
        let episode = up.episode().unwrap();
        up.close();
        episode
    }
}

#[test]
fn offline_starts_only_when_chosen_and_confirmed() {
    let house = house();
    let episode = house.left_at_100();
    let up = house.pc_on("upstairs", "evening", false);
    assert_eq!(status(up.runner.play()), "service_away");
    assert_eq!(status(up.runner.go_offline(false)), "confirm_offline");
    std::thread::sleep(Duration::from_millis(100));
    assert!(!up.runner.is_offline());
    assert!(up.screen.paused());
    assert_eq!(up.episode(), None);

    assert!(up.reloads(|r| r.go_offline(true)).ok());
    assert_eq!(up.episode(), Some(episode));
    assert_eq!(up.time(), 100.0);
    assert!(!up.screen.paused());
}

#[test]
fn a_device_never_opened_before_has_nothing_to_play_offline() {
    let house = house();
    let up = house.pc_on("upstairs", "evening", false);
    assert_eq!(status(up.runner.go_offline(true)), "nothing_saved");
    assert!(!up.runner.is_offline());
}

#[test]
fn offline_goes_on_into_new_rounds_and_sends_nothing_until_asked() {
    let house = house();
    let first = house.left_at_100();
    let up = house.pc_on("upstairs", "evening", false);
    up.reloads(|r| r.go_offline(true));
    let mut seen = vec![first.clone()];
    // Both of the round's episodes, then on into the next round.
    up.runner.on_natural_end();
    up.screen.load_round(&[], 1);
    seen.push(up.episode().unwrap());
    up.runner.on_natural_end();
    up.reloads(|r| r.reload_round());
    let next = up.episode().unwrap();
    assert!(!seen.contains(&next));
    up.play_to(77.0);
    up.runner.save_resume();

    // The connection is back, and Shows is opened again: still offline.
    up.plug_in();
    up.close();
    let up = house.pc("upstairs", "evening");
    assert!(up.runner.is_offline());
    assert_eq!((up.episode(), up.time()), (Some(next.clone()), 77.0));
    up.runner.check_database();
    assert!(!house.watched(&seen[0]) && !house.watched(&seen[1]));

    // Home is where it was, so it is simply added: marks, round and spot.
    assert_eq!(up.reloads(|r| r.check_home()), CheckHome::Added);
    assert!(!up.runner.is_offline());
    assert!(house.watched(&seen[0]) && house.watched(&seen[1]));
    assert_eq!(house.spot(&next), Some(77.0));
    assert_eq!((up.episode(), up.time()), (Some(next.clone()), 77.0));
    assert!(up.screen.paused());
    assert_eq!(up.runner.check_home(), CheckHome::NothingWaiting);
    up.close();
    let down = house.pc("downstairs", "morning");
    down.runner.play();
    assert_eq!(house.pc("upstairs", "evening").episode(), down.episode());
}

/// Upstairs watched the first episode offline and is 40 s into the second;
/// downstairs meanwhile took home to 600 s in the first.
fn both_moved(house: &House) -> (Pc, Pc, String, String) {
    let first = house.left_at_100();
    let up = house.pc_on("upstairs", "evening", false);
    up.reloads(|r| r.go_offline(true));
    up.runner.on_natural_end();
    up.screen.load_round(&[], 1);
    let second = up.episode().unwrap();
    up.play_to(40.0);
    up.runner.save_resume();
    let down = house.pc("downstairs", "evening");
    down.runner.play();
    down.play_to(600.0);
    down.runner.beat();
    up.link.store(true, Ordering::SeqCst);
    (up, down, first, second)
}

#[test]
fn check_home_changes_nothing_when_home_has_moved_on() {
    let house = house();
    let (up, down, first, second) = both_moved(&house);
    let CheckHome::MovedOn { leader, home, here, watched_here } = up.runner.check_home() else {
        panic!("home had moved on");
    };
    assert_eq!(leader.as_deref(), Some("downstairs"));
    assert!(!home.as_ref().unwrap().show.is_empty());
    assert!(here.as_ref().unwrap().episode == "1" || here.as_ref().unwrap().episode == "2");
    assert_eq!(home.map(|p| (p.episode_id, p.position)), Some((first.clone(), 600.0)));
    assert_eq!(here.map(|p| (p.episode_id, p.position)), Some((second, 40.0)));
    assert_eq!(watched_here, 1);
    // Named as a person knows them.
    assert!(up.runner.is_offline());
    assert!(!house.watched(&first));
    assert_eq!(house.spot(&first), Some(600.0));
    assert!(!down.screen.paused());
}

#[test]
fn adding_what_was_watched_leaves_homes_spot_and_leader_alone() {
    let house = house();
    let (up, down, first, second) = both_moved(&house);
    assert!(up.reloads(|r| r.bring_home(Bring::AddWatched)).ok());
    assert!(house.watched(&first));
    assert_eq!(house.spot(&second), None);
    assert_eq!(down.home.look().unwrap().leader.as_deref(), Some("downstairs"));
    assert_eq!(down.home.look().unwrap().place.unwrap().position, 600.0);
    assert!(!up.runner.is_offline());
    assert!(matches!(up.home.standing(), Standing::Following { .. }));
}

#[test]
fn using_this_spot_moves_home_to_it() {
    let house = house();
    let (up, down, first, second) = both_moved(&house);
    assert!(up.reloads(|r| r.bring_home(Bring::UseThisSpot)).ok());
    // Downstairs hands its spot over late: this one still stands.
    down.hears();
    assert!(down.screen.paused());
    let place = up.home.look().unwrap().place.unwrap();
    assert_eq!((place.episode_id, place.position), (second.clone(), 40.0));
    assert!(house.watched(&first));
    assert_eq!(house.spot(&second), Some(40.0));
    assert_eq!((up.episode(), up.time()), (Some(second), 40.0));
    assert_eq!(up.home.standing(), Standing::Leading);
}

#[test]
fn discarding_lets_it_go() {
    let house = house();
    let (up, _down, first, second) = both_moved(&house);
    assert!(up.reloads(|r| r.bring_home(Bring::Discard)).ok());
    assert!(!house.watched(&first));
    assert_eq!(house.spot(&second), None);
    assert!(!up.runner.is_offline());
    assert_eq!(up.runner.check_home(), CheckHome::NothingWaiting);
}

#[test]
fn a_failed_check_home_keeps_everything_here() {
    let house = house();
    let (up, _down, first, _) = both_moved(&house);
    up.link.store(false, Ordering::SeqCst);
    assert!(matches!(up.runner.check_home(), CheckHome::Failed { .. }));
    assert!(!up.runner.bring_home(Bring::AddWatched).ok());
    assert!(!up.runner.bring_home(Bring::Discard).ok());
    assert!(up.runner.is_offline());
    up.link.store(true, Ordering::SeqCst);
    assert!(up.reloads(|r| r.bring_home(Bring::AddWatched)).ok());
    assert!(house.watched(&first));
}

/// Upstairs finishes an episode while cut off, and is closed before it is back.
fn closed_while_cut_off(house: &House) -> String {
    let up = house.pc("upstairs", "evening");
    up.runner.play();
    up.play_to(100.0);
    up.runner.beat();
    up.runner.check_database();
    let first = up.episode().unwrap();
    up.unplug();
    up.runner.on_natural_end();
    up.close();
    first
}

#[test]
fn closed_while_cut_off_it_sends_on_the_next_run_if_home_hasnt_moved() {
    let house = house();
    let first = closed_while_cut_off(&house);
    let up = house.pc("upstairs", "evening");
    assert!(!up.runner.is_apart());
    assert_eq!(up.pending.count(), 0);
    assert!(house.watched(&first));
}

#[test]
fn closed_while_cut_off_it_waits_for_a_choice_if_home_has_moved() {
    let house = house();
    let first = closed_while_cut_off(&house);
    let down = house.pc("downstairs", "evening");
    down.home.take_over();
    down.reloads(|r| r.reload_round());
    down.play_to(300.0);
    down.runner.beat();
    // Opened twice, so the wait outlives a restart too.
    house.pc("upstairs", "evening").close();
    let up = house.pc("upstairs", "evening");
    up.runner.check_database();
    assert!(up.runner.is_apart());
    assert_eq!(up.pending.count(), 1);
    assert!(!house.watched(&first));
    assert!(matches!(up.runner.check_home(), CheckHome::MovedOn { .. }));
    assert!(up.reloads(|r| r.bring_home(Bring::AddWatched)).ok());
    assert!(house.watched(&first));
    assert_eq!(up.pending.count(), 0);
}

#[test]
fn what_waited_before_going_offline_comes_home_with_the_rest() {
    let house = house();
    let first = closed_while_cut_off(&house);
    let up = house.pc_on("upstairs", "evening", false);
    up.reloads(|r| r.go_offline(true));
    assert_ne!(up.episode(), Some(first.clone()));
    assert_eq!(up.pending.count(), 0);
    up.link.store(true, Ordering::SeqCst);
    assert_eq!(up.reloads(|r| r.check_home()), CheckHome::Added);
    assert!(house.watched(&first));
}

#[test]
fn going_offline_while_connected_gives_up_the_lead_and_comes_back() {
    let house = house();
    let up = house.pc("upstairs", "evening");
    up.runner.play();
    up.play_to(200.0);
    up.runner.check_database();
    let first = up.episode().unwrap();
    assert!(up.reloads(|r| r.go_offline(true)).ok());
    assert_eq!((up.episode(), up.time()), (Some(first.clone()), 200.0));
    assert_eq!(up.home.look().unwrap().leader, None);
    assert_eq!(house.spot(&first), Some(200.0));

    // Connected throughout, and still nothing goes home until asked.
    up.play_to(450.0);
    up.runner.save_resume();
    up.runner.check_database();
    assert_eq!(house.spot(&first), Some(200.0));
    // The library's own business waits for home.
    assert!(!up.runner.defer().ok());

    assert_eq!(up.reloads(|r| r.check_home()), CheckHome::Added);
    assert_eq!(house.spot(&first), Some(450.0));
    assert_eq!(up.time(), 450.0);
}

#[test]
fn a_pc_hears_of_a_take_over_by_itself_and_stops() {
    let house = house();
    let up = house.pc("upstairs", "evening");
    let follower = up.runner.clone();
    std::thread::spawn(move || follower.follow_home());
    up.runner.play();
    up.play_to(300.0);
    up.runner.beat();
    let down = house.pc("downstairs", "evening");
    up.play_to(312.0);
    assert!(down.runner.take_over().ok());
    up.until("upstairs stops", |p| p.screen.paused());
    down.until("downstairs plays on", |p| !p.screen.paused() && p.time() == 312.0);
    assert_eq!(up.runner.lead_status()["device"], "downstairs");
}

#[test]
fn taking_the_lead_takes_the_leaders_playlist_too() {
    for paused in [false, true] {
        let house = house();
        let up = house.pc("upstairs", "morning");
        up.runner.play();
        up.play_to(300.0);
        up.runner.beat();
        let first = up.episode();
        // Chose another playlist once, and never this one.
        let down = house.pc("downstairs", "evening");
        assert_eq!(down.episode(), first);
        if paused {
            up.runner.pause();
            assert!(down.runner.play().ok());
        } else {
            up.play_to(312.0);
            assert!(down.runner.take_over().ok());
        }
        down.until("downstairs plays on", |p| !p.screen.paused() && p.time() >= 300.0);
        assert_eq!(down.episode(), first, "paused: {paused}");
        // And it stays there: a later look at the library doesn't go by the old choice.
        down.reloads(|r| r.reload_round());
        assert_eq!(down.episode(), first, "paused: {paused}");
        assert_eq!(down.runner.playlist().as_deref(), Some("morning"));
        // Another can still be chosen there.
        down.reloads(|r| r.select_playlist("evening"));
        assert_eq!(down.runner.playlist().as_deref(), Some("evening"));
    }
}

#[test]
fn a_pause_while_an_episode_loads_holds() {
    let house = house();
    let up = house.pc("upstairs", "evening");
    up.runner.play();
    up.play_to(300.0);
    up.runner.beat();
    let down = house.pc("downstairs", "evening");
    up.play_to(312.0);
    up.runner.beat();
    down.reloads(|r| {
        assert!(r.take_over().ok());
        r.pause()
    });
    down.until("the episode is in", |p| p.time() == 312.0);
    assert!(down.screen.paused());
}
