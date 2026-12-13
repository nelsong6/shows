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

This is the same hash function `play_ordered_show.ps1` used in the legacy PowerShell (`shows/ordering.py` reproduces it bit-for-bit). The order is a pure function of the current unwatched set, so two calls against the same replica state are byte-identical — advances change that state per-episode (see A1).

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

Appending episodes — `replica.add_episodes`, or a folder rescan via `shows/scan.py` — gives each new episode `position = max(position) + 1`. Since the round picks the lowest-`position` episode with `watched_at IS NULL`, newly-appended episodes only become "next" after all earlier-position unwatched episodes are watched. New episodes never jump the queue.

A show's bonus material is not episodes. The scan (`scan::scan_episodes`) skips extras folders by Jellyfin's names (Behind the Scenes, Clips, Deleted Scenes, Extras, Featurettes, Interviews, Other, Sample, Samples, Scenes, Shorts, Trailers) and Specials, and a rescan removes episodes already stored from such a folder, with their round entries. Their watch history stays.

### K1. A show kept when finished stays on its playlist

A show listed in `shows_kept_when_finished` (Movies) is not tombstoned when its last unwatched episode is watched. It stays on its playlist with nothing to offer, so `engine.next_round` leaves it out of rounds (`first_unwatched` is empty) until it has an unwatched episode again. It is still on exactly one playlist and moves like any other show.

### K2. A kept show takes in new files before a round is drawn

Before a new round is drawn for a playlist (`runner.take_in_new_files`), each kept show on it scans its folder and adds the files it doesn't have, after its last episode (`replica.take_in_new_files`), so a film dropped into `S:\Jellyfin\Movies` joins the next round without a rescan. Nothing already stored moves or goes, and an unreachable folder adds nothing. The scan (`scan::scan_show`) leaves out any folder that is another show's root, so Chuck Norris Collection inside Movies stays its own show; the app's rescans and new-episode detection leave those folders out the same way.

### I6. Round size never exceeds the count of active shows

One episode per active show per round. This is structural, not a soft limit — `engine.next_round` takes exactly one `first_unwatched(show.episodes)` per active show. Two episodes from the same show in one round would violate the round-robin meaning of the feature.

### I7. Advance accepts any non-empty subset of the round (per-episode skip)

