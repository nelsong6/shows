//! shows-desktop — the Windows shell. Wires shows-core's NAS-backed engine to
//! a single DirectComposition window: libmpv video under a transparent WebView2
//! overlay (the React UI), with a localhost control server.
//!
//! Threading: the compositor + WebView2 + message loop run on the main thread;
//! the runner, control server, and mpv event pump run on background threads.
// Release: GUI subsystem — no console window flashes on launch. Debug keeps
// the console subsystem so `cargo run` prints logs interactively.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![allow(dead_code)]
#![allow(unsafe_op_in_unsafe_fn)]

#[cfg_attr(not(windows), path = "linux/audio_monitor.rs")]
mod audio_monitor;
#[cfg_attr(not(windows), path = "linux/window.rs")]
mod compositor;
#[cfg(windows)]
mod gl;
mod follow;
mod info;
#[cfg(not(windows))]
#[path = "linux/locks.rs"]
mod locks;
mod logging;
mod mpv;
mod player;
#[cfg_attr(not(windows), path = "linux/update.rs")]
mod update;
mod webserver;

use std::sync::{Arc, mpsc::sync_channel};
use std::time::{Duration, Instant};

use shows_core::away::Kept;
use shows_core::home::Home;
use shows_core::inbox::Inbox;
use shows_core::leaves::LeaveLog;
use shows_core::pending::PendingWatches;
use shows_core::playlist::PlaylistChoice;
use shows_core::replica::Replica;
use shows_core::runner::{Callbacks, PlayerOps, Runner, StopFlag, Watching};
use shows_core::service::{Service, Token};
use shows_core::sign_in::SignIn;
use webserver::{
    StatusCopying, StatusFileSync, StatusFileSyncProblem, StatusPatch, StatusPhase,
    StatusRemovedShow, StatusRoundEntry, StatusWaiting,
};

use compositor::Compositor;
use player::Player;
use webserver::ControlServer;

fn start_status_waker(
    server: Arc<ControlServer>,
    min_interval: Duration,
) -> Arc<dyn Fn() + Send + Sync> {
    let (tx, rx) = sync_channel::<()>(1);
    std::thread::Builder::new()
        .name("status-waker".into())
        .spawn(move || {
            let mut last_emit = Instant::now() - min_interval;
            while rx.recv().is_ok() {
                let elapsed = last_emit.elapsed();
                if elapsed < min_interval {
                    std::thread::sleep(min_interval - elapsed);
                }
                while rx.try_recv().is_ok() {}
                server.notify();
                last_emit = Instant::now();
            }
        })
        .expect("spawn status waker");

    Arc::new(move || {
        let _ = tx.try_send(());
    })
}
fn to_err(e: String) -> Box<dyn std::error::Error> {
    e.into()
}

/// `%APPDATA%\shows`, or `~/.local/share/shows`.
fn data_dir() -> std::path::PathBuf {
    let dir = if cfg!(windows) {
        let base = std::env::var("APPDATA").unwrap_or_else(|_| ".".into());
        std::path::Path::new(&base).join("shows")
    } else {
        let home = std::env::var_os("HOME").unwrap_or_default();
        std::path::Path::new(&home).join(".local/share/shows")
    };
    let _ = std::fs::create_dir_all(&dir);
    dir
}

#[cfg(windows)]
/// `%LOCALAPPDATA%\shows\WebView2`: the overlay's browser data, machine-local and
/// outside the release folder, which a Program Files install can't write.
fn webview2_data_dir() -> std::path::PathBuf {
    let base = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into());
    std::path::Path::new(&base).join("shows").join("WebView2")
}

/// Have the runner hear how each load goes.
fn connect_player(player: &Arc<Player>, runner: &Arc<Runner>) {
    let r = runner.clone();
    player.set_on_natural_end(Box::new(move || r.on_natural_end()));
    let r = runner.clone();
    player.set_on_load(Box::new(move |pos, path, hook| r.on_load(pos, &path, hook)));
    let r = runner.clone();
    player.set_on_load_dropped(Box::new(move |load| r.on_load_dropped(load)));
    let r = runner.clone();
    player.set_on_buffer(Box::new(move |ahead, full, starving| {
        r.on_buffer(ahead, full, starving)
    }));
    let r = runner.clone();
    player.set_on_file_error(Box::new(move |pos, at, why| {
        r.on_playback_error(pos, at, why)
    }));
}

