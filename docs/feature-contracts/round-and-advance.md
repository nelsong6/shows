# Feature Contract: Round Selection + Advance

The round-robin playback loop is implemented by the Rust desktop engine over the
authoritative NAS SQLite database. This document is the contract that engine
satisfies. Implementations must preserve every invariant below; new behavior
must extend this contract, not contradict it.

Advance *timing* — when an episode becomes watched — is governed by [Advance timing (per-episode)](#advance-timing-per-episode) below.

The shape comes from glimmung's pattern of [feature contracts as durable artifacts](https://github.com/romaine-life/glimmung/blob/main/docs/feature-contracts) — a future agent (or future-you) should be able to reason about the system from this doc without re-reading the implementation.

## Invariants

### I1. Deterministic round order

For the same set of `(show.id, first-unwatched relative_path, show.root_path)` tuples across the active shows, `engine.next_round` returns the same ordering every call.

Mechanism: each candidate's sort key is

```text
uint32(first 4 hex chars of SHA-256(UTF-8(root_path + "\" + relative_path)))
```

Ties (vanishingly rare with a 32-bit key over ~40 shows) break by ascending `episode_id`.

This is the same hash function `play_ordered_show.ps1` used in the legacy PowerShell (`core/src/ordering.rs` reproduces it bit-for-bit). The order is a pure function of the current unwatched set, so two calls against the same replica state are byte-identical — advances change that state per-episode (see A1).

### I2. Advance is atomic per call

A single advance (`engine.advance`, persisted by `replica.advance` in one SQLite transaction) either:

- Marks every supplied `(show_id, episode_id)` watched, appends a `watch_history` row per newly-watched episode, and tombstones any show whose queue is now empty, unless it is kept when finished (K1) — **or**
- Leaves the replica unchanged.

There is no partial-success state. The per-show fan-out is committed as one transaction; a failure rolls back with no observable mutation.

### I3. Advance is idempotent on re-played episodes

Advancing an already-watched `(show_id, episode_id)` is a no-op for that entry — `engine.advance` skips any episode whose `watched_at` is already set — so the returned newly-watched count reflects only freshly-watched episodes. Re-applying the same advance is therefore safe: a sync replayed after a crash, or the same episode reached twice, changes nothing the second time. The one thing a skip still writes on an already-watched episode is its spot (P2), and writing the same spot again changes nothing either.

### I4. Tombstoned shows do not appear in subsequent rounds

`engine.next_round` skips shows whose `removed_at` is set (`replica.active_shows` selects `WHERE removed_at IS NULL`). Once a show is tombstoned by an advance, the next round excludes it. A show kept when finished (K1) is never tombstoned by an advance or by marking it watched. The show row + its episodes + its `watch_history` rows remain queryable forever — only the active-set filter changes.

### I5. New episodes appended to an active show appear in the next round

Appending episodes — `replica.add_episodes`, or a folder rescan via `core/src/scan.rs` — gives each new episode `position = max(position) + 1`. Since the round picks the lowest-`position` episode with `watched_at IS NULL`, newly-appended episodes only become "next" after all earlier-position unwatched episodes are watched. New episodes never jump the queue.

A show's bonus material is not episodes. The scan (`scan::scan_episodes`) skips extras folders by Jellyfin's names (Behind the Scenes, Clips, Deleted Scenes, Extras, Featurettes, Interviews, Other, Sample, Samples, Scenes, Shorts, Trailers) and Specials, and a rescan removes episodes already stored from such a folder, with their round entries. Their watch history stays.

### K1. A show kept when finished stays on its playlist

A show listed in `shows_kept_when_finished` (Movies) is not tombstoned when its last unwatched episode is watched. It stays on its playlist with nothing to offer, so `engine.next_round` leaves it out of rounds (`first_unwatched` is empty) until it has an unwatched episode again. It is still on exactly one playlist and moves like any other show.

### K2. A kept show takes in new files before a round is drawn

Before a new round is drawn for a playlist (`runner.take_in_new_files`), each kept show on it scans its folder and adds the files it doesn't have, after its last episode (`replica.take_in_new_files`), so a film dropped into `S:\Jellyfin\Movies` joins the next round without a rescan. Nothing already stored moves or goes, and an unreachable folder adds nothing. The scan (`scan::scan_show`) leaves out any folder that is another show's root, so Chuck Norris Collection inside Movies stays its own show; the app's rescans and new-episode detection leave those folders out the same way.

### I6. Round size never exceeds the count of active shows

One episode per active show per round. This is structural, not a soft limit — `engine.next_round` takes exactly one `first_unwatched(show.episodes)` per active show. Two episodes from the same show in one round would violate the round-robin meaning of the feature.

### I7. Advance accepts any non-empty subset of the round (per-episode skip)

An advance need not cover the *entire* round — a single `(show_id, episode_id)` is valid, and each entry is marked watched independently (the count reflects only the newly-watched, per I3). Advancing one entry is the **per-episode skip**: "I'm done with this one, move that show forward now," without waiting for the rest of the round. On the desktop this is the `n` control (`runner.skip`), which records the current episode as watched and then jumps mpv forward; the jump never happens with the mark unrecorded. (Natural advance — A1 — is the same one-entry operation, triggered by an episode's EOF rather than by the user.)

The skip marks the episode **watched** (a `watch_history` row is written; the show offers its next-lowest-position unwatched episode next). To move past an episode *without* counting it watched, use defer (below). On an episode that won't open (A2) nothing was watched, so the skip marks nothing: the entry becomes `"deferred"`, this round is done with it, and the next round offers the same episode again.

A skip keeps the episode's spot: the playback position it was pressed at becomes the episode's `resume_pos`, so going back to it (previous, or Play Show on its show) carries on from there rather than from the start (P2). The spot travels in the watched mark itself (`PendingWatch.resume_pos`), so it lands with the mark, in the same transaction, during an outage too (O2). A skip in the first second records no spot, and the episode replays from the start.

## Track choices

- **T1. Track choices belong to the show.** Choosing a subtitle or audio track, or turning subtitles off, is saved with the episode playing. An episode with no choice of its own loads with the latest one made on any episode of its show, on any computer; an episode with its own keeps it. Subtitles and audio are decided separately. Other shows are unaffected. The choice is the file's track number, or `no`; a file without that track plays its default.

## Failure modes

The NAS SQLite database is authoritative and is opened directly by every app.
There is no local database replica, dirty-row preference, push, pull, or merge.
The only local write paths are the pending lists of watched marks and leaves
under [Database outages](#database-outages). The phone is the one client that can't
open the database: it plays from a read-only snapshot
([Trip](#trip-rounds-on-the-phone)), and its marks come home through the
[inbox](#inbox-the-phones-marks).

### Authoritative database ordering

- Every state mutation commits to the shared database before the control returns,
  except a watched mark or a leave during an outage, which waits in its pending
  list.
- SQLite serializes competing writers. If two apps update the same field, the
  last committed statement is the visible value.
- Reads are never served from an independently-owned database copy. An edit made
  by another app is visible on the next read.
- A database revision is incremented by triggers for library, history, queue,
  and playback-preference changes. Each app watches that revision and refreshes
  its status subscribers when another connection commits.
- An already-loaded in-memory round remains immutable under M1. External edits
  affect the next database read or round boundary; they do not restructure the
  playlist currently handed to mpv.
- **Catch up** (the palette command, `runner.reload_round`, `POST /round/reload`)
  is that read on demand: it drops the loaded round without saving its position
  and reads the playlist's round again, so it resumes at the `"playing"` entry and
  resume position another computer left (M3). It also wakes a runner waiting with
  nothing to play (L4), marks nothing watched, and needs the database: offline it
  answers 503 `database_unavailable` and the loaded round plays on.
- A computer's place is one fact: the periodic save and the save on close write
  the current episode as the round's `"playing"` entry (M3) and its resume
  position in one transaction, so the two never disagree in the database. They
  write only when this computer's playback has moved from the position it last
  wrote or read, so an idle or paused window never puts its stale place back
  over another computer's progress.
- The local media-file cache remains disposable. It does not contain library or
  watch-state authority.
- Each playlist's round is cached in its own folder of the watching cache, so
  playlists' caches never affect one another. Loading a round deletes the
  other files in its playlist's folder (keeping a round file's part-done
  copy), so a playlist switched away from keeps what it had copied. A folder
  whose playlist no longer exists is deleted. See "The watching cache".

- **Empty playlist (no active shows)**: `engine.next_round` returns `[]`; the runner treats the playlist as drained and waits until another playlist is chosen (L4).
- **Database unreachable**: see [Database outages](#database-outages). Previously cached media is not treated as database state.
- **Crash mid-round**: per-episode advances already committed on EOF remain watched; an unfinished episode remains unwatched.

### The watching cache

Playback reads an episode from the local watching cache (`D:\Downloads\Watching\<playlist>`) when it is there, and from the NAS while it isn't. It never waits for a whole round to copy, and waits for an episode's own copy only when the NAS can't be played from.

- **C1. A load opens at once from wherever the episode can be played.** The player holds each episode's load (mpv's `on_load` hook) only while that is settled, on a thread of the load's own, so it waits on no copy:
  - Whole in the cache: the copy here. Its size is checked against the NAS's for at most a second. That it was there earlier counts for nothing: the disk is looked at again at every load, and for the window's files whenever playback moves, and a copy that is gone stops playback (C13).
  - Not whole, and the NAS fast enough: the NAS's file, at once. No "Copying" card shows.
  - Not whole, and the link too slow: the load waits for its copy, as the card says. "Fast enough" is measured by reading up to 4 MB for up to a second, and means the whole file could be delivered in 10 minutes (over twice an average 22-minute episode's rate, over four times a 45-minute one's), capped at 16 MB/s, the most any video needs. The 13 MB/s once measured away from home is enough for any episode up to about 7.8 GB.
  - Not on the NAS though it answers: let go at once, and playback stops on it, saying so (A2).
- **C2. The copier works ahead in play order.** A background copier copies, in order: the episode a load is waiting on, then the window (the episode playing and the four after it, in list order), then only checks the rest of the round, so the overlay can show which are here. Near the round's end the window carries on into the next round (SHOWS-38), so the round's end plays from here too. The next round is projected when a round loads, from the library with every entry of the loaded round counted watched; it is only a copy target, never saved, so a projection a defer or a library change makes wrong costs a copy and nothing else, and the real next round is still computed when this one ends. Its files are kept when the cache is pruned. A copy goes on only while its episode is wanted: the one a load waits on, or in the window while no load waits on another. Playback moving past it, a load waiting on another episode, or another round loading stops it at its next 4 MB chunk, its `.partial` kept; an episode playback has passed gets no priority at all and is never deleted for it (Nelson, 2026-12-05: "skipping shouldn't mean you have to wait if the user has indicated they aren't going to watch it"; kb `shows-skip-never-waits-on-passed-copy`). A window copy stopped for a waiting load carries on from its `.partial` once that load has its file.
- **C3. A file under its own name is whole.** A copy goes to `<file>.partial` and is renamed into place when complete; a cut-short copy carries on from where it stopped. A cached file whose size differs from the NAS's is copied again; with the NAS away, any cached file plays.
- **C4. Navigation never waits on a copy, or a NAS, it has left.** A read the NAS never answers ends the moment playback leaves its episode. Skip, previous, Play Show and a new round let a held load go as soon as mpv is asked for another entry; mpv then abandons that load without an error, and the copier is told in the same step, so nothing waits on it and its copy stops (C2). A load is handed to the copier and dropped under one lock, so navigation can never drop a load the copier is about to be told of.
- **C5. The NAS is asked again until it answers.** While it is away, a load whose episode isn't here shows why and is tried again every 10 seconds, and a failed copy is too; skipping past it works meanwhile.
- **C6. Progress is visible.** `file_copy` and `file_sync` on the status feed ([desktop-status.md](desktop-status.md)) carry the copy's progress, the waiting load and each file's state.
- **C7. A round opens only its start.** A round goes to mpv as one list with its starting entry (mpv's `playlist-start`), so the first load is that entry; no other entry is opened first and left.
- **C8. An episode playing from the NAS is copied while it plays, and plays from its copy as far as that has got.** The player reads it through `core/src/direct.rs`, which takes each byte from the copy here if it has it and from the NAS if not. A copy runs many times faster than playback, so the two soon stop competing for the NAS. Until then playback goes first: nothing is copied while a load is being settled, nor while the episode playing from the NAS has less than 10 seconds read ahead.
- **C9. A NAS that goes away is never the end of an episode.** Reading goes on through what was copied, then stands still and asks again every second, so the episode is never cut short and marked watched (A1). It carries on by itself when the NAS answers.
- **C10. Playback that can't keep up goes back to waiting.** Once playback from the NAS has stood still for 5 seconds in all, opening it included, the episode is loaded again and waits for its copy, then goes on from the same spot; it plays from the NAS again only after another entry has been loaded. That is not leaving the episode: it stays the playing entry at that spot, and no leave is recorded (LV1).
- **C11. An episode has one name.** Wherever its bytes come from, mpv's playlist, its `path` and the status feed carry the episode's path in the cache, so its resume position, watched mark, tracks and pruning never depend on where it is played from. Only `stream-open-filename` differs, for that one opening.

- **C12. The cache folder is given, never found.** The runner deletes files in its cache folder, so `Runner::new` takes the folder as an argument and `core` has no default for it; only the installed player (`desktop/src/main.rs`) names the real one. Every removal that fails is logged.

- **C13. A downloaded file that is gone stops playback.** Shows records each file it has downloaded (`downloads.jsonl` beside its log, outside the cache folder) and takes it off the record before deleting it, so a recorded file that isn't there was deleted by something else, whether Shows was open or not. Such an episode is not downloaded again and not played from the NAS. When its turn comes playback stops on it (A2), and the whole screen says its downloaded file is gone, how many more of the round's are, and where it was; before that it is a red alert on the dashboard and an error in the log. Only a person goes on: Play gets that one episode from the NAS again, skip leaves it unwatched. An episode never downloaded isn't this, and plays as C1 says (Nelson, 2026-12-27: "it needs to stop, it needs to tell me").

### Database outages

The Shows service holds the database ([one leader](one-leader.md)), and a player reaches it over the network. An outage is routine, and watching continues through it. Below, "the database" is the service as a player sees it, and what waited lands only while this device still leads (L10).

- **O1. A database failure never crashes anything.** Every `Replica` call returns its error. A failed connection is replaced once straight away; if that fails too, the database is unreachable and every call fails at once, without waiting on the network, until `Replica::revision` reconnects. A reconnection never creates the file: a missing database is a failure, not an empty library.
- **O2. Every watched mark goes through the pending list.** `runner.record_watched` durably appends the mark, with a skip's spot (I7), to `pending-watches-<database hash>.jsonl` in `%APPDATA%\shows`, then it is applied to the database at once if possible. There is one path, reachable or not. A list that can't be written is the only way a mark fails, and then a skip reports the failure and playback stays put.
- **O3. Marks land when the database returns.** The revision watcher notices within its two-second poll, applies the list oldest first with each mark's original time, and restores the `playing` entry (M3). A mark applied twice changes nothing (I3), so a crash mid-replay is safe, and two computers that watched the same episode offline end with one watch.
- **O4. Drift between computers reconciles on return, and need not be perfect.** Each computer keeps playing its loaded round. If both play the same episode, I3 settles it. Anything else drift produces, such as another computer starting a new round meanwhile, is accepted.
- **O5. A round boundary waits.** A loaded round plays on from what is in the local cache (an episode not yet copied needs the NAS; see "The watching cache"), but the next round can only come from the database, and waiting marks land before it is picked: this computer's pending list, then the phone's inbox (N6). The runner holds in `fetching` with the message "waiting for home", and starts again when it returns. A failed read is never read as an empty playlist: `drained` means the database said so. The same hold covers starting the app with the NAS down.
- **O6. Everything else fails explicitly.** Skip, previous and Play Show work offline; Play Show navigates the loaded round. Defer and the library routes answer 503 `database_unavailable` with a message. A file loaded offline plays from the start with default tracks, a changed track or volume applies but isn't saved, and resume positions aren't saved until the database returns.
- **O7. The outage is visible.** `database.reachable`, `database.error`, `database.pending_watches` and `database.pending_leaves` are on the status feed, the overlay shows an alert, and the player shows a message on the video when the database goes and when it returns. See [desktop-status.md](desktop-status.md).
- **O8. Leaves wait like marks.** A leave during an outage waits in `pending-leaves-<database hash>.jsonl` beside the marks' list and lands, with the time it happened, when the database returns (LV4).

#### Inbox: the phone's marks

The phone is away from the NAS for days at a time, so its marks wait on the phone
and come home as files on the NAS that every desktop applies. This is a change to
O5 and to AGENTS.md's "no local database replica" rule: beside the pending list,
the inbox is the one other way a write reaches the database late, and it carries
only `watched` and `stopped` lines. `core/src/inbox.rs` owns the format and the
applying; the phone ([Trip](#trip-rounds-on-the-phone)) writes it.

- **N1. One file per send.** The phone writes each send as one file in `\\NelsonNAS\files\shows-phone\inbox\`, named `phone-<UTC yyyyMMddTHHmmssZ>-<uuid>.jsonl` (`inbox::file_name`), under that name plus `.part` until its last line is in, then renamed. A desktop applies only complete `.jsonl` files and leaves everything else in the folder alone.
- **N2. One entry per line, tagged by `kind`.** `{"kind":"watched","show_id":…,"episode_id":…,"playlist":…,"watched_at":"<RFC 3339>"}`, with `"resume_pos":<seconds>` too when a skip left a spot (I7), or `{"kind":"stopped","show_id":…,"episode_id":…,"playlist":…,"position":<seconds>,"stopped_at":"<RFC 3339>"}`. The IDs are set, the times are RFC 3339, and a position is a finite number of seconds, at least 0. `inbox::write_line` refuses any line `inbox::parse` would refuse.
- **N3. A watched line lands as a pending watch does.** It goes through the same `PendingWatch::commit` the pending list uses: the episode's round entry becomes `watched`, then the advance (I2) marks the episode with the line's own time in UTC, writes its history row and tombstones a show it emptied. An episode already watched stays as it was (I3).
- **N4. A stop point lands only on an unwatched episode.** A `stopped` line sets the episode's resume position if the episode is still unwatched, checked and written in one transaction (`Replica::set_resume_if_unwatched`); otherwise it is dropped and logged. It moves no computer's `playing` entry (M3).
- **N5. A file goes only once all of it has landed.** Files apply oldest first, by name. A malformed line is logged and skipped, and the rest of its file applies. A file is deleted only after every good line in it committed; a failure (the database, reading the file, deleting it) stops the pass, and that file and every later one wait for the next. Nothing claims a file: two desktops may apply the same one, and a crash may replay one. A watched line applied again changes nothing (I3), and a stop point sets the same position again; if a computer moved that position in between, the phone's comes back, which O4 accepts.
- **N6. Every desktop applies the inbox.** Each applies `shows-phone\inbox` in the shared database's folder (`SHOWS_PHONE_INBOX` overrides it) at startup before its first round, at every round boundary after its own pending list (O5), and at each look of the revision watcher (O3) while the database is reachable. A missing folder holds nothing. With no desktop running the files wait, and the next one to start applies them before it picks a round. A failing inbox never holds playback: only the database does (O5).
- **N7. The inbox is visible.** Each applied file is logged with its counts. `database.inbox` on the status feed holds the files waiting, when this computer last applied one and why its last pass stopped, and the overlay shows an alert while that error stands. See [desktop-status.md](desktop-status.md). The phone keeps its own record of every send and whether it landed.

## Defer: swap a show's next pick

Defer (`runner.defer`, the `d` control) re-rolls **one** show's next-up episode without marking anything watched — "not this one right now, show me a different one." `engine.defer` moves the named episode to the back of that show's own queue (`position = max(position) + 1`); `watched_at` is untouched and **no `watch_history` row is written**.

Invariants:

- **D1. Defer changes only the named show.** Other shows' next picks are unaffected; round order (I1) is simply recomputed from the new positions.
- **D2. Defer never marks watched.** The deferred episode stays unwatched; it resurfaces as the show's pick once all its earlier-position unwatched episodes are watched or deferred past it. A show is never tombstoned by a defer.
- **D3. Defer targets an unwatched episode.** Deferring an already-watched or unknown episode is a no-op (`engine.defer` returns `False`; the runner logs it and does nothing). This keeps defer distinct from advance.

Defer is the **without-counting-it-watched** counterpart to the per-episode skip in I7.

## Previous: step back without watching

Previous (`runner.previous`, the `p` control) steps mpv back to the prior entry in the current round — pure navigation, the backward counterpart to the `n` skip. It issues `playlist-prev` *weak* (going back at the first entry is a no-op rather than ending playback); nothing is marked watched and no `watch_history` row is written.

Invariants:

- **P1. Previous never marks watched.** Stepping back is navigation only. If the revisited episode was already watched, replaying it to its natural end is a no-op by I3 — so back-and-forth navigation can neither double-advance nor skip an unwatched episode, and the round boundary (detected from playlist exhaustion, not an end-file tally) is unaffected.
- **P2. A finished episode replays from the start; a skipped one resumes where it was skipped.** A watched mark sets the episode's `resume_pos` to where playback left it (`replica.advance_at`'s `left_at`). A natural end clears it when it first marks the episode watched, so stepping back to a finished episode plays it from the start rather than its last saved position. A skip leaves it at the spot the skip was pressed at (I7), on an episode watched before too, so stepping back to it carries on from there. Every file load seeks to the episode's `resume_pos`, watched or not.

Previous is navigation; skip (I7) and defer (D1–D3) are the operations that change watched/queue state.

## Play Show: manual playback override

The desktop application is not a general-purpose media player; it is integrated with the round-robin playlist system from the ground up and never plays videos out of band. Because a round queue contains exactly one unwatched episode for every active show, any show eligible for playback is guaranteed to have its current episode present in the active round queue at a stable, fixed index.

Manual playback (`runner.play_episode`, triggered by the "Play Show" button in the frontend overlay) is strictly an in-playlist navigation shortcut.

Invariants:

- **M1. Round queue contents are immutable once decided.** The list of shows and episodes in a round, along with their relative play positions, is fixed at the start of the round. Clicking "Play Show" never prepends, inserts, or restructures the database queue. Nor does the library changing while a round is in progress: a show added or brought back, episodes added by a rescan, and new files in a kept show's folder (K2) all wait for the next round, which is drawn only once the saved round has no entry left to play (`runner.next_round_from_db`). A round in progress only ever loses entries: a show moved to another playlist (L5), or an episode removed as an extra (I5). Enforced by `library_changes_during_a_round_wait_for_the_next_round`.
- **M2. Manual play is pure navigation.** Selecting a show to play simply moves the player's active playlist position directly to the show's stable index in the player (`playlist-pos`).
- **M3. One entry is playing.** A round has at most one `"playing"` entry per playlist: the episode whose file loaded last, however playback got there (natural advance, skip, previous, defer or Play Show). A file that loads after the window has started closing is never it: closing stops every write of where playback is first, so a player shutting down can't move `"playing"` off an unfinished episode (SHOWS-38: on Dec 2 it moved off one as two computers closed for an update, and the round left the episode unwatched). A file load moves `"playing"` to its entry in one transaction, and each save of the place while playing keeps it there (see Failure modes). The entry a load marks is the one mpv reports at the load: its `playlist-pos` notification arrives only once mpv's event queue drains, so after a slow end of file it still names the finished entry; the entry it leaves returns to `"watched"` if its episode is watched, otherwise `"pending"`. A partial unique index on `round_queue` enforces it. Startup opens paused at the `"playing"` entry (the first and only load, C7) and its resume position, waiting for play, even when that episode is already watched, and falls back to the first `"pending"` entry. An episode that won't open (A2) is the `"playing"` entry too while playback stands on it, so a restart comes back to it. Watched status itself is untouched by navigation.

## Playlists

Every show belongs to one playlist (`shows.playlist`), and a round is drawn from one playlist. Each computer plays the playlist chosen on it, in the overlay's settings sidebar or with the remote's `select_playlist` command (`runner.select_playlist`, `POST /playlist` on the loopback listener). The choice is saved in `%APPDATA%\shows\playlist.txt`, so the TV and the desk can play different playlists. A computer that has never chosen plays the first playlist by name. A show moves to another playlist from its overview in the overlay (`/library/update`).

Invariants:

- **L1. Each playlist keeps its own round.** Starting a round replaces only that playlist's `round_queue` rows (`replica.save_round_queue`), so switching away and back resumes at the `"playing"` entry by M3. The same save drops any entry whose show has since moved to another playlist or left the library.
- **L2. A switch saves before it moves.** The choice is written before playback changes, and the current episode's resume position is saved; a choice that can't be written changes nothing and reports why. Only a playlist holding a show can be chosen, so selecting needs the database (O6).
- **L3. A switch reloads at once.** The loaded round is interrupted and the next round is read for the new playlist, as `/round/reload` does. Nothing is marked watched.
- **L4. Nothing to play waits for a switch.** A drained playlist, and a round that can't be read wait for another playlist to be chosen or a catch-up, not for a restart.
- **L5. A moved show leaves its old round.** A round being loaded skips entries whose show is no longer in that playlist.

## Leaves: where playback left each episode

Every time playback leaves an episode that loaded, one row is appended to the
`playback_leaves` table in the shared database (`shows.db`). It is there for
troubleshooting and for recovering a place a bug lost: an episode's
`resume_pos` is one value that other paths change (a natural end clears it,
each save of the place overwrites it, Mark Unwatched clears it), and the leaves
keep every place it was left.

| Column | What |
| --- | --- |
| `id` | The leave's own id (a UUID), so landing it twice adds one row. |
| `episode_id`, `show_id` | The episode left and its show. |
| `relative_path`, `playlist` | The episode's file within its show, and the playlist whose round it played in, as they were then. |
| `position`, `duration` | Seconds into the episode it was left at, and its length, when the player knew them. |
| `reason` | Why it was left (LV3). |
| `computer` | The computer it was playing on (`COMPUTERNAME`). |
| `left_at` | When, in UTC. |

Invariants:

- **LV1. One row per departure.** A row is written when the loaded file is left,
  and each load is left once: a stray end of file after a skip or defer adds
  nothing. Saving the place (the periodic save and the save on close) writes no
  row, so a long watch is one row however many saves it had. A file that failed
  to load was never playing and leaves no row.
- **LV2. Append-only.** Nothing in normal operation updates or deletes a row: the
  table's triggers refuse every `UPDATE` and every `DELETE` except the cap's
  (LV5). Mark Unwatched, a rescan's extras cleanup and removing a show leave the
  show's leaves in place. A leave doesn't move the shared revision, since nothing
  on screen reads it.
- **LV3. Every way playback leaves a loaded episode records its reason.** Each
  control records the position the player held when it was pressed.

  | `reason` | When | `position` |
  | --- | --- | --- |
  | `natural_end` | The file played to its end (A1). | Its length. |
  | `skip` | The `n` skip (I7), once its mark is recorded. | Where it was pressed. |
  | `previous` | The `p` step back (P1). At the round's first entry it does nothing and leaves nothing. | Where it was pressed. |
  | `play_show` | Play Show on another show in the round (M2). On the show already playing it leaves nothing. | Where it was pressed. |
  | `defer` | Defer (D1-D3), once the database took it. Offline it fails and leaves nothing. | Where it was pressed. |
  | `playlist_switch` | Another playlist chosen (L2). Choosing the playing one leaves nothing. | Where it was chosen. |
  | `round_reload` | Catch up (`/round/reload`). Offline it fails and leaves nothing. | Where it was pressed. |
  | `close` | The window closed, an update's close (`shows-desktop update`) included. | Where it closed. |
  | `player_error` | mpv ended the playing file with an error. | The last position mpv reported for it. |

- **LV4. A leave is kept through an outage and never holds playback.** Like a
  watched mark (O2), it is appended to the local `pending-leaves-<database hash>.jsonl`
  first, then applied at once if the database answers, otherwise when it
  returns (O3) or at the next start. If the local list can't be written the
  leave goes straight to the database; only when both fail is it lost, logged at
  error level. Playback moves on either way: a leave is a record, not a gate.
- **LV5. The table is capped at 3 GB, the oldest rows going first.** The cap is
  held as a row count, 6 million rows: 3 GB over 500 bytes a row, rounded up
  from 434 bytes measured with SQLite's `dbstat` over realistic rows, indexes
  included (the test `a_leave_row_takes_no_more_than_the_cap_assumes` fails if a
  row outgrows the assumption). The count is the span of the table's rowids,
  read from its index, and it is checked only when a new row's rowid is a
  multiple of 1000, inside that row's transaction, so no other write pays for it.
  Past the cap the oldest-landed rows are deleted, the one delete LV2 allows.
- **LV6. It is backed up with the database.** The table lives in `shows.db`
  itself, so nas-backup's nightly `shows` job (a SQLite `.backup` kept locally
  and on pCloud) copies it with everything else.

What records no leave: the app killed or crashing (the periodic save's
`resume_pos` is then the only place kept), and a file mpv reloads on its own.
A load that replaces a file whose leave wasn't recorded logs a warning naming
it, so a path missing from LV3 shows in the log.

## Trip: rounds on the phone

The phone ([nelsong6/shows-phone](https://git.home.romaine.life/nelsong6/shows-phone)) plays
shows away from home, where it can't reach the database. This section is a change to O5
and to AGENTS.md's "no local database replica" rule: the phone carries a read-only
snapshot of the database and plays its rounds from that, and nothing it does goes home
but the `watched` and `stopped` lines of the [inbox](#inbox-the-phones-marks).
`core/src/trip.rs` computes the rounds; the phone's JNI crate calls it, pinned to a
revision of this repository.

Invariants:

- **T1. The snapshot is read, never written.** It is a byte copy of the database taken at home, accepted only when the file's size and last-write time are unchanged across the copy and `PRAGMA quick_check` passes. `Trip::open` opens it read-only (`Replica::open_read_only`), without applying the schema; a missing file, or one that isn't a shows database, is an error. It is never written back and never preferred over the database: each visit home replaces it.
- **T2. One engine.** The phone's rounds come from the desktop's engine: `engine::next_round` (I1, I6), `engine::advance` for each simulated watch (so a show it empties is tombstoned, I4), and the runner's resume rule, `engine::resume_index` (M3). The phone has no ordering of its own.
- **T3. Round 0 is the snapshot's current round.** It is what is left of the playlist's saved round from where a desktop would resume it, less every episode watched since, or the engine's next round when that round is finished. Its entries are fixed, as a loaded round's are (M1): a mark on the phone takes an entry out of it and never brings that show's next episode in.
- **T4. The phone's marks count as watched.** Episodes the phone marked watched, landed or not, count as watched in every round: they leave round 0, and when they finish it, round 0 is the round after. Each later round is the one the engine picks once every entry of the rounds before it, and every mark of the phone's, is watched. A natural end (A1, A2) and a skip (I7) are the phone's marks.
- **T5. Rounds are bounded.** `Trip::rounds` takes the most rounds wanted and returns fewer when the playlist runs out. A tombstoned show is never in a trip (I4), round 0 included, where a desktop's loaded round keeps an entry whose show was removed mid-round (M1). A show moved to another playlist leaves the saved round (L5).
- **T6. The phone's controls.** Natural advance (A1, A2), skip (I7) and previous (P1) work on the phone; defer is refused there, since it needs the database (O6). The phone's `playing` place (M3) is its own and moves no computer's.
- **T7. The phone agrees with the desktop.** For the same database, the rounds the phone computes are the rounds a desktop plays once the phone's marks have landed through the inbox. A desktop playing the same playlist at home meanwhile is drift, settled as O4 settles it. Locked by `the_phones_rounds_are_the_ones_the_desktop_plays_once_its_marks_land` in `core/src/runner.rs`.

## Advance timing (per-episode)

The invariants above govern *what* a round is and *what* an advance does. This section governs *when* an advance happens on the desktop engine.

### A1. Advance is per-episode, at each episode's natural end

The desktop queues a whole round into mpv but advances **one episode at a time**: the moment a file plays to its natural end (mpv `end-file` with reason `EOF`), exactly that episode is marked watched in the replica — then a `watch_history` row is appended and the show is tombstoned if its queue is now empty (I5). It does **not** wait for the round to finish.

Consequence: closing the app partway through a round keeps precisely the episodes you watched and loses nothing. The next round is recomputed from the updated watched-state and resumes with what you haven't seen. This *supersedes* the old "re-fetching mid-round returns the byte-identical round" reading of I1 — re-fetching now reflects the per-episode advances, which is the stronger crash-survival guarantee (you resume at the next unwatched episode rather than replaying the whole round).

### A2. Only a watched episode advances

An episode advances **only** on a natural end (A1) or an explicit skip (I7). Every other way a file can end leaves it unwatched — a non-watch is never recorded as a watch:

- **Load failure** (`end-file` reason `ERROR`): playback stops on an episode whose file can't be opened, or that breaks off in an error. It is never marked watched, and nothing after it plays, at a round's last entry too. The player is paused there, so Play is what every control offers; moving on plays on if it was playing. The screen says why and what to press, names the show when asked (`w`, desktop-shell.md), and stays until playback leaves the episode; the log has the reason, both paths and mpv's own errors. Only a person moves it: Play, or Play Show on that show, tries it again (from where it broke off, if it had played); skip moves on and leaves it unwatched (I7); previous, Play Show on another show and defer work as ever. Nothing is tried again by itself. mpv would go to the next entry, so the player sends it back and holds the load (`player.stand_on_failed`). A NAS that is away is not this: that load waits (C5, C9). On 2026-12-24 four episodes whose copies had been deleted were passed over in under a second, unseen.
- **Defer** (D1–D3) and **closing mid-episode**: the forced or early end isn't an `EOF`, so the episode stays the show's next pick (defer also bumps its position to the back of the queue).

This is the invariant the user's model turns on ("if I finished the Simpsons but missed Malcolm, don't make me re-watch the Simpsons, and don't skip Malcolm"). Mechanism: `desktop/src/player.rs` reports a natural end only on the `EOF` reason, and `runner.on_natural_end` advances the playing entry. Locked by `playback_stands_on_a_file_that_wont_open_and_only_a_person_moves_it` against the real mpv, and `an_episode_that_wont_open_reaches_the_screen_and_stays_until_a_person_skips_it` from mpv to the alert.

## Out of scope (today)

- Weighted or biased shuffles (e.g. "show I haven't watched in longest first"). Order remains the pure deterministic hash.

Adding anything here is a contract amendment — write a new section above first, then implement.

## Observability

**Desktop** — the engine's live state is the control server's `GET /status/stream` Server-Sent Events feed (current round, now-playing/up-next, playback, and sync online/pending), with `GET /status` retained as an on-demand snapshot and `/health` + `/shows` for explicit reads. The overlay's normal live path is event-driven from runner/window/mpv/sync notifications, not browser polling. See `desktop/src/webserver.rs`.
