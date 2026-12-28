# shows

Desktop app for Windows and Linux that drives libmpv for deterministic round-robin TV playback. The current product has no AKS service, HTTP API, Cosmos database, or authentication flow.

## Quality timeframe

This repo follows the long-term, heavy-solution operating mode codified in `romaine-life/glimmung/docs/quality-timeframes.md`. Compatibility layers are prohibited per `romaine-life/tank-operator/docs/migration-policy.md` — `legacy`, `compatibility`, `fallback`, `temporary`, and `exception` are deletion targets, not design options.

When extending a feature documented at `docs/feature-contracts/`, name the affected contract in the PR and explain how the implementation proves the invariants still hold.

## Architecture

The Rust desktop is the engine. Round selection, advance, defer, resume, library management, and watch history run in the player, against the library the Shows service holds (`https://shows.home.romaine.life`, `server/`; `SHOWS_SERVICE` overrides it). See `docs/feature-contracts/one-leader.md`:

- Only the service opens `shows.db`. A player's `Replica` is remote: each read or transaction is one call (`core/src/calls.rs`, `service.rs`), and a write carries the lead's term, so a device that lost the lead can't write.
- No device keeps a copy of the library. What a player keeps is the last round, spot and what comes next (`core/src/away.rs`), which offline mode plays from once a person has confirmed it. The local write paths are the pending lists of watched marks and leaves described under "Shared database and concurrency", and the inbox the phone's marks come home through. The phone alone carries a read-only snapshot of the database, to work out its rounds away from home ("Trip" in `docs/feature-contracts/round-and-advance.md`).
- One device leads at a time, and the service alone says which.
- Database triggers increment a shared revision; running apps watch it so externally committed edits refresh their status consumers.
- Playback reads media from the playlist's own folder in `D:\Downloads\Watching`: an episode not there yet plays straight from the NAS (`core/src/direct.rs`), or waits for its own file when the link is too slow, and a background copier keeps the episode playing and the next four copied from the NAS, into the next round when this one is nearly done (`core/src/copier.rs`). Each playlist's files stay cached while another plays. `SHOWS_LOCAL_WATCHING_DIR` overrides that cache path.

On Linux the share is `/mnt/files` (`SHOWS_NAS_ROOT` overrides it) and the cache `~/.cache/shows/Watching`. The database and the round order keep the `S:\` paths; only opening a file goes through `core/src/nas.rs`. SQLite there writes only with `desktop/src/linux/locks.rs`, which takes the share's locks as its Windows code does.

There is no Cosmos or web-API source of truth in the current implementation.

## Layout

```text
Cargo.toml            Cargo workspace (core, control, desktop)
core/                 shows-core; pure Rust, #![forbid(unsafe_code)]
  src/
    ordering.rs       SHA-256 path ordering
    nas.rs            where the library's S:\ paths are on this computer
    scan.rs           folder scanning and episode discovery
    copier.rs         copies the round's next episodes into the watching cache,
                      and settles where each load opens from
    direct.rs         reads an episode from the NAS and from its copy under way
    replica.rs        the library: SQLite schema, reads and transactions, or the service's
    calls.rs          the reads and transactions the service answers
    service.rs        the player's connection to the service
    leader.rs         who leads, and by which term
    follow.rs         keeping step with another device's player, pure
    home.rs           this device's side of it: open, take over, beat, lost touch
    away.rs           what is kept for offline mode, and bringing it back
    sign_in.rs        this PC's sign-in to the service (OpenBao)
    pending.rs        local lists of writes on their way to the database
    leaves.rs         where playback left each episode (the append-only playback_leaves record)
    trip.rs           the phone's coming rounds, from a read-only snapshot
    inbox.rs          the files the phone's marks come home in, applied by every desktop
    playlist.rs       the playlist this computer plays
    engine.rs         pure round/advance/defer engine
    runner.rs         round-robin runner and local media cache orchestration
    model.rs          persisted row types
server/               shows-server: the service that holds shows.db and the lead
k8s/                  the service on the home cluster (Argo CD syncs it from main)
release/image.sh      makes, tests and pins the service's image
desktop/              shows-desktop; the window and the only unsafe code
  build.rs            builds the React overlay into a release
  src/
    main.rs           process wiring and shared/local database configuration
    compositor.rs     DirectComposition window and WebView2 overlay
    follow.rs         hearing here what another device plays
    gl.rs             libmpv OpenGL to shared D3D texture
    mpv.rs            dynamically loaded libmpv FFI
    player.rs         player wrapper and event pump
    webserver.rs      localhost overlay/status/control server
    linux/            the Linux window (GTK, WebKit), NAS database locks
frontend/             Vite, React, and TypeScript overlay
docs/
  feature-contracts/  durable behavior and UI contracts
