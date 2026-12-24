# New Computer Setup

## NAS Mapping

Map the NAS file share as `S:` by hostname, never by IP:

```powershell
New-PSDrive -Name S -PSProvider FileSystem -Root "\\NelsonNAS\files" -Persist
```

A mapping to a literal IP dies if the NAS's address ever moves: `net use`
reports `S:` as `Unavailable`, and no video can be copied.

Show roots live under `S:\Jellyfin\Shows` (films under `S:\Jellyfin\Movies`),
the folder Jellyfin reads.

## Local Paths

- Installed releases: `C:\Program Files\at-home\shows\<tag>`, with `current` the
  one in use
- Local watching cache: `D:\Downloads\Watching`, one folder per playlist
- Release log: `%APPDATA%\shows\shows.log`

If `SHOWS_LOCAL_WATCHING_DIR` is set, it overrides `D:\Downloads\Watching`.

## Install

Nothing to run: at-update installs the latest release on every home PC, a new
one at its first logon, and every later release as it publishes. The at menu's
`shows` entry starts it. See
[desktop-distribution.md](feature-contracts/desktop-distribution.md).

Shows remote is a separate app with its own release, which at-update installs
the same way. See [Shows Remote](shows-remote.md).

## Signing in to the service

The library is the Shows service's (`https://shows.home.romaine.life`), which lets in only
devices OpenBao knows. `shows-desktop device-key` prints this PC's device name,
`<pc>-shows`, and its public key, making the key the first time. Put them in
nelsong6/openbao as `tofu/setup/devices/<pc>-shows.{json,pem}` and apply them there
(`pc/apply.sh device/<pc>-shows`). Until then the player says it can't reach home.

## File Cache Check

On a healthy round, `file_sync.cached` should match the current round size and
`missing` / `failed` should be zero after the first copy pass. If the app reports
missing files, verify the source path under `S:\Jellyfin` and use the round
repair controls only for genuinely bad current-round entries.

## Development setup

PowerShell 7, Rust, Node, devctl and the installed release (for its libmpv) are
required. `scripts/dev-shows.ps1` selects the current Shows worktree when run inside
one. See [Developing Shows](development.md) for previews and warm builds.

## Linux

The share is mounted at `/mnt/files`, by the name `nas.home.romaine.life`.
at-update doesn't install on Linux: `~/.local/bin/shows` starts the app and first
copies a newer build from `S:\Software\shows-linux`, when there is one. Build with
`cargo build --release` where GTK 3 and WebKitGTK 4.1's development packages are;
running needs `libmpv2` and `libwebkit2gtk-4.1-0`.