An advance need not cover the *entire* round — a single `(show_id, episode_id)` is valid, and each entry is marked watched independently (the count reflects only the newly-watched, per I3). Advancing one entry is the **per-episode skip**: "I'm done with this one, move that show forward now," without waiting for the rest of the round. On the desktop this is the `n` control (`runner.skip`), which records the current episode as watched and then jumps mpv forward; the jump never happens with the mark unrecorded. (Natural advance — A1 — is the same one-entry operation, triggered by an episode's EOF rather than by the user.)

The skip marks the episode **watched** (a `watch_history` row is written; the show offers its next-lowest-position unwatched episode next). To move past an episode *without* counting it watched, use defer (below).

A skip keeps the episode's spot: the playback position it was pressed at becomes the episode's `resume_pos`, so going back to it (previous, or Play Show on its show) carries on from there rather than from the start (P2). The spot travels in the watched mark itself (`PendingWatch.resume_pos`), so it lands with the mark, in the same transaction, during an outage too (O2). A skip in the first second records no spot, and the episode replays from the start.

## Failure modes

The NAS SQLite database is authoritative and is opened directly by every app.
There is no local database replica, dirty-row preference, push, pull, or merge.
The only local write paths are the pending lists of watched marks and leaves
under [Database outages](#database-outages).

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

Playback reads every episode from the local watching cache (`D:\Downloads\Watching\<playlist>`), never from the NAS, and never waits for a whole round to copy.

- **C1. A load waits for its own file only.** The player holds each episode's load (mpv's `on_load` hook) until its file is whole in the cache, then opens it. A file already there opens at once; a file the NAS doesn't have is let go at once and fails to open as before.
- **C2. The copier works ahead in play order.** A background copier copies, in order: the episode a load is waiting on, then the window (the episode playing and the four after it, in list order), then only checks the rest of the round, so the overlay can show which are here. Near the round's end the window carries on into the next round (SHOWS-38), so the round's end never waits on a copy. The next round is projected when a round loads, from the library with every entry of the loaded round counted watched; it is only a copy target, never saved, so a projection a defer or a library change makes wrong costs a copy and nothing else, and the real next round is still computed when this one ends. Its files are kept when the cache is pruned. A copy goes on only while its episode is wanted: the one a load waits on, or in the window while no load waits on another. Playback moving past it, a load waiting on another episode, or another round loading stops it at its next 4 MB chunk, its `.partial` kept; an episode playback has passed gets no priority at all and is never deleted for it (Nelson, 2026-12-05: "skipping shouldn't mean you have to wait if the user has indicated they aren't going to watch it"; kb `shows-skip-never-waits-on-passed-copy`). A window copy stopped for a waiting load carries on from its `.partial` once that load has its file.
- **C3. A file under its own name is whole.** A copy goes to `<file>.partial` and is renamed into place when complete; a cut-short copy carries on from where it stopped. A cached file whose size differs from the NAS's is copied again; with the NAS away, any cached file plays.
- **C4. Navigation never waits on a copy it has left.** Skip, previous, Play Show and a new round let a held load go as soon as mpv is asked for another entry; mpv then abandons that load without an error, and the copier is told in the same step, so nothing waits on it and its copy stops (C2). A load is handed to the copier and dropped under one lock, so navigation can never drop a load the copier is about to be told of.
- **C5. A failed copy is retried.** While the NAS is away a waiting load shows why and is tried again every 10 seconds; skipping past it works meanwhile.
- **C6. Progress is visible.** `file_copy` and `file_sync` on the status feed ([desktop-status.md](desktop-status.md)) carry the copy's progress, the waiting load and each file's state.
- **C7. A round opens only its start.** A round goes to mpv as one list with its starting entry (mpv's `playlist-start`), so the first load is that entry; no other entry is opened first and left.

### Database outages

The database is on a network share, and Windows gives up an open file's handle for good when its SMB session drops, so a connection held through an outage fails forever while a new one works at once. An outage is routine, and watching continues through it.

- **O1. A database failure never crashes anything.** Every `Replica` call returns its error. A failed connection is replaced once straight away; if that fails too, the database is unreachable and every call fails at once, without waiting on the network, until `Replica::revision` reconnects. A reconnection never creates the file: a missing database is a failure, not an empty library.
- **O2. Every watched mark goes through the pending list.** `runner.record_watched` durably appends the mark, with a skip's spot (I7), to `pending-watches-<database hash>.jsonl` in `%APPDATA%\shows`, then it is applied to the database at once if possible. There is one path, reachable or not. A list that can't be written is the only way a mark fails, and then a skip reports the failure and playback stays put.
- **O3. Marks land when the database returns.** The revision watcher notices within its two-second poll, applies the list oldest first with each mark's original time, and restores the `playing` entry (M3). A mark applied twice changes nothing (I3), so a crash mid-replay is safe, and two computers that watched the same episode offline end with one watch.
- **O4. Drift between computers reconciles on return, and need not be perfect.** Each computer keeps playing its loaded round. If both play the same episode, I3 settles it. Anything else drift produces, such as another computer starting a new round meanwhile, is accepted.
- **O5. A round boundary waits.** A loaded round plays on from what is in the local cache (an episode not yet copied waits for the NAS; see "The watching cache"), but the next round can only come from the database, and waiting marks land before it is picked. The runner holds in `fetching` with the message "waiting for the NAS database", and starts again when it returns. A failed read is never read as an empty playlist: `drained` means the database said so. The same hold covers starting the app with the NAS down.
- **O6. Everything else fails explicitly.** Skip, previous and Play Show work offline; Play Show navigates the loaded round. Defer and the library routes answer 503 `database_unavailable` with a message. A file loaded offline plays from the start with default tracks, a changed track or volume applies but isn't saved, and resume positions aren't saved until the database returns.
- **O7. The outage is visible.** `database.reachable`, `database.error`, `database.pending_watches` and `database.pending_leaves` are on the status feed, the overlay shows an alert, and the player shows a message on the video when the database goes and when it returns. See [desktop-status.md](desktop-status.md).
- **O8. Leaves wait like marks.** A leave during an outage waits in `pending-leaves-<database hash>.jsonl` beside the marks' list and lands, with the time it happened, when the database returns (LV4).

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
- **M3. One entry is playing.** A round has at most one `"playing"` entry per playlist: the episode whose file loaded last, however playback got there (natural advance, skip, previous, defer or Play Show). A file that loads after the window has started closing is never it: closing stops every write of where playback is first, so a player shutting down can't move `"playing"` off an unfinished episode (SHOWS-38: on Dec 2 it moved off one as two computers closed for an update, and the round left the episode unwatched). A file load moves `"playing"` to its entry in one transaction, and each save of the place while playing keeps it there (see Failure modes). The entry a load marks is the one mpv reports at the load: its `playlist-pos` notification arrives only once mpv's event queue drains, so after a slow end of file it still names the finished entry; the entry it leaves returns to `"watched"` if its episode is watched, otherwise `"pending"`. A partial unique index on `round_queue` enforces it. Startup opens paused at the `"playing"` entry (the first and only load, C7) and its resume position, waiting for play, even when that episode is already watched, and falls back to the first `"pending"` entry. Watched status itself is untouched by navigation.

## Playlists

Every show belongs to one playlist (`shows.playlist`), and a round is drawn from one playlist. Each computer plays the playlist chosen on it, in the overlay's settings sidebar or with the remote's `select_playlist` command (`runner.select_playlist`, `POST /playlist` on the loopback listener). The choice is saved in `%APPDATA%\shows\playlist.txt`, so the TV and the desk can play different playlists. A computer that has never chosen plays the first playlist by name. A show moves to another playlist from its overview in the overlay (`/library/update`).

Invariants:

- **L1. Each playlist keeps its own round.** Starting a round replaces only that playlist's `round_queue` rows (`replica.save_round_queue`), so switching away and back resumes at the `"playing"` entry by M3. The same save drops any entry whose show has since moved to another playlist or left the library.
- **L2. A switch saves before it moves.** The choice is written before playback changes, and the current episode's resume position is saved; a choice that can't be written changes nothing and reports why. Only a playlist holding a show can be chosen, so selecting needs the database (O6).
- **L3. A switch reloads at once.** The loaded round is interrupted and the next round is read for the new playlist, as `/round/reload` does. Nothing is marked watched.
- **L4. Nothing to play waits for a switch.** A drained playlist, a round that can't be read, and a round with no playable media wait for another playlist to be chosen or a catch-up, not for a restart.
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

## Advance timing (per-episode)

The invariants above govern *what* a round is and *what* an advance does. This section governs *when* an advance happens on the desktop engine.

### A1. Advance is per-episode, at each episode's natural end

The desktop queues a whole round into mpv but advances **one episode at a time**: the moment a file plays to its natural end (mpv `end-file` with reason `EOF`), exactly that episode is marked watched in the replica — then a `watch_history` row is appended and the show is tombstoned if its queue is now empty (I5). It does **not** wait for the round to finish.

Consequence: closing the app partway through a round keeps precisely the episodes you watched and loses nothing. The next round is recomputed from the updated watched-state and resumes with what you haven't seen. This *supersedes* the old "re-fetching mid-round returns the byte-identical round" reading of I1 — re-fetching now reflects the per-episode advances, which is the stronger crash-survival guarantee (you resume at the next unwatched episode rather than replaying the whole round).

### A2. Only a watched episode advances

An episode advances **only** on a natural end (A1) or an explicit skip (I7). Every other way a file can end leaves it unwatched — a non-watch is never recorded as a watch:

- **Load failure** (`end-file` reason `ERROR`): a file that can't be opened is passed over, never marked watched. If *nothing* in a round opens, the runner treats it as "media unreachable" — it surfaces an error and waits for another playlist (L4) rather than re-queuing the same unplayable round (which would spin and, before this rule, error-stormed entire rounds into a falsely-watched state).
- **Defer** (D1–D3) and **closing mid-episode**: the forced or early end isn't an `EOF`, so the episode stays the show's next pick (defer also bumps its position to the back of the queue).

This is the invariant the user's model turns on ("if I finished the Simpsons but missed Malcolm, don't make me re-watch the Simpsons, and don't skip Malcolm"). Mechanism: `shows/player.py` keys the advance callback on the `EOF` reason; `shows/runner.py` advances the now-playing entry on that callback. Locked by `desktop-qt/tests/test_runner.py`.

## Out of scope (today)

- Weighted or biased shuffles (e.g. "show I haven't watched in longest first"). Order remains the pure deterministic hash.

Adding anything here is a contract amendment — write a new section above first, then implement.

## Observability

**Server** (`internal/api/metrics.go`) — the dumb origin only sees sync traffic now; the round/advance/defer counters left with the server-side round engine.

| Metric | Type | What |
| --- | --- | --- |
| `shows_request_duration_seconds` | histogram | HTTP request duration, per `(method, path, status)`. |
| `shows_synced_records_total` | counter | Cumulative records (shows + episodes + history) accepted via `/sync`. |

The PodMonitor at `k8s/templates/podmonitor.yaml` exposes these to the kube-prometheus-stack.

**Desktop** — the engine's live state is the control server's `GET /status/stream` Server-Sent Events feed (current round, now-playing/up-next, playback, and sync online/pending), with `GET /status` retained as an on-demand snapshot and `/health` + `/shows` for explicit reads. The overlay's normal live path is event-driven from runner/window/mpv/sync notifications, not browser polling. Logs go to stdout. See `desktop/src/webserver.rs`.
