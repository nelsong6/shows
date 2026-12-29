# shows

> Outside [ordos](https://git.home.romaine.life/ix/ix): the player is its own app. The
> control protocol it serves, which ordos's shows-remote speaks, is a library of ordos,
> [ordos/shows-control](https://git.home.romaine.life/ix/shows-control), pinned here by tag.

A TV-show player for the house's PCs that selects one episode from each active show, orders the round deterministically, advances watched episodes, and repeats.

## Architecture

One service on the home cluster holds the library and says which device leads. Everything that plays is a client of it; no device opens the database, and none keeps a copy of the library.

```text
home cluster:  shows-server   the one shows.db, and who leads   https://shows.home.romaine.life
                 ├─ upstairspc, nelsonpc, nelsonlaptop, treadmill   shows-desktop (Rust, libmpv, a React overlay)
                 └─ phone                                           nelsong6/shows-phone
the NAS:       the videos, which each device copies ahead of itself
```

- **One leader at a time.** A device that opens goes to the leader's episode and spot. If that one is still playing, the new one is asked "Playing on nelsonpc. Take over here?" and changes nothing until answered. The one taken over from pauses and says so.
- **Another device can listen along.** "Follow its sound" plays on this PC the sound of what the leader plays, in step and at a volume of its own; the leader and the place are untouched.
- **The service tells every device at once** when the lead, the place or the library changes.
- **A lost connection doesn't stop what plays.** When it returns the player carries on if nobody else took the lead; if someone did, it writes nothing and asks.
- **Offline is chosen:** a button and a confirmation. "Check home" brings back what was watched, or asks when home has moved on.

The contract is [one leader](./docs/feature-contracts/one-leader.md). `server/` is the service, `k8s/` its manifests (synced by nelsong6/home-cluster's Argo CD), and `release/image.sh` makes and pins its image. nelsong6/nas-backup copies the library every night.

## Desktop distribution

Each release CI builds from `main` reaches every home PC through at-update, the house's app installer: `at-app.toml` declares the release's files, at-update installs them under `C:\Program Files\at-home\shows`, and the player's `update` command restarts an open player onto the new release, paused on its place. A PC that was off catches up at its next logon or resume. See [desktop distribution](./docs/feature-contracts/desktop-distribution.md) and [new-computer setup](./docs/new-computer-setup.md).

## Ordering

For each round, the desktop selects the next unwatched episode from each active show, then sorts by:

```text
uint32(first 4 hex chars of SHA-256(UTF-8(root_path + "\\" + relative_path)))
```

This reproduces the predecessor PowerShell ordering exactly. See the [round-and-advance contract](./docs/feature-contracts/round-and-advance.md).

## Development

The Rust workspace is the repository root; its React overlay is under `frontend/`. See [desktop local testing](./docs/desktop-local-testing.md) for the build and test-install workflow.
