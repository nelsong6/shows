//! A device's side of the lead ([`crate::leader`]): whether it leads, follows or
//! can't tell, and what pressing play may do.
//!
//! Being cut off is not being offline. A leader that loses the service plays on
//! and carries on leading if nobody replaced it. Playing with no lead at all is
//! only ever chosen by the person at the device, which is why [`Home::play`]
//! answers [`Play::Away`] rather than starting.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::leader::{Answer, Place, Reported};
use crate::service::{CallError, Service};

/// What the service tells every device as soon as it changes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Now {
    /// The device leading, unless it has gone quiet.
    pub leader: Option<String>,
    /// The newest term, by which a device tells a late push from news.
    pub term: u64,
    pub playing: bool,
    pub place: Option<Place>,
    /// Goes up with every change of place.
    pub version: u64,
    /// Goes up with every change of the library.
    pub revision: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "standing", rename_all = "snake_case")]
pub enum Standing {
    /// The service hasn't answered yet, and this device doesn't lead.
    Away,
    Leading,
    /// Leading when the service was last heard from, and playing on.
    CutOff,
    Following {
        device: String,
        playing: bool,
    },
}

/// What pressing play may do.
#[derive(Debug, Clone, PartialEq)]
pub enum Play {
    Go,
    /// This device is playing: offer to take over.
    Ask(String),
    /// The service can't be reached: offer to play offline.
    Away,
}

/// What came of a leader's report.
#[derive(Debug, Clone, PartialEq)]
pub enum Beat {
    Kept,
    /// The service can't be reached; play on.
    Away,
    /// This device took the lead meanwhile. Nothing was written.
    Replaced(String),
    /// This device doesn't lead, so it had nothing to report.
    NotLeading,
}

struct Inner {
    /// The lead was gained and home's place isn't loaded here yet: what is still
    /// loaded is this device's own old spot, which must not be reported.
    behind: bool,
    standing: Standing,
    /// The term just lost, until its spot is handed over.
    ending: Option<u64>,
    version: u64,
    place: Option<Place>,
}

pub struct Home {
    service: Arc<Service>,
    inner: Mutex<Inner>,
}

impl Home {
    pub fn new(service: Arc<Service>) -> Home {
        Home {
            service,
            inner: Mutex::new(Inner {
                behind: false,
                standing: Standing::Away,
                ending: None,
                version: 0,
                place: None,
            }),
        }
    }

    pub fn service(&self) -> &Service {
        &self.service
    }

    pub fn standing(&self) -> Standing {
        self.inner().standing.clone()
    }

    /// The version of home's place this device last knew.
    pub fn version(&self) -> u64 {
        self.inner().version
    }

    /// Whether this device leads, as far as it knows.
    pub fn leads(&self) -> bool {
        matches!(self.standing(), Standing::Leading | Standing::CutOff)
    }

    /// Home's place, as last heard.
    pub fn place(&self) -> Option<Place> {
        self.inner().place.clone()
    }

    /// The playlist of the device this one follows.
    pub fn followed_playlist(&self) -> Option<String> {
        let inner = self.inner();
        match inner.standing {
            Standing::Following { .. } => inner.place.as_ref().map(|p| p.playlist.clone()),
            _ => None,
        }
    }

    /// Ask how things stand now, rather than wait for a push.
    pub fn look(&self) -> Result<Now, CallError> {
        let now: Now = self.service.post("/now", &Value::Null)?;
        self.note(&now);
        Ok(now)
    }

    /// How things stand once they differ from `seen`, or after a few seconds.
    pub fn next(&self, seen: Option<&Now>) -> Result<Now, CallError> {
        self.service.post("/now", &json!(seen))
    }

