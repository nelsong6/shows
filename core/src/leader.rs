//! Who leads: the one device whose playback is Shows' place.
//!
//! The service holds one [`Leadership`] and every device asks it. A device leads
//! under a *term*, a number that goes up each time the lead changes hands, and a
//! place is only taken from the current term. That is what makes a stale window
//! harmless: it can't write its old place over a newer one, however fast the
//! lead moves between devices.
//!
//! A leader that goes quiet for [`LEASE_MS`] can be replaced without asking, so a
//! frozen or sleeping device never blocks the others. Until someone does replace
//! it, it is still the leader and carries on when it comes back.
//!
//! `version` goes up with every change of place. A device that played offline
//! compares it with the one it left with to learn whether home moved on.
//!
//! Pure state: the caller passes the time and stores the result, the terms
//! included, so a restart of the service forgets nothing.

use serde::{Deserialize, Serialize};

/// How long a silent leader keeps the lead against another device.
pub const LEASE_MS: i64 = 15_000;

/// How long the device that lost the lead may still hand over its exact spot.
pub const HANDOVER_MS: i64 = 3_000;

/// Where playback is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Place {
    pub playlist: String,
    pub episode_id: String,
    /// Seconds into the episode.
    pub position: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Leader {
    pub device: String,
    pub term: u64,
    pub playing: bool,
    /// When the service last heard from it, in Unix milliseconds.
    pub seen_at: i64,
}

/// The lead that just ended, while its device may still report its last spot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Handover {
    device: String,
    term: u64,
    until: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Leadership {
    leader: Option<Leader>,
    term: u64,
    place: Option<Place>,
    version: u64,
    handover: Option<Handover>,
}

/// What a device asking for the lead is told.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "answer", rename_all = "snake_case")]
pub enum Answer {
    /// It leads, under `term`, from the place the service holds.
    Leads { term: u64 },
    /// `device` leads; `playing` says whether it is playing or only open.
    Elsewhere { device: String, playing: bool },
}

/// What came of a leader's report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "report", rename_all = "snake_case")]
pub enum Reported {
    Kept { version: u64 },
    /// The lead has moved on, so nothing was written.
    LeadLost { leader: Option<String> },
}

impl Leadership {
    pub fn leader(&self) -> Option<&Leader> {
        self.leader.as_ref()
    }

    /// The newest term: the leader's, or the last leader's when nobody leads.
    pub fn term(&self) -> u64 {
        self.term
    }

