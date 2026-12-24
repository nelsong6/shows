//! Two devices and the service over real HTTP, as they meet at home.

use std::sync::Arc;

use serde_json::{Value, json};
use shows_core::leader::{Answer, Place, Reported};
use shows_core::replica::Replica;
use shows_core::service::{CallError, Service};
use shows_core::home::{Beat, Home as Device, Now, Play, Standing};
use shows_server::{Marked, Shows, routes};

struct Home {
    address: String,
    _dir: tempfile::TempDir,
    _runtime: tokio::runtime::Runtime,
}

fn home() -> Home {
    let dir = tempfile::tempdir().unwrap();
    let db = Replica::new(dir.path().join("shows.db").to_str().unwrap());
    let sign_in = Box::new(|h: &axum::http::HeaderMap| {
        h.get("authorization")
            .and_then(|v| v.to_str().ok()?.strip_prefix("Bearer "))
            .map(str::to_string)
            .ok_or("no token".to_string())
    });
    let shows = Shows::new(db, sign_in).unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    runtime.spawn(async move { axum::serve(listener, routes(shows)).await });
    Home {
        address,
        _dir: dir,
        _runtime: runtime,
    }
}

impl Home {
    fn service(&self, device: &'static str) -> Service {
        Service::new(&self.address, Box::new(move || Ok(Some(device.into()))))
    }
}

fn lead(s: &Service, ask: &str) -> Answer {
    let answer = s.post("/lead", &json!({"ask": ask})).unwrap();
    if let Answer::Leads { term } = answer {
        s.set_term(term);
    }
    answer
}

fn report(s: &Service, term: u64, episode: &str, position: f64) -> Reported {
    let place = json!({"playlist": "p", "episode_id": episode, "position": position});
    s.post(
        "/lead",
        &json!({"ask": "report", "term": term, "place": place, "playing": true}),
    )
    .unwrap()
}

/// A show with two episodes in `p`, its round queued by the leader `s`.
fn round(s: &Service) -> Vec<String> {
    let files = ["1.mkv", "2.mkv"];
    let show: String = s.call("create_show", ("p", "Show", "S:\\Show", files)).unwrap();
    let show: Value = s.call("show", (&show,)).unwrap();
    let ids: Vec<String> = show["episodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_str().unwrap().to_string())
        .collect();
    let queue: Vec<_> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| (id, show["id"].as_str().unwrap(), i, "pending"))
        .collect();
    let () = s.call("save_round_queue", ("p", queue, "now")).unwrap();
    ids
}

fn resume(s: &Service, episode: &str) -> Option<f64> {
    s.call("resume_pos", (episode,)).unwrap()
}

#[test]
fn going_back_and_forth_never_loses_the_newest_place() {
    let home = home();
    let (up, down) = (home.service("upstairs"), home.service("downstairs"));
    assert_eq!(lead(&up, "open"), Answer::Leads { term: 1 });
    let ids = round(&up);
    lead(&up, "play");
    let () = up.call("save_place", (&ids[0], "p", 100.0)).unwrap();

    assert_eq!(
        lead(&down, "play"),
        Answer::Elsewhere {
            device: "upstairs".into(),
            playing: true
        }
    );
    assert_eq!(lead(&down, "take_over"), Answer::Leads { term: 2 });
    // The old leader hands over its exact spot, then can write no more.
    assert!(matches!(report(&up, 1, &ids[0], 107.5), Reported::Kept { .. }));
    assert_eq!(resume(&down, &ids[0]), Some(107.5));
    let () = down.call("save_place", (&ids[0], "p", 140.0)).unwrap();
    let stale = up.call::<()>("save_place", (&ids[0], "p", 111.0));
    assert!(matches!(stale, Err(CallError::Refused(why)) if why.contains("downstairs")));
    assert_eq!(
        report(&up, 1, &ids[0], 112.0),
        Reported::LeadLost {
            leader: Some("downstairs".into())
        }
    );
    assert_eq!(resume(&up, &ids[0]), Some(140.0));

    // And straight back again.
    assert_eq!(lead(&up, "take_over"), Answer::Leads { term: 3 });
    assert!(matches!(report(&down, 2, &ids[0], 141.0), Reported::Kept { .. }));
    assert_eq!(resume(&up, &ids[0]), Some(141.0));
}

