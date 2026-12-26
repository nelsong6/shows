# Desktop Status Payload Contract

The desktop control server owns the frontend status contract exposed by
`GET /status` and `GET /status/stream`. The stream sends full status snapshots
as `event: status` Server-Sent Events; the one-shot endpoint returns the same
shape.

The listener is loopback-only at `127.0.0.1:45831` by default;
`SHOWS_CONTROL_PORT` overrides the local port. The terminal companion consumes
these same snapshots on the network listener; see [remote-control.md](remote-control.md).

This contract is intentionally frontend-facing. Any field used by
`frontend` belongs here before it becomes a stable UI dependency.

## Required Base Fields

- `phase`: one of `initializing`, `auth`, `syncing`, `fetching`, `playing`, `drained`, `error`.
- `message`: human-readable current state.
- `playlist`: the playlist this computer plays (see "Playlists" in
  [round-and-advance.md](round-and-advance.md)); empty until the first round is read.
- `playlists`: every playlist holding a show, by name: the choices the overlay and
  the remote offer. Re-read when the database revision moves.
- `round`: array of current round entries. Empty when no round is active.
- `round_pos`: zero-based index into `round`. Valid when `phase == "playing"` and `round` is non-empty.
- `round_watched`: the episode IDs of `round`'s watched episodes, kept current as marks land here or on another computer. The queue ticks an entry from this alone: a round can go back to an unwatched entry with watched ones after it, so a place above `round_pos` says nothing about being watched (SHOWS-38).
- `round_id`: monotonically increasing desktop-local round identity, or `null` when no round is active.
- `window_maximized`, `window_fullscreen`, `window_on_top`: current shell state.
  `window_on_top` means the window floats above others (topmost Z-order); chrome
  and layout are otherwise identical to windowed mode. See
  [`desktop-shell.md`](desktop-shell.md) for the full shell contract.

## Round Entry

Each `round[]` item contains:

- `show_id`
- `show_name`
- `episode_id`
- `playlist`
- `order_value`
- `absolute_path`: the episode's path under the watching cache, its name also
  while it plays from the NAS (C11 in [round-and-advance.md](round-and-advance.md)).

## Playback

`playback` is present after mpv is attached:

- `time_pos`, `duration`, `percent_pos`
- `volume`
- `paused`, `core_idle`, `paused_for_cache`
- `sub_tracks`, `audio_tracks`
- `sid`, `aid`

## Database

`database` identifies the state authority:

- `path`: the Shows service's address.
- `authoritative`: always `true`.
- `revision`: monotonically increasing shared change counter; the last one read while the database is unreachable.
- `reachable`: false while the database can't be reached. Watched marks wait locally and a new round holds until it returns; see "Database outages" in [round-and-advance.md](round-and-advance.md).
- `error`: why it can't be reached, or `null`.
- `pending_watches`: watched marks not yet applied to the database.
- `pending_leaves`: leaves (where playback left an episode; "Leaves" in [round-and-advance.md](round-and-advance.md)) not yet applied to the database.
- `inbox`: the phone's inbox ("Inbox" in [round-and-advance.md](round-and-advance.md)): its `path`, the complete files `waiting` after the last pass, `last_applied_at` (when this computer last applied one) and `last_error` (why the last pass stopped, or null), which the overlay shows as an alert while it stands.

`lead` says how this device stands with the one leader ([one leader](one-leader.md)):
`standing` (`away`, `leading`, `cut_off`, `following` or `offline`),
`device` and `playing` (the leader's, when following), and `apart` (it holds something Check home would settle).

`sync` and `startup_sync` are absent. A revision change is broadcast through the
normal status stream so the frontend can refresh library reads after another
computer commits an edit.

## File Sync

`file_sync` describes the loaded round's files in the watching cache, and is
sent again whenever one changes:

- `copied`: files this round copied from the NAS.
- `cached`: round files whole in the cache, including copies used while the NAS is away.
- `missing`: files the NAS answers for but doesn't have.
- `failed`: files whose last copy failed; each is tried again.
- `ready`: the episode IDs of the round's files whole in the cache.
- `summary`: concise human-readable count summary.
- `incomplete`: true when `missing > 0 || failed > 0`.
- `problems`: capped example list for repair UI and alerts.

Each problem contains `episode_id`, `show_name`, `source_path`, `local_path`,
and `reason`.

Only the episode playing and the four after it are copied (see "The watching
cache" in [round-and-advance.md](round-and-advance.md)), which near a round's
end reaches into the next round, so `cached` counts the window and whatever earlier
copies are still in the cache, not the round. The counts are the loaded
round's alone; `ready` also lists the projected next round's episodes already
here.

## File Copy

`file_copy` is the copy in flight and the load waiting for one:

- `copying`: `null`, or the copy in flight: `episode_id`, `show_name`,
  `copied_bytes`, `total_bytes`, and `bytes_per_sec` (0 until it can be
  measured). Sent about four times a second while it runs.
- `waiting`: `null`, or the episode whose load is held until its file is
  copied, the NAS being too slow to play from or away: `episode_id`,
  `show_name`, and `problem`, why the NAS can't be read or the last copy failed
  (it is tried again every 10 seconds) or `null`. An episode that plays from the
  NAS never waits.

The overlay shows `waiting` over the video with the copy's size, speed and time
left, and each queued episode as copying (with its percentage) or still only on
the NAS.

## Error And Alert Fields

- `error_kind`: currently `round_unplayable` for a round that produced no playable media; otherwise `null`.
- `round_blocked`: true only while a round-unplayable error is active.
- `alerts`: derived server-side from status, database and file-sync state.

Any non-error phase patch must clear stale round error state by setting
`error_kind: null` and `round_blocked: false`.

## Manual Repair And Reload

When `round_blocked` is true and `file_sync.problems` includes bad entries, the
frontend may call `POST /round/remove-entry` for one or more `episode_id`s. The
server removes those rows from the authoritative `round_queue`.

The frontend must then call `POST /round/reload`, the palette's **Catch up**.
Reload interrupts the player and wakes a runner waiting on the blocked round,
causing it to rebuild from the repaired `round_queue` without restarting
the app. Reload is deliberate; removing entries alone does not mutate the
already-loaded in-memory playlist.