    pub fn place(&self) -> Option<&Place> {
        self.place.as_ref()
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    /// A device opened Shows, or found the service again. It leads if nobody
    /// else does, and otherwise follows. That holds for a leader gone quiet too:
    /// it may be playing on, cut off, and only pressing play takes its lead.
    pub fn open(&mut self, device: &str, now: i64) -> Answer {
        match &self.leader {
            Some(l) if l.device != device => Answer::Elsewhere {
                device: l.device.clone(),
                playing: l.playing && now - l.seen_at <= LEASE_MS,
            },
            _ => self.lead(device, false, now),
        }
    }

    /// The service was down itself, so its silence says nothing of the leader.
    pub fn service_started(&mut self, now: i64) {
        if let Some(leader) = &mut self.leader {
            leader.seen_at = now;
        }
    }

    /// Play was pressed. A leader that is only open and paused gives the lead up
    /// without a question; one that is playing keeps it.
    pub fn play(&mut self, device: &str, now: i64) -> Answer {
        match self.rival(device, now) {
            Some(answer @ Answer::Elsewhere { playing: true, .. }) => answer,
            _ => self.lead(device, true, now),
        }
    }

    /// "Take over here" was chosen.
    pub fn take_over(&mut self, device: &str, now: i64) -> Answer {
        self.lead(device, true, now)
    }

    /// The leader's place, sent as it plays and when it pauses. Also what keeps
    /// the lead alive. The device that has just lost the lead may report once
    /// more, so the new leader starts from its exact spot.
    pub fn report(
        &mut self,
        device: &str,
        term: u64,
        place: Option<Place>,
        playing: bool,
        now: i64,
    ) -> Reported {
        if let Some(leader) = &mut self.leader
            && leader.device == device
            && leader.term == term
        {
            leader.playing = playing;
            leader.seen_at = now;
            if place.is_some() {
                // The new leader is under way: a late handover must not move it.
                self.handover = None;
            }
            self.move_to(place);
            return Reported::Kept {
                version: self.version,
            };
        }
        if self
            .handover
            .take_if(|h| h.device == device && h.term == term)
            .is_some_and(|h| now <= h.until)
        {
            self.move_to(place);
            return Reported::Kept {
                version: self.version,
            };
        }
        Reported::LeadLost {
            leader: self.leader.as_ref().map(|l| l.device.clone()),
        }
    }

    /// The device closed Shows. The place stays.
    pub fn close(&mut self, device: &str, term: u64) {
        self.leader
            .take_if(|l| l.device == device && l.term == term);
    }

    /// Whether home is where a device left it at `version`, so what it played
    /// offline can simply be added.
    pub fn unmoved_since(&self, version: u64) -> bool {
        self.version == version
    }

    /// The other device holding the lead, if it was heard from lately.
    fn rival(&self, device: &str, now: i64) -> Option<Answer> {
        self.leader
            .as_ref()
            .filter(|l| l.device != device && now - l.seen_at <= LEASE_MS)
            .map(|l| Answer::Elsewhere {
                device: l.device.clone(),
                playing: l.playing,
            })
    }

    fn lead(&mut self, device: &str, playing: bool, now: i64) -> Answer {
        if let Some(leader) = &mut self.leader
            && leader.device == device
        {
            leader.playing = playing;
            leader.seen_at = now;
            return Answer::Leads { term: leader.term };
        }
        self.handover = self.leader.take().map(|l| Handover {
            device: l.device,
            term: l.term,
            until: now + HANDOVER_MS,
        });
        self.term += 1;
        self.leader = Some(Leader {
            device: device.to_string(),
            term: self.term,
            playing,
            seen_at: now,
        });
        Answer::Leads { term: self.term }
    }

    fn move_to(&mut self, place: Option<Place>) {
        if place.is_some() && place != self.place {
            self.place = place;
            self.version += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(position: f64) -> Option<Place> {
        Some(Place {
            playlist: "interesting".into(),
            episode_id: "e1".into(),
            position,
        })
    }

    fn position(l: &Leadership) -> f64 {
        l.place().unwrap().position
    }

    /// `pc1` leading and playing at 100 s, under term 1.
    fn playing() -> Leadership {
        let mut l = Leadership::default();
        assert_eq!(l.open("pc1", 0), Answer::Leads { term: 1 });
        l.play("pc1", 0);
        l.report("pc1", 1, at(100.0), true, 0);
        l
    }

    #[test]
    fn the_first_device_keeps_the_lead_and_the_second_is_told() {
        let mut l = playing();
        let elsewhere = Answer::Elsewhere {
            device: "pc1".into(),
            playing: true,
        };
        assert_eq!(l.open("pc2", 1000), elsewhere);
        assert_eq!(l.play("pc2", 1000), elsewhere);
        assert_eq!(l.leader().unwrap().device, "pc1");
    }

    #[test]
    fn a_paused_leader_gives_way_to_play_without_a_question() {
        let mut l = playing();
        l.report("pc1", 1, at(120.0), false, 1000);
        assert!(matches!(
            l.open("pc2", 2000),
            Answer::Elsewhere { playing: false, .. }
        ));
        assert_eq!(l.play("pc2", 2000), Answer::Leads { term: 2 });
        assert_eq!(position(&l), 120.0);
    }

    #[test]
    fn taking_over_starts_from_the_old_leaders_exact_spot() {
        let mut l = playing();
        assert_eq!(l.take_over("pc2", 5000), Answer::Leads { term: 2 });
        assert!(matches!(
            l.report("pc1", 1, at(104.7), false, 5200),
            Reported::Kept { .. }
        ));
        assert_eq!(position(&l), 104.7);
        assert_eq!(l.leader().unwrap().device, "pc2");
        // Once only.
        assert!(matches!(
            l.report("pc1", 1, at(50.0), true, 5300),
            Reported::LeadLost { .. }
        ));
        assert_eq!(position(&l), 104.7);
    }

    #[test]
    fn a_late_handover_never_moves_a_leader_already_under_way() {
        let mut l = playing();
        l.take_over("pc2", 5000);
        l.report("pc2", 2, at(110.0), true, 5500);
        assert!(matches!(
            l.report("pc1", 1, at(104.7), false, 5600),
            Reported::LeadLost { .. }
        ));
        assert_eq!(position(&l), 110.0);

        let mut l = playing();
        l.take_over("pc2", 5000);
        let late = 5000 + HANDOVER_MS + 1;
        assert!(matches!(
            l.report("pc1", 1, at(104.7), false, late),
            Reported::LeadLost { .. }
        ));
        assert_eq!(position(&l), 100.0);
    }

    #[test]
    fn a_stale_window_cant_move_the_place_however_fast_the_lead_moves() {
        let mut l = playing();
        for (n, device) in ["pc2", "pc1", "phone", "pc2"].into_iter().enumerate() {
            let term = n as u64 + 2;
            assert_eq!(l.take_over(device, 100), Answer::Leads { term });
            l.report(device, term, at(200.0 + term as f64), true, 100);
        }
        // pc1's first term, and its second.
        for term in [1, 3] {
            assert_eq!(
                l.report("pc1", term, at(1.0), true, 100),
                Reported::LeadLost {
                    leader: Some("pc2".into())
                }
            );
        }
        assert_eq!(position(&l), 205.0);
    }

    #[test]
    fn a_silent_leader_is_replaced_without_a_question() {
        let mut l = playing();
        assert!(matches!(
            l.play("pc2", LEASE_MS),
            Answer::Elsewhere { playing: true, .. }
        ));
        assert_eq!(l.play("pc2", LEASE_MS + 1), Answer::Leads { term: 2 });
    }

    #[test]
    fn a_silent_leader_loses_the_lead_only_to_play() {
        let mut l = playing();
        assert!(matches!(
            l.open("pc2", LEASE_MS + 1),
            Answer::Elsewhere { playing: false, .. }
        ));
        assert!(matches!(
            l.report("pc1", 1, at(900.0), true, 800_000),
            Reported::Kept { .. }
        ));
    }

    #[test]
    fn a_restarted_service_doesnt_take_its_own_silence_for_the_leaders() {
        let mut l = playing();
        l.service_started(800_000);
        assert!(matches!(
            l.play("pc2", 800_001),
            Answer::Elsewhere { playing: true, .. }
        ));
    }

    #[test]
    fn a_leader_cut_off_carries_on_if_nobody_took_the_lead() {
        let mut l = playing();
        assert!(matches!(
            l.report("pc1", 1, at(900.0), true, 800_000),
            Reported::Kept { .. }
        ));
        assert_eq!(position(&l), 900.0);
    }

    #[test]
    fn a_leader_cut_off_changes_nothing_if_someone_took_the_lead() {
        let mut l = playing();
        l.play("pc2", 100_000);
        l.report("pc2", 2, at(300.0), true, 100_000);
        assert!(matches!(
            l.report("pc1", 1, at(900.0), true, 800_000),
            Reported::LeadLost { .. }
        ));
        assert_eq!(position(&l), 300.0);
    }

    #[test]
    fn home_has_moved_only_when_the_place_has() {
        let mut l = playing();
        let left = l.version();
        l.report("pc1", 1, at(100.0), false, 1000);
        l.close("pc1", 1);
        l.open("pc2", 2000);
        assert!(l.unmoved_since(left));
        l.report("pc2", 2, at(130.0), true, 3000);
        assert!(!l.unmoved_since(left));
    }

    #[test]
    fn closing_frees_the_lead_but_an_old_window_cant_close_a_new_lead() {
        let mut l = playing();
        l.take_over("pc2", 10);
        l.close("pc1", 1);
        assert_eq!(l.leader().unwrap().device, "pc2");
        l.close("pc2", 2);
        assert_eq!(l.open("pc1", 20), Answer::Leads { term: 3 });
        assert_eq!(position(&l), 100.0);
    }

    #[test]
    fn a_restart_of_the_service_forgets_nothing() {
        let l = playing();
        let mut back: Leadership =
            serde_json::from_str(&serde_json::to_string(&l).unwrap()).unwrap();
        assert_eq!(back, l);
        assert_eq!(back.take_over("pc2", 100), Answer::Leads { term: 2 });
    }
}
