//! The Shows service: the one place the library lives, and who leads.
//!
//! - `POST /call`: a library call ([`shows_core::calls`]).
//! - `POST /lead`: open, play, take over, report or close ([`shows_core::leader`]).
//! - `POST /now`: who leads and where. Sent what the device saw last, it answers
//!   when that has changed, or after a few seconds if it hasn't.
//! - `POST /marks`: what a device that keeps its own marks (the phone) watched, if
//!   home is still as that device left it, or as its person chose.
//! - `GET /library`: a whole copy of the library, for the phone's rounds away from home.
//! - `GET /health`, the program works, and `GET /ready`, the library can be read: the two with no sign-in.
//!
//! A place is written only for the current leader, whichever way it arrives, and
//! the check and the write happen in one turn at the library. That holds between two copies of
//! the service too, a release and the one before it ([`kept`]).

pub mod db;
pub mod kept;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Json, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use shows_core::calls::{self, PLACE_CALLS};
use shows_core::home::Now;
use shows_core::inbox::{self, Entry};
use shows_core::leader::{Answer, LEASE_MS, Leadership, Place, Reported};
use shows_core::replica::Replica;
use shows_core::service::Reply;
use tokio::sync::watch;

/// How long an answer to `/now` waits for a change: under the time a device
/// gives a request, so a lost connection is noticed about as fast.
const HOLD: Duration = Duration::from_secs(5);

/// No turn takes this long: each statement to Postgres ends after half a minute.
const STUCK: Duration = Duration::from_secs(180);

/// Names the device a request comes from, or says why it is refused.
pub type SignIn = Box<dyn Fn(&HeaderMap) -> Result<String, String> + Send + Sync>;

#[derive(Debug, Deserialize)]
struct Call {
    call: String,
    #[serde(default)]
    args: Value,
    #[serde(default)]
    term: u64,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "ask", rename_all = "snake_case")]
enum Lead {
    Open,
    Play,
    TakeOver,
    Report {
        term: u64,
        place: Option<Place>,
        playing: bool,
    },
    Close {
        term: u64,
    },
}

/// By what right marks are written.
#[derive(Debug, Deserialize)]
#[serde(tag = "by", rename_all = "snake_case")]
enum By {
    /// The device leads, under `term`.
    Term { term: u64 },
    /// "Check home": only if no place has changed since `version` and nobody else plays.
    Unmoved { version: u64 },
    /// Chosen once home had moved on: add what was watched, leave home's spot.
    AddWatched,
    /// Chosen likewise: add it, and move home to this device's spot.
    UseThisSpot,
}

#[derive(Debug, Deserialize)]
struct Marks {
    #[serde(flatten)]
    by: By,
    entries: Vec<Entry>,
    /// The round this device is in, where it isn't home's: episode, show, play order, state.
    #[serde(default)]
    round: Option<Vec<(String, String, i32, String)>>,
    #[serde(default)]
    place: Option<Place>,
}

/// What came of [`Marks`].
#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "marks", rename_all = "snake_case")]
pub enum Marked {
    Added { version: u64 },
    /// Nothing was written: home is at `now`.
    MovedOn { now: Now },
}

pub struct Shows {
    /// The library, and who leads. What a request does with them is one turn ([`Replica::turn`]).
    db: Replica,
    now: watch::Sender<Now>,
    sign_in: SignIn,
}

fn millis() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

impl Shows {
    pub fn new(db: Replica, sign_in: SignIn) -> Result<Arc<Shows>, String> {
        let started = || {
            let mut lead = db.leadership().map_err(|e| e.to_string())?;
            lead.service_started(millis());
            db.save_leadership(&lead).map_err(|e| e.to_string())
        };
        db.turn(started, |why| why)?;
        let shows = Arc::new(Shows {
            db,
            now: watch::Sender::new(Now::default()),
            sign_in,
        });
        shows.publish();
        Ok(shows)
    }

    fn lead(&self) -> Result<Leadership, String> {
        self.db.leadership().map_err(|e| e.to_string())
    }

    /// One request's work, or one look: all of it is kept, or nothing.
    fn turn<T>(&self, work: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        self.db.turn(work, |why| why)
    }

    /// What devices are told of `lead`.
    fn seen(&self, lead: &Leadership) -> Result<Now, String> {
        let live = lead.leader().filter(|l| millis() - l.seen_at <= LEASE_MS);
        Ok(Now {
            leader: live.map(|l| l.device.clone()),
            term: lead.term(),
            playing: live.is_some_and(|l| l.playing),
            place: lead.place().cloned(),
            version: lead.version(),
            revision: self.db.revision().map_err(|e| e.to_string())?,
        })
    }

    /// Tell every device, if anything it can see has changed. While the library can't be read they keep
    /// what they were told.
    fn publish(&self) {
        let Ok(now) = self.turn(|| self.seen(&self.lead()?)) else {
            return;
        };
        self.now.send_if_modified(|seen| {
            let changed = *seen != now;
            *seen = now;
            changed
        });
    }

