# Development lifecycle

- **D1. Preview precedes release.** UI edits use tracked Vite HMR. Debug Rust
  builds use a shared incremental cache and at most four jobs. Neither preview
  path compiles an optimized release, installs anything, or waits for CI.
- **D2. Real state stays authoritative.** Browser previews proxy the selected
  running engine over local HTTP or existing SSH. They do not run another player,
  open SQLite, or hold a replica. Native previews run the ordinary local engine
  paused; round/advance/defer/resume transactions remain those in
  [round-and-advance.md](round-and-advance.md).
- **D3. Processes have owners.** devctl owns the frontend, SSH transport and any
  native preview. Health proves frontend worktree/configuration and actual target
  reachability. Stopping a native preview requests its normal close first.
- **D4. Development cannot replace release UI.** Debug builds require an explicit
  HTTP loopback Vite URL and do not compile embedded frontend assets. Release
  builds embed their own assets and reject development URLs. The filesystem
  `SHOWS_DIST_DIR` path is removed.
- **D5. Checks match the change.** Frontend-only PRs compile/test the frontend.
  Rust or script changes also run workspace/debug installation checks. Optimized
  tests, packaging and publication run on main once iteration is complete.
- **D6. Merging ships.** A merge that changes the desktop releases it, and the
  release reaches every home PC through at-update with no step of ours
  ([desktop-distribution.md](desktop-distribution.md)).
- **D7. Updates keep the viewing place.** A running desktop closes via its
  normal resume-saving close and restarts in the interactive user session,
  where it opens paused on the database's place like every launch; the update
  restores nothing from the old window. A stopped desktop is not started
  (desktop-distribution.md U1-U4).

Verification includes a live source edit reaching Vite without a frontend PID
change, a real target status stream through SSH, warm Rust build timings,
debug/release URL tests, and an actual interactive TV update retaining its
episode and paused state.