    fn note(&self, now: &Now) {
        let mut inner = self.inner();
        if now.version >= inner.version {
            inner.version = now.version;
            inner.place = now.place.clone();
        }
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn ask(&self, ask: &str) -> Result<Answer, CallError> {
        self.service.post("/lead", &json!({"ask": ask}))
    }

    fn settle(&self, answer: Answer) {
        let mut inner = self.inner();
        inner.standing = match answer {
            Answer::Leads { term } => {
                if self.service.term() != term {
                    inner.behind = true;
                }
                self.service.set_term(term);
                inner.ending = None;
                Standing::Leading
            }
            Answer::Elsewhere { device, playing } => {
                self.service.set_term(0);
                Standing::Following { device, playing }
            }
        };
    }

    /// The service didn't answer. A leader is cut off, so it asks whether it
    /// still leads before sending anything; any other device just doesn't know.
    pub fn lost_touch(&self) {
        let mut inner = self.inner();
        inner.standing = match inner.standing {
            Standing::Leading | Standing::CutOff => Standing::CutOff,
            _ => Standing::Away,
        };
    }

    /// Shows opened, or the service came back to a device that wasn't leading.
    pub fn open(&self) -> Standing {
        match self.ask("open") {
            Ok(answer) => self.settle(answer),
            Err(e) => {
                log::warn!("who leads isn't known: {e:?}");
                self.lost_touch();
            }
        }
        self.standing()
    }

    /// Play was pressed.
    pub fn play(&self) -> Play {
        self.start("play")
    }

    /// "Take over here" was chosen.
    pub fn take_over(&self) -> Play {
        self.start("take_over")
    }

    fn start(&self, ask: &str) -> Play {
        match self.ask(ask) {
            Ok(answer) => {
                self.settle(answer.clone());
                match answer {
                    Answer::Leads { .. } => Play::Go,
                    Answer::Elsewhere { device, .. } => Play::Ask(device),
                }
            }
            Err(e) => {
                log::warn!("{ask} couldn't ask for the lead: {e:?}");
                self.lost_touch();
                match self.standing() {
                    // It led and nobody has said otherwise, so it plays on.
                    Standing::CutOff => Play::Go,
                    _ => Play::Away,
                }
            }
        }
    }

    fn report(&self, term: u64, place: Option<Place>, playing: bool) -> Result<Reported, CallError> {
        self.service.post(
            "/lead",
            &json!({"ask": "report", "term": term, "place": place, "playing": playing}),
        )
    }

    /// Where the leader is. Sent every few seconds, which also keeps the lead,
    /// and at once on a pause or a seek.
    pub fn beat(&self, place: Option<Place>, playing: bool) -> Beat {
        self.beat_from(|| place, playing)
    }

    /// Whether this device leads and hasn't caught up with home yet.
    pub fn behind(&self) -> bool {
        let inner = self.inner();
        inner.behind && matches!(inner.standing, Standing::Leading | Standing::CutOff)
    }

    /// Home's place is loaded here, or is the one that already was.
    pub fn caught_up(&self) {
        self.inner().behind = false;
    }

    /// [`Home::beat`], reading the place only after the lead it is reported
    /// under: a lead taken in between can't carry a place read before it.
    pub fn beat_from(&self, place: impl FnOnce() -> Option<Place>, playing: bool) -> Beat {
        let term = self.service.term();
        if !matches!(self.standing(), Standing::Leading | Standing::CutOff) {
            return Beat::NotLeading;
        }
        match self.report(term, place(), playing) {
            Ok(Reported::Kept { version }) => {
                let mut inner = self.inner();
                // A take-over pushed while this was on its way stands.
                if self.service.term() == term {
                    inner.standing = Standing::Leading;
                    inner.version = inner.version.max(version);
                }
                Beat::Kept
            }
            // The lead this was reported under ended, and another began meanwhile.
            Ok(Reported::LeadLost { .. }) if self.service.term() != term => Beat::NotLeading,
            Ok(Reported::LeadLost { leader }) => {
                let device = leader.unwrap_or_default();
                self.service.set_term(0);
                self.inner().standing = Standing::Following {
                    device: device.clone(),
                    playing: true,
                };
                Beat::Replaced(device)
            }
            Err(e) => {
                log::debug!("the place wasn't reported: {e:?}");
                self.lost_touch();
                Beat::Away
            }
        }
    }

    /// A push arrived. True when it says this device has just lost the lead: the
    /// caller pauses, then calls [`Home::hand_over`].
    pub fn heard(&self, now: &Now) -> bool {
        self.note(now);
        let mine = self.service.term();
        let mut inner = self.inner();
        let led = matches!(inner.standing, Standing::Leading | Standing::CutOff);
        if led && now.term <= mine {
            return false;
        }
        let Some(device) = now.leader.clone() else {
            return false;
        };
        inner.standing = Standing::Following {
            device,
            playing: now.playing,
        };
        if led {
            // One that never caught up has no spot of its own to hand over.
            inner.ending = (!inner.behind).then_some(mine);
            self.service.set_term(0);
        }
        led
    }

    /// Give the new leader this device's exact spot, once, right after losing
    /// the lead. Too late, the service ignores it.
    pub fn hand_over(&self, place: Option<Place>) {
        let Some(term) = self.inner().ending.take() else {
            return;
        };
        if let Err(e) = self.report(term, place, false) {
            log::warn!("the spot wasn't handed over: {e:?}");
        }
    }

    /// Shows is closing.
    pub fn close(&self) {
        let term = self.service.term();
        if term == 0 {
            return;
        }
        let closed: Result<Value, _> = self
            .service
            .post("/lead", &json!({"ask": "close", "term": term}));
        if let Err(e) = closed {
            log::warn!("the lead wasn't given up: {e:?}");
        }
        self.service.set_term(0);
    }

    /// Carry on a lead this device held before it restarted. The next
    /// [`Home::beat`] finds out whether it still stands.
    pub fn resume_lead(&self, term: u64, version: u64) {
        self.service.set_term(term);
        let mut inner = self.inner();
        inner.standing = Standing::CutOff;
        inner.version = version;
    }
}