/// Show the episode that won't open on every screen, until playback leaves it.
fn say_unopened(server: Arc<ControlServer>) -> shows_core::runner::OnUnopened {
    Box::new(move |episode| server.push_status(StatusPatch::unopened(episode)))
}

/// The watching cache: `SHOWS_LOCAL_WATCHING_DIR`, or `d:\downloads\Watching`, or
/// `~/.cache/shows/Watching`. The runner deletes what it doesn't know in it, so
/// without a home folder there is none rather than one somewhere else.
fn watching_dir() -> std::result::Result<std::path::PathBuf, Box<dyn std::error::Error>> {
    if let Some(dir) = std::env::var_os("SHOWS_LOCAL_WATCHING_DIR") {
        return Ok(dir.into());
    }
    if cfg!(windows) {
        return Ok(r"d:\downloads\Watching".into());
    }
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .ok_or("HOME isn't set, so there is nowhere to keep copied episodes")?;
    Ok(std::path::Path::new(&home).join(".cache/shows/Watching"))
}

/// `%APPDATA%\shows\shows.log`.
fn log_path() -> std::path::PathBuf {
    data_dir().join("shows.log")
}

/// One log line for a panic: its message, source location and thread.
fn panic_record(thread: Option<&str>, info: &std::panic::PanicHookInfo<'_>) -> String {
    format!("panic on thread {}: {info}", thread.unwrap_or("<unnamed>"))
}

/// Send every panic to the log. Release has no console, so the default hook's
/// stderr output is lost, and a panic on a control or runner thread leaves the
/// process running.
fn log_panics() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log::error!("{}", panic_record(std::thread::current().name(), info));
        default_hook(info);
    }));
}

/// Publishes the database's status when it changes. Given no revision, it
/// keeps the last one known.
fn database_publisher(
    server: Arc<ControlServer>,
    replica: Arc<Replica>,
    pending: Arc<PendingWatches>,
    leaves: Arc<LeaveLog>,
    inbox: Arc<Inbox>,
    path: String,
) -> Arc<dyn Fn(Option<i64>) + Send + Sync> {
    let last = std::sync::Mutex::new((0, serde_json::Value::Null));
    // The revision the playlist list was last read at: any library edit can
    // add or empty a playlist, and every edit moves the revision.
    let listed = std::sync::Mutex::new(None);
    Arc::new(move |revision| {
        if let Some(revision) = revision {
            let mut listed = listed.lock().unwrap();
            if *listed != Some(revision) {
                match replica.playlists() {
                    Ok(names) => {
                        server.push_status(StatusPatch::playlists(names));
                        *listed = Some(revision);
                    }
                    Err(e) => log::warn!("playlists could not be listed: {e}"),
                }
            }
        }
        let mut last = last.lock().unwrap();
        let known = revision.unwrap_or(last.0);
        let next = serde_json::json!({
            "database": {
                "path": path,
                "authoritative": true,
                "revision": known,
                "reachable": replica.is_reachable(),
                "error": replica.failure(),
                "pending_watches": pending.count(),
                "pending_leaves": leaves.count(),
                "inbox": inbox_status(&inbox),
            }
        });
        if next != last.1 {
            *last = (known, next.clone());
            server.push_raw(next);
        }
    })
}

/// `database.inbox` on the status feed.
fn inbox_status(inbox: &Inbox) -> serde_json::Value {
    let status = inbox.status();
    serde_json::json!({
        "path": inbox.dir().to_string_lossy(),
        "waiting": status.waiting,
        "last_applied_at": status.last_applied_at,
        "last_error": status.last_error,
    })
}

