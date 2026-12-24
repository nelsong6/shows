//! The service's side of a library call: the name and arguments
//! [`crate::service`] sent, run on the database. The names are
//! [`Replica`]'s own methods, and `every_call_a_device_makes_is_answered` holds
//! the two lists together.

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::leaves::PlaybackLeave;
use crate::replica::{DbResult, Replica};

/// The calls that say where playback is. Only the leader's are taken.
pub const PLACE_CALLS: [&str; 3] = ["save_place", "set_round_playing", "save_round_queue"];

/// The calls that change the library itself, or an order the service keeps.
/// Offline mode has neither, so it refuses them.
pub const HOME_ONLY: [&str; 10] = [
    "advance_episodes",
    "create_show",
    "defer",
    "mark_episodes_watched",
    "mark_show_unwatched",
    "mark_show_watched",
    "remove_round_entry",
    "remove_show",
    "rescan_episodes",
    "update_show",
];

fn run<A: DeserializeOwned, T: Serialize>(
    args: Value,
    call: impl FnOnce(A) -> DbResult<T>,
) -> Result<Value, String> {
    let args = serde_json::from_value(args).map_err(|e| format!("bad arguments: {e}"))?;
    let answer = call(args).map_err(|e| e.to_string())?;
    serde_json::to_value(answer).map_err(|e| e.to_string())
}

type One = (String,);
type Two = (String, String);
type WithList = (String, Vec<String>);

/// Run the call `name` on `db`. `Err` says why it can't be done.
pub fn answer(db: &Replica, name: &str, args: Value) -> Result<Value, String> {
    match name {
        "revision" => run(args, |()| db.revision()),
        "active_shows" => run(args, |(p,): One| db.active_shows(&p)),
        "playlists" => run(args, |()| db.playlists()),
        "all_shows" => run(args, |()| db.all_shows()),
        "show" => run(args, |(s,): One| db.show(&s)),
        "watched_among" => run(args, |(ids,): (Vec<String>,)| db.watched_among(&ids)),
        "resume_pos" => run(args, |(e,): One| db.resume_pos(&e)),
        "playback_preferences" => run(args, |(e,): One| db.playback_preferences(&e)),
        "get_volume" => run(args, |()| db.get_volume()),
        "set_volume" => run(args, |(v,): (f64,)| db.set_volume(v)),
        "advance_episodes" => run(args, |(ids,): (Vec<String>,)| db.advance_episodes(&ids)),
        "advance_at" => run(
            args,
            |(entries, at, left_at): (Vec<Two>, String, Option<f64>)| {
                db.advance_at(&entries, &at, left_at)
            },
        ),
        "defer" => run(args, |(s, e): Two| db.defer(&s, &e)),
        "set_resume" => run(args, |(e, pos): (String, Option<f64>)| {
            db.set_resume(&e, pos)
        }),
        "set_resume_if_unwatched" => run(args, |(e, pos): (String, f64)| {
            db.set_resume_if_unwatched(&e, pos)
        }),
        "set_subtitle_track" => run(args, |(e, t): Two| db.set_subtitle_track(&e, &t)),
        "set_audio_track" => run(args, |(e, t): Two| db.set_audio_track(&e, &t)),
        "record_leave" => run(args, |(leave,): (PlaybackLeave,)| db.record_leave(&leave)),
        "leaves" => run(args, |(e,): One| db.leaves(&e)),
        "create_show" => run(
            args,
            |(playlist, name, root, episodes): (String, String, String, Vec<String>)| {
                db.create_show(&playlist, &name, &root, &episodes)
            },
        ),
        "update_show" => run(
            args,
            |(s, name, root, playlist): (
                String,
                Option<String>,
                Option<String>,
                Option<String>,
            )| {
                db.update_show(&s, name.as_deref(), root.as_deref(), playlist.as_deref())
            },
        ),
        "remove_show" => run(args, |(s,): One| db.remove_show(&s)),
        "mark_show_watched" => run(args, |(s,): One| db.mark_show_watched(&s)),
        "mark_show_unwatched" => run(args, |(s,): One| db.mark_show_unwatched(&s)),
        "show_roots" => run(args, |()| db.show_roots()),
        "take_in_new_files" => run(args, |(s, rels): WithList| db.take_in_new_files(&s, &rels)),
        "rescan_episodes" => run(args, |(s, rels): WithList| db.rescan_episodes(&s, &rels)),
        "mark_episodes_watched" => run(args, |(s, ids): WithList| {
            db.mark_episodes_watched(&s, &ids)
        }),
        "episode_paths" => run(args, |(s,): One| db.episode_paths(&s)),
        "get_round_queue" => run(args, |()| db.get_round_queue()),
        "save_round_queue" => run(
            args,
            |(playlist, entries, at): (String, Vec<(String, String, i32, String)>, String)| {
                db.save_round_queue(&playlist, &entries, &at)
            },
        ),
        "update_round_entry_state" => run(args, |(e, state, p): (String, String, String)| {
            db.update_round_entry_state(&e, &state, &p)
        }),
        "set_round_playing" => run(args, |(e, p): Two| db.set_round_playing(&e, &p)),
        "save_place" => run(args, |(e, p, pos): (String, String, f64)| {
            db.save_place(&e, &p, pos)
        }),
        "remove_round_entry" => run(args, |(e,): One| db.remove_round_entry(&e)),
        "show_history" => run(args, |(s,): One| db.show_history(&s)),
        "reveal" => run(args, |(s,): One| db.reveal(&s)),
        "stats" => run(args, |(p,): One| db.stats(&p)),
        _ => Err(format!("no library call is named {name}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Every name `Replica` asks the service for has an answer here, so a call
    /// added to one side and not the other fails now rather than on the sofa.
    #[test]
    fn every_call_a_device_makes_is_answered() {
        let dir = tempfile::tempdir().unwrap();
        let db = Replica::new(dir.path().join("shows.db").to_str().unwrap());
        let asked: Vec<&str> = include_str!("replica.rs")
            .split("self.ask(\"")
            .skip(1)
            .map(|rest| rest.split('"').next().unwrap())
            .collect();
        assert!(asked.len() > 30, "{asked:?}");
        for name in asked.iter().chain(&PLACE_CALLS) {
            if let Err(why) = answer(&db, name, json!("not arguments")) {
                assert!(why.starts_with("bad arguments"), "{name}: {why}");
            }
        }
    }
}
