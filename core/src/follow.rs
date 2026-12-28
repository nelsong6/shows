//! Keeping step with what another device plays ("Following the sound" in
//! docs/feature-contracts/one-leader.md): what its player says of itself, where it is
//! at any moment, and what brings this device's sound level with it.
//!
//! Pure: the caller passes the time, in seconds of any steady clock.

use std::collections::VecDeque;

use serde_json::Value;

/// One frame of another player's status feed, as far as following needs it.
#[derive(Debug, Clone, PartialEq)]
pub struct Seen {
    /// Whether that device still leads; when it doesn't, home knows who does.
    pub leads: bool,
    /// The show and the episode it is on.
    pub on: Option<(String, String)>,
    pub position: Option<f64>,
    /// Playing, and not waiting for its file.
    pub moving: bool,
    /// Its audio track, by mpv's number.
    pub track: Option<String>,
}

impl Seen {
    pub fn of(status: &Value) -> Seen {
        let playback = &status["playback"];
        let entry = status["round_pos"]
            .as_u64()
            .map_or(&Value::Null, |at| &status["round"][at as usize]);
        let id = |name: &str| entry[name].as_str().map(String::from);
        Seen {
            leads: matches!(
                status["lead"]["standing"].as_str(),
                Some("leading" | "cut_off")
            ),
            on: id("show_id").zip(id("episode_id")),
            position: playback["time_pos"].as_f64(),
            moving: playback["paused"] == false && playback["core_idle"] == false,
            track: match &playback["aid"] {
                Value::String(id) if id != "no" => Some(id.clone()),
                Value::Number(id) => Some(id.to_string()),
                _ => None,
            },
        }
    }
}

/// Where a playing player is at any moment, from positions heard now and then. Each
/// report is late by a little, never early, so the furthest ahead of the last few
/// seconds is the truest.
#[derive(Default)]
pub struct Clock {
    /// When each report was heard, and the position it puts at time zero.
    heard: VecDeque<(f64, f64)>,
    last: f64,
}

impl Clock {
    const WINDOW: f64 = 3.0;
    /// Ahead of where it could be by more than this, it jumped.
    const JUMP: f64 = 0.5;

    pub fn hear(&mut self, position: f64, at: f64) {
        let zero = position - at;
        if self
            .zero()
            .is_some_and(|known| position < self.last || zero > known + Self::JUMP)
        {
            self.heard.clear();
        }
        self.last = position;
        self.heard.push_back((at, zero));
        while self.heard.front().is_some_and(|h| at - h.0 > Self::WINDOW) {
            self.heard.pop_front();
        }
    }

    pub fn at(&self, now: f64) -> Option<f64> {
        self.zero().map(|zero| now + zero)
    }

    pub fn clear(&mut self) {
        *self = Clock::default();
    }