    fn call(&self, device: &str, call: Call) -> Result<Value, String> {
        if !PLACE_CALLS.contains(&call.call.as_str()) {
            return calls::answer(&self.db, &call.call, call.args);
        }
        let mut lead = self.lead()?;
        let leads = lead
            .leader()
            .is_some_and(|l| l.device == device && l.term == call.term);
        if !leads {
            return Err(lead_lost(&lead));
        }
        let args = call.args.clone();
        let answer = calls::answer(&self.db, &call.call, call.args)?;
        if let Some(place) = self.place_of(&call.call, &args)? {
            let playing = lead.leader().is_some_and(|l| l.playing);
            lead.report(device, call.term, Some(place), playing, millis());
            self.db
                .save_leadership(&lead)
                .map_err(|e| e.to_string())?;
        }
        Ok(answer)
    }

    /// The place a call put playback at. A new round's queue moves nothing until
    /// an episode of it loads.
    fn place_of(&self, call: &str, args: &Value) -> Result<Option<Place>, String> {
        let text = |i: usize| args[i].as_str().unwrap_or_default().to_string();
        let position = match call {
            "save_place" => args[2].as_f64().unwrap_or_default(),
            "set_round_playing" => self
                .db
                .resume_pos(&text(0))
                .map_err(|e| e.to_string())?
                .unwrap_or_default(),
            _ => return Ok(None),
        };
        Ok(Some(Place {
            episode_id: text(0),
            playlist: text(1),
            position,
        }))
    }

    fn ask(&self, device: &str, ask: Lead) -> Result<Value, String> {
        let lead = self.lead()?;
        let mut next = lead.clone();
        let answer = match ask {
            Lead::Open => serde_json::to_value(next.open(device, millis())),
            Lead::Play => serde_json::to_value(next.play(device, millis())),
            Lead::TakeOver => serde_json::to_value(next.take_over(device, millis())),
            Lead::Report {
                term,
                place,
                playing,
            } => {
                let reported = next.report(device, term, place.clone(), playing, millis());
                if let (Reported::Kept { .. }, Some(p)) = (&reported, &place) {
                    self.db
                        .save_place(&p.episode_id, &p.playlist, p.position)
                        .map_err(|e| e.to_string())?;
                }
                serde_json::to_value(reported)
            }
            Lead::Close { term } => {
                next.close(device, term);
                Ok(Value::Null)
            }
        }
        .map_err(|e| e.to_string())?;
        self.db.save_leadership(&next).map_err(|e| e.to_string())?;
        if next.leader().map(|l| l.term) != lead.leader().map(|l| l.term) {
            log::info!(
                "the lead went from {} to {}",
                lead.leader().map_or("nobody", |l| &l.device),
                next.leader().map_or("nobody", |l| &l.device)
            );
        }
        Ok(answer)
    }
}

impl Shows {
    /// Write a device's own marks, all in the one turn, so home can't move
    /// between the check and the writing. Everything written is safe to write
    /// again, so a device that never heard the answer sends the same once more.
    fn marks(&self, device: &str, marks: Marks) -> Result<Value, String> {
        let lead = self.lead()?;
        let mut next = lead.clone();
        let lands = match marks.by {
            By::Term { term } => next
                .leader()
                .is_some_and(|l| l.device == device && l.term == term),
            By::Unmoved { version } => {
                next.unmoved_since(version)
                    && matches!(next.play(device, millis()), Answer::Leads { .. })
            }
            By::AddWatched => true,
            By::UseThisSpot => {
                next.take_over(device, millis());
                true
            }
        };
        if !lands {
            let now = self.seen(&lead)?;
            return serde_json::to_value(Marked::MovedOn { now }).map_err(|e| e.to_string());
        }
        let keeps_spot = matches!(marks.by, By::AddWatched);
        let entries: Vec<Entry> = marks
            .entries
            .into_iter()
            .filter(|e| !keeps_spot || matches!(e, Entry::Watched { .. }))
            .collect();
        let report = inbox::commit(&self.db, &entries)?;
        if let (false, Some(place)) = (keeps_spot, marks.place) {
            let text = |e: shows_core::replica::DbError| e.to_string();
            if let Some(round) = &marks.round {
                let at = chrono::Utc::now().to_rfc3339();
                self.db
                    .save_round_queue(&place.playlist, round, &at)
                    .map_err(text)?;
            }
            self.db
                .save_place(&place.episode_id, &place.playlist, place.position)
                .map_err(text)?;
            let (term, playing) = next
                .leader()
                .map_or((0, false), |l| (l.term, l.playing));
            // Coming home isn't playing: it leaves the lead free to take.
            let playing = playing && matches!(marks.by, By::Term { .. });
            next.report(device, term, Some(place), playing, millis());
        }
        self.db.save_leadership(&next).map_err(|e| e.to_string())?;
        log::info!(
            "{device}'s marks: {} newly watched, {} already watched, {} stop points",
            report.watched,
            report.already_watched,
            report.stopped
        );
        let version = next.version();
        serde_json::to_value(Marked::Added { version }).map_err(|e| e.to_string())
    }
}