#[test]
fn a_follower_is_pushed_the_leader_and_its_place() {
    let home = home();
    let up = home.service("upstairs");
    let down = home.service("downstairs");
    // Each ask is held until something differs from what it last saw.
    let mut seen: Option<Now> = None;
    let mut until = |want: &dyn Fn(&Now) -> bool| loop {
        let now: Now = down.post("/now", &json!(seen)).unwrap();
        seen = Some(now.clone());
        if want(&now) {
            return now;
        }
    };
    until(&|n| n.leader.is_none());
    lead(&up, "open");
    let ids = round(&up);
    lead(&up, "play");
    let () = up.call("save_place", (&ids[1], "p", 55.0)).unwrap();
    let now = until(&|n| n.place.is_some());
    assert_eq!(now.leader.as_deref(), Some("upstairs"));
    assert!(now.playing);
    let place = now.place.unwrap();
    assert_eq!((place.episode_id, place.position), (ids[1].clone(), 55.0));
    let () = up.post("/lead", &json!({"ask": "close", "term": 1})).unwrap();
    assert!(until(&|n| n.leader.is_none()).place.is_some());
}

#[test]
fn an_unsigned_request_reads_and_writes_nothing() {
    let home = home();
    let nobody = Service::new(&home.address, Box::new(|| Ok(None)));
    for refused in [
        nobody.call::<Value>("playlists", ()),
        nobody.post("/lead", &json!({"ask": "open"})),
    ] {
        assert!(matches!(refused, Err(CallError::Unreachable(why)) if why.contains("401")));
    }
}

#[test]
fn the_player_reads_the_library_through_the_service() {
    let home = home();
    let up = home.service("upstairs");
    lead(&up, "open");
    let ids = round(&up);
    let there = Replica::remote(Arc::new(home.service("downstairs")));
    assert!(there.is_reachable());
    assert_eq!(there.playlists().unwrap(), ["p"]);
    assert_eq!(there.active_shows("p").unwrap()[0].episodes.len(), 2);
    assert_eq!(there.get_round_queue().unwrap().len(), 2);
    // Not the leader: the place is refused, and the service is still there.
    assert!(there.save_place(&ids[0], "p", 9.0).is_err());
    assert!(there.is_reachable());

    let gone = Replica::remote(Arc::new(Service::new(
        "http://127.0.0.1:9",
        Box::new(|| Ok(None)),
    )));
    assert!(!gone.is_reachable());
    assert!(gone.playlists().is_err());
}

fn at(episode: &str, position: f64) -> Option<Place> {
    Some(Place {
        playlist: "p".into(),
        episode_id: episode.into(),
        position,
    })
}

impl Home {
    fn device(&self, name: &'static str) -> Device {
        Device::new(Arc::new(self.service(name)))
    }
}

#[test]
fn a_second_device_is_asked_and_the_first_hands_over() {
    let home = home();
    let (up, down) = (home.device("upstairs"), home.device("downstairs"));
    assert_eq!(up.open(), Standing::Leading);
    let ids = round(up.service());
    up.caught_up();
    assert_eq!(up.play(), Play::Go);
    assert_eq!(up.beat(at(&ids[0], 60.0), true), Beat::Kept);

    let elsewhere = Standing::Following {
        device: "upstairs".into(),
        playing: true,
    };
    assert_eq!(down.open(), elsewhere);
    assert_eq!(down.play(), Play::Ask("upstairs".into()));
    assert_eq!(down.take_over(), Play::Go);
    assert_eq!(down.standing(), Standing::Leading);

    // Upstairs hears of it, hands over its exact spot, and follows.
    let pushed = Now {
        leader: Some("downstairs".into()),
        term: 2,
        playing: true,
        ..Now::default()
    };
    assert!(up.heard(&pushed));
    up.hand_over(at(&ids[0], 63.5));
    assert_eq!(resume(down.service(), &ids[0]), Some(63.5));
    assert!(matches!(up.standing(), Standing::Following { .. }));
    // Said again, it is no news.
    assert!(!up.heard(&pushed));
}