    fn zero(&self) -> Option<f64> {
        self.heard.iter().map(|h| h.1).reduce(f64::max)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Step {
    Stay,
    Seek(f64),
    Speed(f64),
}

/// What brings this device's sound level with the other's. It is listened to, so it is
/// nudged by a speed nobody hears and jumps only when it is well off.
pub struct Follower {
    speed: f64,
    closing: bool,
    /// How far behind it was found lately, newest last.
    behind: VecDeque<f64>,
    sought_at: f64,
    /// How long the last seek took: the next one aims that much further.
    seek_takes: f64,
}

impl Default for Follower {
    fn default() -> Self {
        Follower {
            speed: 1.0,
            closing: false,
            behind: VecDeque::new(),
            sought_at: f64::NEG_INFINITY,
            seek_takes: 0.1,
        }
    }
}

impl Follower {
    /// Further off than this it jumps.
    const FAR: f64 = 0.25;
    const SEEK_EVERY: f64 = 3.0;
    /// It starts closing a difference past the first and stops within the second.
    const LOOSE: f64 = 0.03;
    const CLOSE: f64 = 0.008;
    /// Paused, a difference this small is left: mpv counts its own sound buffer in, and
    /// going on playing closes the rest.
    const STILL: f64 = 0.5;
    /// The most the speed changes, a third of a semitone.
    const MOST: f64 = 0.02;
    /// Looks it takes to believe a difference: one alone may be off by a sound buffer.
    const LOOKS: usize = 7;

    pub fn speed(&self) -> f64 {
        self.speed
    }

    /// A new file or a new stretch of playing: what was measured is over.
    pub fn fresh(&mut self) {
        self.behind.clear();
    }

    /// The last seek is done, `took` seconds after it was asked for.
    pub fn sought(&mut self, took: f64) {
        self.seek_takes = took.clamp(0.0, 2.0);
        self.fresh();
    }

    /// The target moved on purpose: even a difference too small to chase is closed.
    pub fn moved(&mut self) {
        self.closing = true;
        self.fresh();
    }

    pub fn step(&mut self, target: f64, here: f64, moving: bool, now: f64) -> Step {
        let may_seek = now - self.sought_at > Self::SEEK_EVERY;
        if !moving {
            self.closing = false;
            self.fresh();
            if self.speed != 1.0 {
                return self.run_at(1.0);
            }
            if (target - here).abs() > Self::STILL && may_seek {
                return self.seek(target, now);
            }
            return Step::Stay;
        }
        self.behind.push_back(target - here);
        if self.behind.len() < Self::LOOKS {
            return Step::Stay;
        }
        let behind = self.middle();
        self.behind.pop_front();
        if behind.abs() > Self::FAR {
            return match may_seek {
                true => self.seek(target + self.seek_takes, now),
                false => Step::Stay,
            };
        }
        let enough = if self.closing { Self::CLOSE } else { Self::LOOSE };
        self.closing = behind.abs() > enough;
        let want = match self.closing {
            true => 1.0 + (behind / 2.0).clamp(-Self::MOST, Self::MOST),
            false => 1.0,
        };
        let want = (want * 1000.0).round() / 1000.0;
        match want == self.speed {
            true => Step::Stay,
            false => self.run_at(want),
        }
    }

    fn middle(&self) -> f64 {
        let mut sorted: Vec<f64> = self.behind.iter().copied().collect();
        sorted.sort_by(f64::total_cmp);
        sorted[sorted.len() / 2]
    }

    fn run_at(&mut self, speed: f64) -> Step {
        self.speed = speed;
        Step::Speed(speed)
    }

    fn seek(&mut self, to: f64, now: f64) -> Step {
        self.sought_at = now;
        self.fresh();
        Step::Seek(to.max(0.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn status() -> Value {
        json!({
            "round_pos": 1,
            "round": [
                {"show_id": "s0", "episode_id": "e0"},
                {"show_id": "s1", "episode_id": "e1"},
            ],
            "lead": {"standing": "leading"},
            "playback": {"time_pos": 12.5, "paused": false, "core_idle": false, "aid": "2", "volume": 0.0},
        })
    }

    #[test]
    fn a_muted_player_is_followed_like_any_other() {
        assert_eq!(
            Seen::of(&status()),
            Seen {
                leads: true,
                on: Some(("s1".into(), "e1".into())),
                position: Some(12.5),
                moving: true,
                track: Some("2".into()),
            }
        );
    }

    #[test]
    fn a_player_with_nothing_open_says_so() {
        let seen = Seen::of(&json!({"round": [], "round_pos": 0, "lead": {"standing": "following"}}));
        assert_eq!(
            seen,
            Seen { leads: false, on: None, position: None, moving: false, track: None }
        );
        let mut waiting = status();
        waiting["playback"]["core_idle"] = true.into();
        waiting["playback"]["aid"] = "no".into();
        assert!(!Seen::of(&waiting).moving);
        assert_eq!(Seen::of(&waiting).track, None);
    }

    #[test]
    fn the_least_late_report_sets_the_clock() {
        let mut clock = Clock::default();
        for (n, late) in [0.09, 0.02, 0.1, 0.07].into_iter().enumerate() {
            let at = 100.0 + n as f64 * 0.1;
            clock.hear(at - 60.0 - late, at);
        }
        assert!((clock.at(101.0).unwrap() - 40.98).abs() < 1e-9);
    }

    #[test]
    fn a_jump_either_way_starts_the_clock_anew() {
        let mut clock = Clock::default();
        clock.hear(40.0, 100.0);
        clock.hear(50.0, 100.1);
        assert!((clock.at(100.1).unwrap() - 50.0).abs() < 1e-9);
        clock.hear(20.0, 100.2);
        assert!((clock.at(100.2).unwrap() - 20.0).abs() < 1e-9);
    }

    /// Plays this device's sound against a player at `now + 100`, for `seconds`, starting
    /// `behind` it. Returns how far off it ends and how often it jumped.
    fn play(follower: &mut Follower, behind: f64, seconds: f64) -> (f64, usize) {
        let (mut here, mut now, mut seeks) = (100.0 - behind, 0.0, 0);
        while now < seconds {
            // A sound buffer's worth of noise in what mpv says of itself.
            let noise = if (now * 10.0) as i64 % 5 == 0 { 0.02 } else { 0.0 };
            match follower.step(now + 100.0, here + noise, true, now) {
                Step::Seek(to) => {
                    seeks += 1;
                    // It takes 0.4 s, in which the other plays on.
                    now += 0.4;
                    here = to;
                    follower.sought(0.4);
                }
                Step::Stay | Step::Speed(_) => {}
            }
            now += 0.1;
            here += 0.1 * follower.speed();
        }
        (now + 100.0 - here, seeks)
    }

    #[test]
    fn a_small_difference_closes_without_a_jump() {
        for behind in [0.2, -0.2, 0.05] {
            let mut follower = Follower::default();
            let (off, seeks) = play(&mut follower, behind, 30.0);
            assert!(off.abs() < 0.03, "{behind} ended {off} off");
            assert_eq!(seeks, 0);
            assert_eq!(follower.speed(), 1.0, "and it runs at its own speed again");
        }
    }

    #[test]
    fn a_big_difference_jumps_and_then_settles() {
        let mut follower = Follower::default();
        let (off, seeks) = play(&mut follower, 90.0, 40.0);
        assert!(off.abs() < 0.03, "{off}");
        assert!(seeks <= 2, "{seeks} jumps");
    }

    #[test]
    fn in_step_nothing_is_touched() {
        let mut follower = Follower::default();
        for n in 0..100 {
            let now = n as f64 * 0.1;
            assert_eq!(follower.step(now, now - 0.02, true, now), Step::Stay);
        }
    }

    #[test]
    fn one_wild_reading_changes_nothing() {
        let mut follower = Follower::default();
        for n in 0..100 {
            let now = n as f64 * 0.1;
            let here = if n % 20 == 10 { now - 3.0 } else { now };
            assert_eq!(follower.step(now, here, true, now), Step::Stay);
        }
    }

    #[test]
    fn a_nudge_is_followed_though_it_is_small() {
        let mut follower = Follower::default();
        for n in 0..20 {
            let now = n as f64 * 0.1;
            follower.step(now, now, true, now);
        }
        follower.moved();
        let steps: Vec<Step> = (20..40)
            .map(|n| n as f64 * 0.1)
            .map(|now| follower.step(now + 0.02, now, true, now))
            .collect();
        assert!(steps.contains(&Step::Speed(1.01)), "{steps:?}");
    }

    #[test]
    fn paused_it_goes_to_the_exact_spot_once() {
        let mut follower = Follower::default();
        assert_eq!(follower.step(50.0, 48.0, false, 10.0), Step::Seek(50.0));
        assert_eq!(follower.step(50.0, 48.0, false, 10.1), Step::Stay);
        assert_eq!(follower.step(50.0, 50.0, false, 20.0), Step::Stay);
    }
}