fn lead_lost(lead: &Leadership) -> String {
    format!(
        "this device doesn't lead: {} does",
        lead.leader().map_or("nobody", |l| &l.device)
    )
}

/// Sign the request in, do `work` off the async threads (it is all SQLite, and
/// the sign-in may fetch keys), tell everyone, and answer.
async fn signed_in(
    shows: Arc<Shows>,
    headers: HeaderMap,
    work: impl FnOnce(&Shows, &str) -> Result<Value, String> + Send + 'static,
) -> Response {
    let done = tokio::task::spawn_blocking(move || {
        let device = (shows.sign_in)(&headers)?;
        let reply = match shows.turn(|| work(&shows, &device)) {
            Ok(value) => Reply::Value(value),
            Err(why) => {
                log::warn!("refused {device}: {why}");
                Reply::Refused(why)
            }
        };
        shows.publish();
        Ok::<_, String>(reply)
    })
    .await;
    match done {
        Ok(Ok(reply)) => Json(reply).into_response(),
        Ok(Err(why)) => {
            log::warn!("sign-in refused: {why}");
            (StatusCode::UNAUTHORIZED, why).into_response()
        }
        Err(e) => {
            log::error!("a request failed: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

async fn now(
    State(shows): State<Arc<Shows>>,
    headers: HeaderMap,
    Json(seen): Json<Option<Now>>,
) -> Response {
    let mut now = shows.now.subscribe();
    let first = signed_in(shows, headers, |_, _| Ok(Value::Null)).await;
    if !first.status().is_success() {
        return first;
    }
    if let Some(seen) = seen {
        let _ = tokio::time::timeout(HOLD, now.wait_for(|n| *n != seen)).await;
    }
    let value = serde_json::to_value(&*now.borrow()).expect("the state is plain data");
    Json(Reply::Value(value)).into_response()
}

/// The program itself: it isn't stuck. While Postgres is away it is well.
async fn health(State(shows): State<Arc<Shows>>) -> Response {
    if shows.db.turn_time() < STUCK {
        "ok".into_response()
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "stuck").into_response()
    }
}

/// Whether the library can be read and written now.
async fn ready(State(shows): State<Arc<Shows>>) -> Response {
    match tokio::task::spawn_blocking(move || shows.turn(|| shows.lead())).await {
        Ok(Ok(_)) => "ok".into_response(),
        _ => (StatusCode::SERVICE_UNAVAILABLE, "the library can't be read").into_response(),
    }
}

/// A whole copy of the library, consistent while it serves.
async fn library(State(shows): State<Arc<Shows>>, headers: HeaderMap) -> Response {
    static COPIES: AtomicU64 = AtomicU64::new(0);
    let copied = tokio::task::spawn_blocking(move || {
        let device = (shows.sign_in)(&headers).map_err(|e| (StatusCode::UNAUTHORIZED, e))?;
        let failed = |e: String| (StatusCode::INTERNAL_SERVER_ERROR, e);
        let file = std::env::temp_dir().join(format!(
            "shows-copy-{}-{}.db",
            std::process::id(),
            COPIES.fetch_add(1, Ordering::Relaxed)
        ));
        let name = file.to_str().ok_or_else(|| failed("no plain name".into()))?;
        let copied = shows
            .db
            .copy_to(name)
            .map_err(|e| failed(e.to_string()))
            .and_then(|()| std::fs::read(&file).map_err(|e| failed(e.to_string())));
        let _ = std::fs::remove_file(&file);
        log::info!("{device} took a copy of the library");
        copied
    })
    .await;
    match copied {
        Ok(Ok(bytes)) => bytes.into_response(),
        Ok(Err(refused)) => refused.into_response(),
        Err(e) => {
            log::error!("a copy failed: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// The service's routes. A leader going quiet is a change too, so this also
/// starts the look that notices it; call it inside a runtime.
pub fn routes(shows: Arc<Shows>) -> axum::Router {
    let quiet = Arc::downgrade(&shows);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let Some(shows) = quiet.upgrade() else { return };
            let _ = tokio::task::spawn_blocking(move || shows.publish()).await;
        }
    });
    axum::Router::new()
        .route("/health", get(health))
        .route("/ready", get(ready))
        .route("/now", post(now))
        .route(
            "/call",
            post(
                async |State(shows): State<Arc<Shows>>, headers: HeaderMap, Json(call): Json<Call>| {
                    signed_in(shows, headers, move |s, device| s.call(device, call)).await
                },
            ),
        )
        .route(
            "/lead",
            post(
                async |State(shows): State<Arc<Shows>>, headers: HeaderMap, Json(ask): Json<Lead>| {
                    signed_in(shows, headers, move |s, device| s.ask(device, ask)).await
                },
            ),
        )
        .route(
            "/marks",
            post(
                async |State(shows): State<Arc<Shows>>, headers: HeaderMap, Json(marks): Json<Marks>| {
                    signed_in(shows, headers, move |s, device| s.marks(device, marks)).await
                },
            ),
        )
        .route("/library", get(library))
        .with_state(shows)
}