at-app.toml           at-update's manifest: how every home PC installs a release
scripts/              development loop
```

The root Go module and stale README descriptions are historical residue; do not infer a currently deployed Go API from them. Verify architecture against the Cargo workspace and the feature contracts.

## Ordering invariant

The deterministic round order is computed by `core/src/ordering.rs`:

```text
hash := SHA-256(UTF-8 bytes of: root_path + "\" + relative_path)
order_value := uint32(first 4 hex chars of hash, parsed as base 16)
shows in round are sorted by order_value ascending
```

This reproduces the legacy PowerShell ordering bit-for-bit. See `docs/feature-contracts/round-and-advance.md`; changes to round selection, advance, defer, previous, resume, queue persistence, or startup behavior must preserve that contract.

## Shared database and concurrency

The service holds the database, and several devices call it. Keep multi-statement mutations transactional and preserve last-commit-wins behavior. The local media cache is disposable and must never become a database authority.

The service is across a network, so every `Replica` call can fail and returns the error, and failures never panic. Watched marks and leaves (the record of where playback left each episode, `core/src/leaves.rs`) are the things allowed to wait locally: each goes through a small pending list (`core/src/pending.rs`) on its way to the database, so playback continues through a NAS outage and they land when it returns. Applying a mark or a leave twice changes nothing, which makes that safe across computers. Two clients that drift reconcile on return, and it need not be perfect. Everything else fails explicitly while the database is unreachable. See "Database outages" in `docs/feature-contracts/round-and-advance.md`.

Library import is in-app. Folder scanning derives backslash-joined `relative_path` values so the ordering hash remains stable.

## Desktop status and controls

The localhost control server exposes `GET /status/stream` as the React overlay's live SSE feed, `GET /status` as an on-demand snapshot, and the playback/library control routes in `desktop/src/webserver.rs`. Database status includes the authoritative path and shared revision.

Logs are the estate's log line (`ordos/logline`, through `desktop/src/logging.rs`), info and above, each message masked with `logline::redact`. Debug runs write them to stderr. Release builds append to `%APPDATA%\shows\shows.log`, which log-ship sends to the NAS's pile. Every panic is logged there at error level with its message, location and thread.

The overlay's control listener is loopback-only at `127.0.0.1:45831` (`SHOWS_CONTROL_PORT`
overrides the port). `shows-remote` controls an already running desktop from another PC
at the network listener on port 45832 (`SHOWS_REMOTE_PORT`), which serves only the
remote's routes and needs a token OpenBao signed. Its source and releases live in
`ordos/shows-remote`. The protocol-1 `shows-control` crate is a library of ordos at
`ordos/shows-control`, which this repository pins by tag; this repository owns the HTTP
endpoints that serve it. See `docs/feature-contracts/remote-control.md`.

## New computer setup

Map the NAS share as `S:` by hostname:

```powershell
New-PSDrive -Name S -PSProvider FileSystem -Root "\\NelsonNAS\files" -Persist
```

Show roots live in `S:\Jellyfin\Shows\<Title (Year)>`, films in `S:\Jellyfin\Movies`: the one folder Jellyfin reads, so every show on a list is in Jellyfin too. A show that is one season of a series has its root in that series' folder (`Fallout (2024)\Fallout - Season 2`). Downloads in progress are in `S:\Jellyfin\.incomplete`; qBittorrent finishes them into `Shows`, or `Movies` with the `movies` category (nelsong6/torrent). See `docs/new-computer-setup.md` for install, database, and file-cache checks.

Putting something new on a list, the folders kept off on purpose, and what never to tell Nelson about a show: `docs/library.md`.

## Build and local testing

Use the fast development loop before opening a PR. See
`docs/development.md` and `docs/feature-contracts/development-lifecycle.md`.

```powershell
.\scripts\dev-shows.ps1 ui -Target upstairspc
.\scripts\dev-shows.ps1 desktop
.\scripts\dev-shows.ps1 test
.\scripts\dev-shows.ps1 stop
```

UI previews use tracked Vite HMR against the real engine and SSE feed; they do
not need a Rust build, a local player, or another database. Native previews
require Vite; debug builds do not embed frontend assets.
`SHOWS_DIST_DIR` and the fixed-path release-copy smoke script are retired.

Keep debug output warm across worktrees in `D:\agents\build\shows\cargo` (override
`SHOWS_DEV_TARGET_DIR`). Local Cargo builds use at most four jobs. Release
compilation is not an edit-preview step on nelsonpc.

PRs run the workspace's debug tests and, when its inputs change, the release build,
which runs the overlay's tests; main produces the optimized, embedded release bundle.
Merging ships: at-update installs main's release on every home PC (see Release).

Every build opens paused on the database's place. The player's `update` command,
which at-update runs on each PC, restarts a running player in its interactive
Windows session, where it opens paused like any launch, and leaves a closed app
closed. Preview code never replaces the installed release.

## Release

CI comes from pipeline-templates' suites, selected by this repository's topics (infra-bootstrap's `tofu/forgejo-repositories.tf`). The release builds on Windows, where `desktop/build.rs` embeds the React distribution, signs the desktop and `libmpv-2.dll` (the mpv build `release/dependencies.json` names by address and SHA-256, downloaded through Artifact Keeper), and publishes them in a Forgejo Release as `shows-desktop-windows-amd64.exe` and `libmpv-2.dll`. The `app` topic has the release suite run at-update on every home PC, which installs them as `at-app.toml` declares, as `shows-desktop.exe` and `libmpv-2.dll` in `C:\Program Files\at-home\shows\<tag>`, and runs `shows-desktop update` to move the PC onto it (`docs/feature-contracts/desktop-distribution.md`). The independent remote is never compiled or bundled here. The desktop is not deployed to AKS.
