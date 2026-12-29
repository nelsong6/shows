# Developing Shows

Preview changes before opening a PR. Release packaging happens after iteration,
not between each edit and trying it.

From a Shows worktree, run `scripts/dev-shows.ps1`. It detects the current Shows
worktree.

```powershell
.\scripts\dev-shows.ps1 ui -Target upstairspc
.\scripts\dev-shows.ps1 desktop
.\scripts\dev-shows.ps1 test
.\scripts\dev-shows.ps1 stop
```

## UI edits

`ui` starts Vite through the existing generic `devctl frontend` definition with
the Shows working directory and project. It prints a named localhost URL. HMR
applies source edits without rebuilding Rust, packaging, restarting the player,
or copying another executable. The page title identifies the controlled PC.

For an upstairs target, Vite owns an authenticated SSH loopback tunnel to its
running desktop. It proxies the real API and SSE stream. It starts no local
player, opens no independent database, and copies no media. Playback and library
controls affect the actual target and authoritative NAS state. Remote window
close/move/fullscreen controls are rejected: shell work uses native preview.

The preview proves its identity at `/__devctl/health`; `/api/__devctl/health`
checks the target's application/protocol and the local transport process. A dead
SSH child ends the preview process so devctl's bounded restart policy owns
recovery. `devctl list`, `devctl logs <name>` and `devctl stop <name>` remain
authoritative; no separate tunnel or dev-server process is left untracked.

The `/` command palette's fzt files are not checked in. `ui` fetches the latest
fzt-browser release into `frontend/public/fzt` when they are missing, with the
Forgejo credential git already holds; `npm run fetch-fzt` refreshes them.

## Rust edits

The terminal remote has its own [repository and development entry point](https://git.home.romaine.life/ix/shows-remote).
`desktop` builds the native
shell and starts it under the tracked Vite environment. Native previews start
paused and use the real local engine/cache; the first media cache pass may take
time. Use `ui` for menu work against a player whose files are already cached.

Debug artifacts live in `D:\agents\build\shows\cargo` across worktrees. Override with
`SHOWS_DEV_TARGET_DIR`. Every local Cargo command uses four jobs. The command
prints rebuild time; it never runs an optimized release build for a preview.

The ASCII preview orientation also has a hardware smoke test. From the repository root,
with the installed bundle's `libmpv-2.dll` on PATH, run:

```powershell
cargo test --locked -j 4 --target-dir D:\agents\build\shows\cargo -p shows-desktop gl::tests::preview_preserves_rendered_video_orientation -- --ignored
```

The load hold, its hand-over to the copier, the round's start and playing from
a NAS that goes away (contract C1, C2, C4, C7-C11) have their own libmpv tests, with no video, audio or window:
generated tones and WAV files stand in for episodes. They run with the rest of the
workspace's tests and need `libmpv-2.dll` on PATH: CI's Windows test job and
`pull-request check` put the release's pinned download there
(`release/dependencies.json`, through pipeline-templates' `suites/rust/downloads.mjs`),
and `.\scripts\dev-shows.ps1 test` puts the installed release's there. A bare
`cargo test` without it fails them, saying so.

How long a jump takes to its first picture, and whether an uncached episode plays
without standing still while others copy, is measured on real files by the ignored
`player::tests::measure_jump_to_first_picture` (`SHOWS_BENCH_FILES`,
`SHOWS_BENCH_CACHE`, `SHOWS_BENCH_PLAY`; see the test).

The orientation test uses a hidden GPU surface and an isolated white-top/black-bottom image,
without opening a player window or accessing the library. It requires
`WGL_NV_DX_interop2`, so CI's normal workspace tests leave it ignored; the
portable conversion test checks all four corners and terminal resizing.

Debug desktops require an explicit HTTP loopback `SHOWS_DEV_URL`, supplied by
the managed preview. They do not embed `frontend/dist`, so Rust debugging needs
no frontend build. Releases always embed assets and reject `SHOWS_DEV_URL`.
`SHOWS_DIST_DIR` and the fixed-path release-copy smoke script are retired.

`desktop` takes libmpv from the release at-update installed on this PC. It gracefully
restarts its own preview before rebuilding and refuses to replace a separate
local player. The supervisor owns both Vite and its
native child. `dev-shows.ps1 stop` requests a graceful native close before stopping
the environment, preserving the normal resume transaction.

## Shipping

After local verification, open the PR. UI-only PRs run frontend checks without
Rust compilation. Rust PRs run the debug workspace tests. Only main builds the
release bundle. Build identity is set for both optimized tests and compilation,
avoiding a second workspace recompilation just to add version metadata.

Merging is the last step: main's release reaches every home PC through at-update,
which installs it and runs the player's `update` command, so an open player closes
gracefully and reopens paused on the database's place, like any launch, and a
closed player stays closed. See
[desktop-distribution.md](feature-contracts/desktop-distribution.md). Previews
never replace the installed release.
