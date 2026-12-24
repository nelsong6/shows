//! The Shows service: the one place the library lives, and who leads.
//!
//! - `POST /call`: a library call ([`shows_core::calls`]).
//! - `POST /lead`: open, play, take over, report or close ([`shows_core::leader`]).
//! - `POST /now`: who leads and where. Sent what the device saw last, it answers
//!   when that has changed, or after a few seconds if it hasn't.
//! - `GET /health`: whether the library can be read; the only one with no sign-in.
//!
//! A place is written only for the current leader, whichever way it arrives, and
//! the check and the write happen under one lock. Nothing else opens the
//! database, so there is no other lock to be left behind.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::extract::{Json, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::Value;
use shows_core::calls::{self, PLACE_CALLS};
use shows_core::home::Now;
use shows_core::leader::{LEASE_MS, Leadership, Place, Reported};
use shows_core::replica::Replica;
use shows_core::service::Reply;
use tokio::sync::watch;

/// How long an answer to `/now` waits for a change: under the time a device
/// gives a request, so a lost connection is noticed about as fast.
const HOLD: Duration = Duration::from_secs(5);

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

pub struct Shows {
    db: Replica,
    lead: Mutex<Leadership>,
    now: watch::Sender<Now>,
    sign_in: SignIn,
}

fn millis() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

impl Shows {
    pub fn new(db: Replica, sign_in: SignIn) -> Result<Arc<Shows>, String> {
        let lead = db.leadership().map_err(|e| e.to_string())?;
        let shows = Arc::new(Shows {
            db,
            lead: Mutex::new(lead),
            now: watch::Sender::new(Now::default()),
            sign_in,
        });
        shows.publish();
        Ok(shows)
    }

    fn lead(&self) -> MutexGuard<'_, Leadership> {
        self.lead.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Tell every device, if anything it can see has changed.
    fn publish(&self) {
        let lead = self.lead();
        let live = lead.leader().filter(|l| millis() - l.seen_at <= LEASE_MS);
        let now = Now {
            leader: live.map(|l| l.device.clone()),
            term: lead.term(),
            playing: live.is_some_and(|l| l.playing),
            place: lead.place().cloned(),
            version: lead.version(),
            revision: self.db.revision().unwrap_or_default(),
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
        let mut lead = self.lead();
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
        let mut lead = self.lead();
        // Worked out on a copy, so a write that fails leaves both as they were.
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
        *lead = next;
        Ok(answer)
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
        let reply = match work(&shows, &device) {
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

async fn health(State(shows): State<Arc<Shows>>) -> Response {
    match tokio::task::spawn_blocking(move || shows.db.revision()).await {
        Ok(Ok(_)) => "ok".into_response(),
        _ => (StatusCode::SERVICE_UNAVAILABLE, "the library can't be read").into_response(),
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
        .with_state(shows)
}