fn main() -> std::process::ExitCode {
    #[cfg(not(windows))]
    if let Err(e) = locks::install() {
        eprintln!("shows: {e}");
        return std::process::ExitCode::FAILURE;
    }

    // Logging: the estate's log line (logging.rs). Dev → stderr, so `cargo run`
    // shows it live; release → `%APPDATA%\shows\shows.log`, which log-ship
    // sends to the NAS. Release has no console, so stderr would be dropped.
    if cfg!(debug_assertions) {
        logging::Log::stderr().install();
    } else {
        logging::Log::file(log_path()).install();
    }
    log_panics();
    // An error that ends the program is logged, since a release has no console, and
    // written as its sentence to the error output, which a caller such as the update
    // (update.rs) reads. A caller that stopped reading makes that write fail, which
    // changes nothing.
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            log::error!("shows-desktop exited: {e}");
            use std::io::Write;
            let _ = writeln!(std::io::stderr(), "{e}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run() -> std::result::Result<(), Box<dyn std::error::Error>> {
    // `shows-desktop mark-watched <episode id>...` marks episodes watched without
    // opening the player (SES-293: episodes watched on the phone). It runs before the
    // single-instance guard, since the player may be open on this computer. Output
    // reaches a caller that captures it; release has no console of its own.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("mark-watched") {
        return mark_watched(&args[1..]);
    }
    // `shows-desktop update <current>`: at-update's hand-off (update.rs). It closes the
    // running player, so it runs before the guard.
    if args.first().map(String::as_str) == Some("update") {
        return update::run(&args[1..]);
    }

    // Single-instance guard. A second local copy would race the player + control
    // server and silently drop watch updates; refuse and focus the running one.
    // (Kernel cleans up the mutex on process exit; no CloseHandle needed.)
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
        use windows::Win32::System::Threading::CreateMutexW;
        use windows::Win32::UI::WindowsAndMessaging::{
            FindWindowW, SW_RESTORE, SetForegroundWindow, ShowWindow,
        };
        use windows::core::w;
        let _singleton =
            unsafe { CreateMutexW(None, false, w!("Local\\shows-desktop-singleton"))? };
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            log::warn!("another shows-desktop is already running — focusing it and exiting");
            if let Ok(existing) = unsafe { FindWindowW(w!("shows-desktop"), None) } {
                unsafe {
                    let _ = ShowWindow(existing, SW_RESTORE);
                    let _ = SetForegroundWindow(existing);
                }
            }
            return Ok(());
        }
    }

    // Elsewhere a locked file is the guard; the system drops the lock at exit.
    #[cfg(not(windows))]
    let guard = std::fs::File::create(data_dir().join("running.lock"))?;
    #[cfg(not(windows))]
    if guard.try_lock().is_err() {
        log::warn!("another shows-desktop is already running; exiting");
        return Ok(());
    }

    let choice = Arc::new(PlaylistChoice::open(data_dir().join("playlist.txt")));
    // The Shows service holds the one library and says who leads; nothing here opens
    // the database. The path still names this computer's waiting lists.
    let shared_db_path = shared_db_path();
    let service = shows_service();
    log::info!("the library is at {}", service.address());
    let home = Arc::new(Home::new(service.clone()));
    let followed_home = home.clone();
    let replica = Arc::new(Replica::remote(service.clone()));
    let pending = Arc::new(PendingWatches::for_database(&data_dir(), &shared_db_path));
    let leaves = Arc::new(LeaveLog::for_database(
        &data_dir(),
        &shared_db_path,
        computer_name(),
    ));
    let inbox = Arc::new(Inbox::new(phone_inbox_dir(&shared_db_path)));
    log::info!("applying the phone's inbox at {}", inbox.dir().display());

    // Releases embed the overlay. Debug builds use the tracked Vite server.
    let server = ControlServer::new(replica.clone(), choice.clone());
    let publish_database = database_publisher(
        server.clone(),
        replica.clone(),
        pending.clone(),
        leaves.clone(),
        inbox.clone(),
        service.address().to_string(),
    );
    publish_database(replica.revision().ok());
    let port = server.start();
    let development_url = std::env::var("SHOWS_DEV_URL").ok();
    let overlay_url =
        shows_control::overlay_url(port, development_url.as_deref(), cfg!(debug_assertions))
            .map_err(to_err)?;
    log::info!("control server on {overlay_url}");

    // mpv + player + compositor. The render context (created in the compositor)
    // must exist before the runner loads a file, or video comes up blank.
    let api = mpv::Api::load().map_err(to_err)?;
    let handle = Arc::new(mpv::Handle::create(api.clone()).map_err(to_err)?);
    let player = Player::new(handle.clone());
    if let Ok(Some(vol)) = replica.get_volume() {
        player.set_volume(vol);
    }
    let compositor = Compositor::create(handle.clone(), &overlay_url)?;
    let _audio_monitor = audio_monitor::AudioMonitor::start(Arc::downgrade(&player))?;
    log::info!("compositor + render context ready");
    // Window and overlay are up: an update that closed this player sees it open again.
    update::player_opened();

    // Test hook: play a file directly to verify the GPU video path (the runner
    // drives real playback; this just exercises mpv -> GL -> DComp).
    if let Ok(v) = std::env::var("SHOWS_TEST_VIDEO")
        && !v.is_empty()
    {
        log::info!("SHOWS_TEST_VIDEO: {v}");
        player.load_round(&[v.as_str()], 0);
    }

    // Runner pushes phase/round/advance into the control server's status.
    let stop = StopFlag::new();
    let cb = {
        let (
            s_round,
            s_adv,
            s_drn,
            s_err,
            s_file_sync,
            s_status,
            s_playlist,
            s_watched,
            s_unopened,
        ) = (
            server.clone(),
            server.clone(),
            server.clone(),
            server.clone(),
            server.clone(),
            server.clone(),
            server.clone(),
            server.clone(),
            server.clone(),
        );
        let on_database = publish_database.clone();
        Callbacks {
            on_round: Some(Box::new(move |round, pos| {
                let entries: Vec<_> = round
                    .iter()
                    .map(|e| StatusRoundEntry {
                        show_id: e.show_id.clone(),
                        show_name: e.show_name.clone(),
                        episode_id: e.episode_id.clone(),
                        playlist: e.playlist.clone(),
                        order_value: e.order_value,
                        absolute_path: e.absolute_path.clone(),
                    })
                    .collect();
                let round_id = round
                    .iter()
                    .map(|e| e.position)
                    .min()
                    .expect("round is not empty")
                    + 1;
                s_round.push_status(StatusPatch::playing(entries, pos, round_id));
            })),
            on_advance: Some(Box::new(move |res| {
                let removed: Vec<_> = res
                    .removed_shows
                    .iter()
                    .map(|r| StatusRemovedShow {
                        id: r.id.clone(),
                        name: r.name.clone(),
                        date_added: r.date_added.clone(),
                        last_played_at: r.last_played_at.clone(),
                    })
                    .collect();
                s_adv.push_status(StatusPatch::advance(removed, res.advanced_count));
            })),
            on_drained: Some(Box::new(move || {
                s_drn.push_status(StatusPatch::drained());
            })),
            on_error: Some(Box::new(move |e| {
                s_err.push_status(StatusPatch::phase(StatusPhase::Error, e));
            })),
            on_unopened: Some(say_unopened(s_unopened)),
            on_cache: Some(Box::new(move |cache| {
                let report = &cache.sync;
                let problems: Vec<_> = report
                    .problems
                    .iter()
                    .map(|p| StatusFileSyncProblem {
                        episode_id: p.episode_id.clone(),
                        show_name: p.show_name.clone(),
                        source_path: p.source_path.clone(),
                        local_path: p.local_path.clone(),
                        reason: p.reason.clone(),
                    })
                    .collect();
                s_file_sync.push_status(StatusPatch::file_sync(StatusFileSync {
                    copied: report.copied,
                    cached: report.cached,
                    missing: report.missing,
                    gone: report.gone,
                    failed: report.failed,
                    summary: report.summary(),
                    incomplete: report.incomplete(),
                    problems,
                    ready: cache.ready.clone(),
                }));
                s_file_sync.push_status(StatusPatch::file_copy(
                    cache.copying.as_ref().map(|c| StatusCopying {
                        episode_id: c.episode_id.clone(),
                        show_name: c.show_name.clone(),
                        copied_bytes: c.copied,
                        total_bytes: c.total,
                        bytes_per_sec: c.bytes_per_sec,
                    }),
                    cache.waiting.as_ref().map(|w| StatusWaiting {
                        episode_id: w.episode_id.clone(),
                        show_name: w.show_name.clone(),
                        problem: w.problem.clone(),
                    }),
                ));
            })),
            on_status: Some(Box::new(move |phase, message| {
                let phase = match phase {
                    "syncing" => StatusPhase::Syncing,
                    "fetching" => StatusPhase::Fetching,
                    _ => StatusPhase::Fetching,
                };
                s_status.push_status(StatusPatch::phase(phase, message));
            })),
            on_database: Some(Box::new(move || on_database(None))),
            on_playlist: Some(Box::new(move |name| {
                s_playlist.push_status(StatusPatch::playlist(name));
            })),
            on_watched: Some(Box::new(move |watched| {
                s_watched.push_status(StatusPatch::round_watched(watched));
            })),
        }
    };
    let runner = Arc::new(
        Runner::new(
            replica.clone(),
            pending.clone(),
            leaves,
            player.clone() as Arc<dyn PlayerOps>,
            choice,
            stop.clone(),
            Watching::new(watching_dir()?, data_dir().join("downloads.jsonl")),
            cb,
        )
        .with_inbox(inbox)
        .with_home(home, Kept::open(data_dir())),
    );

    server.set_player(player.clone());
    server.set_runner(runner.clone());
    server.set_on_fullscreen(compositor.fullscreen_callback());
    server.set_on_preview(compositor.preview_callback());
    server.set_on_stay_on_top(compositor.stay_on_top_callback());
    server.set_on_window_action(compositor.window_action_callback());

    let s_clone = server.clone();
    compositor.set_status_callback(Box::new(move |updates| {
        s_clone.push_raw(updates);
    }));

    // Push initial window states
    server.push_status(StatusPatch::window_state(
        compositor.maximized(),
        false,
        false,
    ));

    // Hearing here what another device plays, with a player of its own.
    {
        let follow = Arc::new(follow::FollowSound::new(
            api,
            followed_home,
            replica.clone(),
            follow::reach(Arc::new(move || {
                service.token()?.ok_or("this PC has no sign-in".to_string())
            })),
            data_dir().join("follow.json"),
        ));
        let s = server.clone();
        follow.set_on_change(Box::new(move || s.notify()));
        server.set_follow(follow);
    }

    // Player events (mpv's thread) -> runner.
    connect_player(&player, &runner);
    {
        let r = runner.clone();
        let p = player.clone();
        let c = compositor;
        let auto_fit_needed =
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(!c.has_saved()));
        player.set_on_file_loaded(Box::new(move |pos| {
            r.on_file_loaded(pos);
            if auto_fit_needed.swap(false, std::sync::atomic::Ordering::Relaxed)
                && let Some((vw, vh)) = p.video_dimensions()
            {
                log::info!("Auto-fitting window to video resolution: {vw}x{vh}");
                c.auto_fit(vw, vh);
            }
        }));
    }
    {
        let (r, s) = (runner.clone(), server.clone());
        player.set_on_pos(Box::new(move |i| {
            r.set_pos(i);
            s.push_status(StatusPatch::round_pos(i));
        }));
    }
    {
        let wake_status = start_status_waker(server.clone(), Duration::from_millis(100));
        player.set_on_playback_change(Box::new(move || wake_status()));
    }

    // Hears at once of every change at home, a take-over above all.
    {
        let r = runner.clone();
        std::thread::Builder::new()
            .name("home-follower".into())
            .spawn(move || r.follow_home())
            .expect("spawn home follower");
    }
    // Notices the service going away and coming back, and sends what waited
    // meanwhile. Each look also applies the phone's inbox.
    {
        let (r, watcher_stop, s) = (runner.clone(), stop.clone(), server.clone());
        let mut lead = serde_json::Value::Null;
        std::thread::Builder::new()
            .name("database-revision-watcher".into())
            .spawn(move || {
                while !watcher_stop.wait_timeout(Duration::from_secs(2)) {
                    publish_database(r.check_database());
                    let now = r.lead_status();
                    if now != lead {
                        lead = now;
                        s.notify();
                    }
                }
            })
            .expect("spawn database revision watcher");
    }

    // Round-robin runner.
    {
        let r = runner.clone();
        std::thread::Builder::new()
            .name("runner".into())
            .spawn(move || r.run())
            .expect("spawn runner");
    }
    // Tells home the position every few seconds, which also keeps the lead.
    {
        let (r, st) = (runner.clone(), stop.clone());
        std::thread::Builder::new()
            .name("resume-saver".into())
            .spawn(move || {
                while !st.wait_timeout(Duration::from_secs(5)) {
                    r.save_resume();
                }
            })
            .expect("spawn resume-saver");
    }

    // On window close: send the resume point and the leave home, give up the
    // lead, then stop.
    {
        let (r, st) = (runner.clone(), stop.clone());
        compositor.set_quit(Box::new(move || {
            r.close();
            st.set();
        }));
    }

    compositor.run(); // message loop — blocks until the window closes
    Ok(())
}