#[test]
fn a_late_push_doesnt_unseat_the_device_that_just_took_over() {
    let home = home();
    let (up, down) = (home.device("upstairs"), home.device("downstairs"));
    up.open();
    up.play();
    down.open();
    down.take_over();
    let late = Now {
        leader: Some("upstairs".into()),
        term: 1,
        playing: true,
        ..Now::default()
    };
    assert!(!down.heard(&late));
    assert_eq!(down.standing(), Standing::Leading);
}

#[test]
fn a_leader_cut_off_carries_on_or_learns_it_was_replaced() {
    let home = home();
    let (up, down) = (home.device("upstairs"), home.device("downstairs"));
    up.open();
    let ids = round(up.service());
    up.play();
    up.beat(at(&ids[0], 10.0), true);
    let left = up.version();

    let cut = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let link = cut.clone();
    let up_cut = Device::new(Arc::new(Service::new(
        &home.address,
        Box::new(move || match link.load(std::sync::atomic::Ordering::SeqCst) {
            true => Err("no network".into()),
            false => Ok(Some("upstairs".into())),
        }),
    )));
    up_cut.resume_lead(1, left);
    assert_eq!(up_cut.beat(at(&ids[0], 20.0), true), Beat::Away);
    assert_eq!(up_cut.standing(), Standing::CutOff);
    cut.store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(up_cut.beat(at(&ids[0], 30.0), true), Beat::Kept);
    assert_eq!(resume(up.service(), &ids[0]), Some(30.0));

    cut.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(up_cut.beat(at(&ids[0], 40.0), true), Beat::Away);
    down.take_over();
    down.beat(at(&ids[1], 5.0), true);
    cut.store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        up_cut.beat(at(&ids[0], 50.0), true),
        Beat::Replaced("downstairs".into())
    );
    // Nothing of what it played alone was written.
    assert_eq!(resume(down.service(), &ids[0]), Some(30.0));
}

#[test]
fn with_no_service_play_waits_for_a_choice() {
    let alone = Device::new(Arc::new(Service::new(
        "http://127.0.0.1:9",
        Box::new(|| Ok(None)),
    )));
    assert_eq!(alone.open(), Standing::Away);
    assert_eq!(alone.play(), Play::Away);
    assert_eq!(alone.standing(), Standing::Away);
}

fn watched(show: &str, episode: &str) -> Value {
    json!({"kind": "watched", "show_id": show, "episode_id": episode, "playlist": "p",
           "watched_at": "2026-12-24T20:00:00Z"})
}

fn is_watched(s: &Service, episode: &str) -> bool {
    let shows: Vec<Value> = s.call("all_shows", ()).unwrap();
    let mut episodes = shows.iter().flat_map(|s| s["episodes"].as_array().unwrap());
    let found = episodes.find(|e| e["id"] == episode).unwrap();
    !found["watched_at"].is_null()
}

fn show_of(s: &Service) -> String {
    let shows: Vec<Value> = s.call("all_shows", ()).unwrap();
    shows[0]["id"].as_str().unwrap().to_string()
}

fn now(s: &Service) -> Now {
    s.post("/now", &Value::Null).unwrap()
}

