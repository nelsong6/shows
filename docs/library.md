# The library

What is on disk, what is on a list, and what is coming. The files live where AGENTS.md
says (`S:\Jellyfin\Shows`, `S:\Jellyfin\Movies`); the lists are `shows.playlist` in
`S:\shows.db`.

## Auditing it

`.\scripts\audit-library-data.ps1` reads `S:\shows.db` read-only (`SHOWS_SHARED_DB`
overrides it) and reports, among the database checks, the library folders on no list and
the unwatched episodes whose file is gone. A show goes on a list the way the overlay's Add
does it: `scan::scan_episodes` on its root, then `Replica::create_show`, so extras folders
stay out.

New downloads go on a list in the normal spot unless Nelson says otherwise (2026-12-19):
films join the Movies list by landing in `S:\Jellyfin\Movies` (K1, K2 in
`feature-contracts/round-and-advance.md`), and a show goes on the list he picks for it.

### No spoilers

Nelson, 2026-12-19: "just in general really really don't want spoilers of any kind, no
trailers, no note about how many seasons there are, i do not want that information given
out freely" (kb `never-tell-nelson-episode-counts`). Unless he asks for that exact thing,
never tell him, here or in a report:

- how many episodes a show has or has left ("spoiling episode counts is very much
  detrimental to my enjoyment"; "don't tell me episode count in the future");
- how many seasons there are, or that a season is the last, final or a limited run, or that
  a show has ended;
- trailers, first looks, synopses, cast news or plot;
- anything that implies one of these, such as a show being nearly finished ("don't tell me
  this in the future").

An audit report names each show, its list and where it lives. Asked whether more of a show
is out, answer only whether there is something to download and when the next is dated.

## On disk, on no list, on purpose

Jellyfin-only: the audit lists them under "library folders on no list", and that is right.

| Folder | Why |
|---|---|
| From (2022) | For someone else in the house |
| The Lord of the Rings The Rings of Power (2022) | Kept for Jellyfin |
| Fear the Walking Dead (2015) | Empty folder, Jellyfin's |

## Something to download

As of 2026-12-19, for shows Nelson asked about. Revise it when a date is announced or
something is downloaded, and keep it to these two columns.

| Show | Next |
|---|---|
| The Witcher | A newer season is out and not downloaded. |
| Vinland Saga | A newer season is out and not downloaded. |
| Star Trek Picard | A newer season is out and not downloaded. |
| Marvel Films | Newer films are out and not downloaded. |
| Fallout | Next dated summer 2027. |
| Foundation | Nothing dated yet. |