/// This computer's name, as the leaves it records carry it.
fn computer_name() -> String {
    if cfg!(windows) {
        std::env::var("COMPUTERNAME").unwrap_or_default()
    } else {
        std::fs::read_to_string("/etc/hostname")
            .unwrap_or_default()
            .trim()
            .to_uppercase()
    }
}

/// The PC's own sign-in to OpenBao.
fn sign_in() -> SignIn {
    let home = std::env::var_os("HOME").unwrap_or_default();
    SignIn::new(&computer_name(), std::path::PathBuf::from(home).join(".config/openbao"))
}

/// The Shows service, or the one `SHOWS_SERVICE` names. One on this computer is a
/// test's, which takes a device's word for its name.
fn shows_service() -> Arc<Service> {
    let address = std::env::var("SHOWS_SERVICE")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "https://shows.home.romaine.life".into());
    let token: Token = if address.starts_with("http://127.0.0.1:") {
        let name = std::env::var("SHOWS_DEVICE").unwrap_or_else(|_| computer_name().to_lowercase());
        Box::new(move || Ok(Some(name.clone())))
    } else {
        sign_in().into_token()
    };
    Arc::new(Service::new(&address, token))
}

/// Where the library was before the service held it, or `SHOWS_SHARED_DB`'s.
fn shared_db_path() -> String {
    std::env::var("SHOWS_SHARED_DB")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            shows_core::nas::local("S:\\shows.db")
                .to_string_lossy()
                .into_owned()
        })
}