#[test]
fn a_phone_away_comes_home_by_itself_only_if_home_has_not_moved() {
    let home = home();
    let (pc, phone) = (home.service("pc"), home.service("phone"));
    lead(&pc, "play");
    let ids = round(&pc);
    let term = pc.term();
    report(&pc, term, &ids[0], 40.0);
    let left = now(&phone).version;
    let show = show_of(&pc);

    // The computer still plays: nothing is written, though no place changed.
    let send = |body: Value| -> Marked { phone.post("/marks", &body).unwrap() };
    let mine = json!({"by": "unmoved", "version": left, "entries": [watched(&show, &ids[0])],
        "place": {"playlist": "p", "episode_id": ids[1], "position": 70.0}});
    assert!(matches!(send(mine.clone()), Marked::MovedOn { .. }));
    assert!(!is_watched(&pc, &ids[0]));

    let _: Value = pc.post("/lead", &json!({"ask": "close", "term": term})).unwrap();
    assert!(matches!(send(mine.clone()), Marked::Added { .. }));
    assert!(is_watched(&pc, &ids[0]));
    let place = now(&pc).place.unwrap();
    assert_eq!((place.episode_id, place.position), (ids[1].clone(), 70.0));
    assert!(!now(&pc).playing);

    // The same again, as after an answer that never came: home is past `left` now.
    assert!(matches!(send(mine), Marked::MovedOn { .. }));
}

#[test]
fn what_is_chosen_for_a_phone_home_moved_on_from_is_what_happens() {
    let home = home();
    let (pc, phone) = (home.service("pc"), home.service("phone"));
    lead(&pc, "play");
    let ids = round(&pc);
    report(&pc, pc.term(), &ids[1], 40.0);
    let show = show_of(&pc);
    let place = json!({"playlist": "p", "episode_id": ids[1], "position": 70.0});

    let kept: Marked = phone
        .post("/marks", &json!({"by": "add_watched", "place": place, "entries": [
            watched(&show, &ids[0]),
            {"kind": "stopped", "show_id": show, "episode_id": ids[1], "playlist": "p",
             "position": 70.0, "stopped_at": "2026-12-24T21:00:00Z"},
        ]}))
        .unwrap();
    assert!(matches!(kept, Marked::Added { .. }));
    assert!(is_watched(&pc, &ids[0]));
    assert_eq!(resume(&pc, &ids[1]), Some(40.0));
    assert_eq!(now(&pc).leader.as_deref(), Some("pc"));

    let moved: Marked = phone
        .post("/marks", &json!({"by": "use_this_spot", "place": place, "entries": []}))
        .unwrap();
    assert!(matches!(moved, Marked::Added { .. }));
    assert_eq!(resume(&pc, &ids[1]), Some(70.0));
    assert_eq!(now(&pc).leader.as_deref(), Some("phone"));
    assert!(!now(&pc).playing);
}

#[test]
fn a_leading_phone_marks_and_a_replaced_one_does_not() {
    let home = home();
    let (pc, phone) = (home.service("pc"), home.service("phone"));
    lead(&pc, "open");
    let ids = round(&pc);
    let show = show_of(&pc);
    lead(&phone, "play");
    let mark = |episode: &str| -> Marked {
        phone
            .post("/marks", &json!({"by": "term", "term": phone.term(), "entries": [watched(&show, episode)],
                "round": [[ids[1], show, 0, "pending"]],
                "place": {"playlist": "p", "episode_id": ids[1], "position": 0.0}}))
            .unwrap()
    };
    assert!(matches!(mark(&ids[0]), Marked::Added { .. }));
    assert!(now(&pc).playing);
    lead(&pc, "take_over");
    assert!(matches!(mark(&ids[1]), Marked::MovedOn { .. }));
    assert!(!is_watched(&pc, &ids[1]));
}

#[test]
fn a_copy_of_the_library_is_whole() {
    let home = home();
    let pc = home.service("pc");
    lead(&pc, "play");
    round(&pc);
    let take = |token: &str| {
        ureq::get(format!("{}/library", home.address))
            .header("Authorization", token)
            .call()
    };
    let bytes = take("Bearer phone").unwrap().body_mut().read_to_vec().unwrap();
    let file = home._dir.path().join("copy.db");
    std::fs::write(&file, bytes).unwrap();
    let copy = Replica::open_read_only(file.to_str().unwrap()).unwrap();
    copy.quick_check().unwrap();
    assert_eq!(copy.all_shows().unwrap()[0].episodes.len(), 2);
    assert!(take("").is_err());
}
