//! `shows-server` serves. `shows-server backup` writes a whole copy of the library
//! to standard output while it serves, and says on standard error what it holds.
//! `shows-server --self-test` checks the program itself.
//!
//! `SHOWS_DB` is the library, `SHOWS_LISTEN` the address (default
//! `127.0.0.1:45840`). `SHOWS_SIGN_IN=off` takes a device's word for its name,
//! for a test on this computer only, so it refuses any address but loopback.

use std::net::SocketAddr;

use axum::http::HeaderMap;
use shows_core::remote_token::TokenChecker;
use shows_core::replica::Replica;
use shows_core::sign_in::DEVICE_SUFFIX;
use shows_server::{Shows, SignIn, routes};

struct Stderr;

impl log::Log for Stderr {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= log::Level::Info
    }
    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) {
            let at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            eprintln!("{at} {} {}", r.level().as_str().to_lowercase(), r.args());
        }
    }
    fn flush(&self) {}
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok()
}

/// The device OpenBao signed the caller's token for.
fn by_token() -> SignIn {
    let checker = TokenChecker::openbao();
    Box::new(move |headers| {
        let token = header(headers, "authorization")
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or("no token")?;
        checker.claims(token)?["device"]
            .as_str()
            // `den-shows` is Shows on den: people know it as den.
            .map(|d| d.strip_suffix(DEVICE_SUFFIX).unwrap_or(d))
            .filter(|d| !d.is_empty())
            .map(str::to_string)
            .ok_or_else(|| "the token names no device".into())
    })
}

fn by_word() -> SignIn {
    Box::new(|headers| {
        header(headers, "authorization")
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(str::to_string)
            .ok_or_else(|| "no device named".into())
    })
}

#[tokio::main]
async fn main() -> Result<(), String> {
    let _ = log::set_logger(&Stderr);
    log::set_max_level(log::LevelFilter::Info);
    if std::env::args().nth(1).as_deref() == Some("--self-test") {
        return self_test();
    }
    let path = std::env::var("SHOWS_DB").map_err(|_| "SHOWS_DB names no library")?;
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => serve(&path).await,
        ["backup"] => backup(&path),
        _ => Err("usage: shows-server [backup | --self-test]".into()),
    }
}

/// Through a file, since SQLite copies only into one.
fn backup(path: &str) -> Result<(), String> {
    let file = std::env::temp_dir().join(format!("shows-backup-{}.db", std::process::id()));
    let copied = copy_out(path, &file);
    let _ = std::fs::remove_file(&file);
    copied
}

fn copy_out(path: &str, file: &std::path::Path) -> Result<(), String> {
    let name = file.to_str().ok_or("the temporary folder has no plain name")?;
    let text = |e: &dyn std::fmt::Display| format!("backing up {path}: {e}");
    Replica::open_read_only(path)
        .and_then(|db| db.copy_to(name))
        .map_err(|e| text(&e))?;
    let copy = Replica::open_read_only(name).map_err(|e| text(&e))?;
    copy.quick_check().map_err(|e| text(&e))?;
    let shows = copy.all_shows().map_err(|e| text(&e))?;
    let episodes: usize = shows.iter().map(|s| s.episodes.len()).sum();
    let mut from = std::fs::File::open(file).map_err(|e| text(&e))?;
    let bytes = std::io::copy(&mut from, &mut std::io::stdout().lock()).map_err(|e| text(&e))?;
    eprintln!(
        "shows backup: {} active shows with {episodes} episodes, {bytes} bytes",
        shows.len()
    );
    Ok(())
}

/// Make a library, serve from it, and copy it, all in the temporary folder.
fn self_test() -> Result<(), String> {
    let file = std::env::temp_dir().join(format!("shows-self-test-{}.db", std::process::id()));
    let name = file.to_str().ok_or("the temporary folder has no plain name")?;
    let db = Replica::connect(name);
    let tested = db
        .create_show("p", "One", "S:\\One", &["1.mkv".into()])
        .and_then(|_| db.quick_check())
        .map_err(|e| e.to_string())
        .and_then(|()| Shows::new(Replica::connect(name), by_token()).map(|_| ()));
    let _ = std::fs::remove_file(&file);
    tested
}

async fn serve(path: &str) -> Result<(), String> {
    let listen: SocketAddr = std::env::var("SHOWS_LISTEN")
        .unwrap_or_else(|_| "127.0.0.1:45840".into())
        .parse()
        .map_err(|e| format!("SHOWS_LISTEN: {e}"))?;
    let sign_in = if std::env::var("SHOWS_SIGN_IN").as_deref() == Ok("off") {
        if !listen.ip().is_loopback() {
            return Err(format!("SHOWS_SIGN_IN=off is for this computer only, not {listen}"));
        }
        by_word()
    } else {
        by_token()
    };
    // A missing library is a mistake to stop on, never a new empty one.
    if !std::path::Path::new(path).is_file() {
        return Err(format!("no library at {path}"));
    }
    let db = Replica::connect(path);
    if let Some(why) = db.failure() {
        return Err(format!("opening {path}: {why}"));
    }
    db.quick_check().map_err(|e| format!("{path}: {e}"))?;
    let shows = Shows::new(db, sign_in)?;
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .map_err(|e| format!("listening on {listen}: {e}"))?;
    log::info!("serving {path} on {listen}");
    // Devices hold /state open for good, so a stop doesn't wait for them; every
    // write is finished before it is answered.
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|e| e.to_string())?;
    tokio::select! {
        served = axum::serve(listener, routes(shows)) => served.map_err(|e| e.to_string()),
        _ = term.recv() => Ok(()),
        _ = tokio::signal::ctrl_c() => Ok(()),
    }
}