/// Where the phone's sends land: `shows-phone\inbox` beside the shared
/// database, or `SHOWS_PHONE_INBOX`. See "Inbox" in round-and-advance.md.
fn phone_inbox_dir(shared_db_path: &str) -> std::path::PathBuf {
    if let Some(dir) = std::env::var_os("SHOWS_PHONE_INBOX").filter(|s| !s.is_empty()) {
        return dir.into();
    }
    let database = std::path::Path::new(shared_db_path);
    database
        .parent()
        .unwrap_or(std::path::Path::new("."))
        .join("shows-phone")
        .join("inbox")
}

/// Marks the given episodes watched through the player's own advance (I2, I3) and
/// says what it did. Fails, with a non-zero exit, when an ID matches no episode or
/// the service can't be reached; IDs that matched are marked either way.
fn mark_watched(ids: &[String]) -> std::result::Result<(), Box<dyn std::error::Error>> {
    if ids.is_empty() {
        return Err("usage: shows-desktop mark-watched <episode id>...".into());
    }
    let service = shows_service();
    let path = service.address().to_string();
    let replica = Replica::remote(service);
    let (marked, unknown) = replica.advance_episodes(ids)?;
    log::info!(
        "mark-watched: {marked} newly watched of {} asked, unknown {unknown:?}, database {path}",
        ids.len()
    );
    let already = ids.len() - unknown.len() - marked;
    println!("{marked} newly marked watched, {already} already watched");
    if !unknown.is_empty() {
        return Err(format!("no episode has these IDs: {}", unknown.join(", ")).into());
    }
    Ok(())
}

#[cfg(test)]
mod panic_log_tests {
    use super::panic_record;
    use std::sync::{Arc, Mutex};

    #[test]
    fn panic_record_names_the_message_location_and_thread() {
        let recorded = Arc::new(Mutex::new(None));
        let sink = recorded.clone();
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let record = panic_record(std::thread::current().name(), info);
            if record.contains("database write failed") {
                *sink.lock().unwrap() = Some(record);
            }
        }));
        let outcome = std::thread::Builder::new()
            .name("panic-log-test".into())
            .spawn(|| panic!("database write failed"))
            .unwrap()
            .join();
        std::panic::set_hook(previous);

        assert!(outcome.is_err());
        let record = recorded.lock().unwrap().take().expect("hook ran");
        assert!(record.contains("panic-log-test"), "{record}");
        assert!(record.contains("database write failed"), "{record}");
        assert!(record.contains("main.rs"), "{record}");
    }
}
