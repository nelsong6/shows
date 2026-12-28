# Feature Contract: One Leader

Shows plays in one place at a time. The Shows service (`server/`) holds the one library and
says which device leads. Decided with Nelson, 2026-12-24 (SHOWS-45): "the idea for this app is
one leader at a time. there is no goal to play shows from two devices."

Code: `core/src/leader.rs` (the rules, pure), `server/src/lib.rs` (the service),
`core/src/home.rs` (a device's side), `core/src/away.rs` (offline), `runner.rs` (the player).
Tests: beside each, and `server/tests/players.rs`, which runs whole players against a service.

## The lead

- **L1. The service alone holds `shows.db`.** Devices read and write it by calls. None opens
  the file, and none keeps a copy of the library.
- **L2. A lead is a term.** The term goes up each time the lead changes hands. A write that
  moves the place carries its term, and the service refuses any but the current one. So however
  fast the lead moves between devices, one that lost it can't write over the one that has it.
- **L3. Opening goes to the leader.** A device opening reads the playlist, episode and spot from
  the service and starts there. If nobody leads it takes the lead; if the leader is only paused
  it opens at the leader's spot and pressing play takes the lead, with no question.
- **L4. Two playing is a question, never a fight.** If the leader is playing, the first keeps
  the lead, and the new one is asked "Playing on <device>. Take over here?". Until it is
  answered nothing changes anywhere.
- **L5. Taking over is a handover.** The device taken over from pauses, says who took over, and
  hands in its exact spot, for which the new one waits up to 1.5 seconds (the service takes it
  for 3). It doesn't follow by itself after that: pressing play there is L3 or L4 again.
- **L5a. The playlist comes along.** A device that takes the lead goes on in home's playlist and
  keeps it as its own, whatever it had chosen before. Choosing another is done on the leader.
- **L6. A quiet leader can be replaced, by play alone.** A leader not heard from for 15 seconds
  (asleep, frozen, cut off) loses the lead to the next device that presses play, without a
  question. A device that only opens, or finds the service again, follows it: the quiet one may
  be playing on. A restarted service gives the leader its 15 seconds again.
- **L6a. Catch up before speaking.** A device that gains the lead reports no place until home's
  is loaded: what it still has loaded is its own old spot. Only the leader writes a round; one
  that doesn't lead shows the round it would draw.
- **L7. The service tells everyone.** Each device holds one request open (`POST /now`), answered
  the moment the leader, the place or the library changes.

## A lost connection

- **L8. Playing goes on.** Nothing stops and nothing asks. What is watched waits on the device
  (O2, O8 in [round-and-advance.md](round-and-advance.md)).
- **L9. Reconnecting is silent if nobody took the lead:** what waited lands and the lead goes on.
- **L10. If someone did, nothing is written.** The device keeps its own doings and shows L14's
  choices. A device closed meanwhile remembers this for its next start.

## Offline

- **L11. Offline is chosen.** Never by itself: a button (or "Play offline" in the palette, or
  the offer when home can't be reached at start), then a confirmation. The device plays on from
  the last thing the service said: the round, the spot and what comes next. Library edits, defer
  and choosing another playlist need home and say so.
- **L12. Coming home is chosen too.** "Check home" is the only way out of offline.
- **L13. Home hasn't moved on:** what was watched is added, the place moves to this device's
  spot, and it says so. "Moved on" is the service's `version`, which goes up with every change of
  place, against the one this device left with.
- **L14. Home has moved on:** nothing changes until one of these is chosen: add what was watched
  and keep home's spot; add it and move home to this spot; or let the offline part go.

## Following the sound

Nelson, 2026-12-27: "a mode where i just followed the audio of upstairspc's player [...] there
might be times where i mute on the followed device and just listen on the follower".
Code: `core/src/follow.rs` (keeping step, pure), `desktop/src/follow.rs` (the sound's own player).

- **F1. It only listens.** A PC that follows the sound takes no lead, keeps no place and marks
  nothing watched. A second libmpv plays the episode's sound from the NAS; the window's own
  player stays paused where it was, and nothing here controls the other device.
- **F2. It is asked for:** the third answer to L4's question, the button shown while another
  device leads, or "Follow the sound" in the palette. It isn't remembered at the next start.
- **F3. Each has its own volume.** The volume keys, bar and wheel are the follower's while it
  follows, kept on this PC and never home's. Muting the followed device changes nothing here,
  and following never starts silent.
- **F4. In step.** The other player's status feed (its network port, as a remote reads it) says
  where it is. A small difference is closed by running up to 2 % fast or slow, more than a
  quarter of a second by a jump. "Earlier" and "later" move it by 0.05 s for what no program can
  see, such as a TV's delay, and are kept for each device.
- **F5. It goes along** with pauses, jumps, audio tracks, the next episode and a lead that moves
  to another device. What it can't do it says on the screen, names no show, and tries again.
- **F6. Playing here ends it.** Pressing play is L3 or L4 as ever; once this PC leads there is
  nothing left to follow.

## Signing in

- **L15.** A device proves who it is with a token OpenBao signs for the service (audience
  `shows`), whose `device` claim is the name others see. Shows on a PC signs in as
  the PC, with the one key the PC has, and keeps no key of its own; the PC's token is given back
  as soon as the service's is there. The phone's Shows is `phone-shows`, since Android ties a key
  to one app.

## A device that keeps its own copy

- **L16.** The phone works out its rounds away from home, so it carries a read-only copy of the
  library (`GET /library`) and sends home marks, not library calls (`POST /marks`). A batch lands
  whole or not at all, by one of four rights: this device leads (`term`), home hasn't moved since
  this version (`unmoved`), or one of L14's choices (`add_watched`, `use_this_spot`). Otherwise
  the answer is what home says now, and nothing is written.
