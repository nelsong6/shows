# Desktop distribution

The player reaches every home PC the way the house's other apps do: at-update
(`romaine-life/at-update`) installs each release this repository's `at-app.json`
declares, and the player's own `update` command moves the PC onto it.

## Release invariants

- **R1. One build.** A release is the bundle CI built from `main` and attached to
  a numbered `v0.1.N` Forgejo release (pipeline-templates' release-version step):
  `shows-desktop-windows-amd64.exe` and `libmpv-2.dll`. The executable is stamped
  with the same number. No PC runs a local build as its installed player.
- **R2. Signed Windows binaries.** CI signs the desktop executable and libmpv with
  the home code-signing identity, and at-update refuses a release whose programs
  don't carry it, before anything is written.
- **R3. The manifest ships with the release.** at-update reads `at-app.json` at
  the release's tag, so a change to it takes effect with the release that carries
  it. The repository's `app` topic is what makes the release suite deliver it.

## Installation invariants

- **I1. Every PC, every release.** The release suite runs at-update on every home
  PC as the release publishes; a PC that was off catches up at its next logon or
  resume. No PC is chosen by hand.
- **I2. Never replace a running binary.** Each release installs into its own
  `C:\Program Files\at-home\shows\<tag>`, and the `current` junction switches to
  it. A release folder something still runs from is not pruned.
- **I3. Local execution.** The player runs from that local folder, so video startup
  does not depend on executing binaries over SMB. Nothing is written into the
  release folder, which a signed-in user can't write: the overlay's WebView2 data
  is in `%LOCALAPPDATA%\shows\WebView2`. at-update's app execution alias runs
  `shows-desktop mark-watched` in any shell.
- **I4. Independent terminal client.** The desktop release ships only
  `shows-desktop.exe` and `libmpv-2.dll`. The remote is built, signed and installed
  from [its own repository](https://forgejo.romaine.life/nelsong6/shows-remote);
  it and the player interoperate through protocol 1 despite independent release
  versions.

## Moving a PC onto a release

at-update runs `shows-desktop update <current>` from the new release, through the
at server in the signed-in desktop, on each PC whose release changed
(`desktop/src/update.rs`):

- **U1. The viewing place is kept.** A player running from an installed release
  closes through its window's own close, which records where it left the episode,
  and the update waits for it to exit. It then starts again from `current`, where
  it opens paused on the database's place like every launch; nothing is restored
  from the old window. Closing releases the video, composition and WebView
  objects when the window's message loop ends, before the process exits, so the
  process ends on every graphics driver and the new copy can start.
- **U2. A closed player stays closed.** With no player open, the update starts
  nothing, unless an earlier update closed it and its start failed: the update
  marks a player it closes (`%LOCALAPPDATA%\shows\reopen-after-update`) until it
  sees it open again, so the next release reopens it.
- **U3. Development copies are left.** A player running from anywhere but an
  installed release (`dev-shows.ps1 desktop`'s build) is not closed or restarted.
- **U4. Bounded and logged.** A player that doesn't close within 15 seconds is left
  running on its release and the update fails. A started player is open once its
  control server answers, whatever it is doing (copying an uncached round's files
  can take minutes); the update fails when it exits first, quoting what it said as
  it died (the player writes the error that ends it, in words, to its log and its
  error output), when it doesn't answer within 30 seconds, and when it opens into
  an error or playing. Every outcome is a line in `shows.log`.
- **U5. The NAS launcher is retired.** The update removes what the launcher put in
  `%LOCALAPPDATA%\shows` (its versions, channels, script and state) once nothing
  runs from it, leaving the player's own files there, and points a desktop
  `Shows.lnk` that started the launcher at `current`'s player.
