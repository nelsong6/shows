# The library

What is on disk, what is on a list, and how to speak about it. The files live where AGENTS.md says
(`S:\Jellyfin\Shows`, `S:\Jellyfin\Movies`); the lists are the playlists in the library the Shows
service holds, and only the service opens it.

## Something new goes on a list

In the player: settings, "add show". "Detect new folders" names the folders in `S:\Jellyfin\Shows`
that no show has its root in, "detect new episodes" the files a listed show hasn't got yet,
extras left out (`core/src/scan.rs`). Neither changes anything until something is picked.

A new show goes on the list Nelson picks for it, in the normal spot unless they say otherwise
(2026-12-19). A film joins the Movies list by landing in `S:\Jellyfin\Movies` (K1 and K2 in
`feature-contracts/round-and-advance.md`).

## On disk, on no list, on purpose

"Detect new folders" goes on naming these, and that is right. They are Jellyfin's alone.

| Folder | Why |
|---|---|
| From (2022) | For someone else in the house |
| The Lord of the Rings The Rings of Power (2022) | Kept for Jellyfin |
| Fear the Walking Dead (2015) | Empty folder, Jellyfin's |

## No spoilers

Nelson, 2026-12-19: "just in general really really don't want spoilers of any kind, no trailers, no
note about how many seasons there are, i do not want that information given out freely" (kb
`never-tell-nelson-episode-counts`). Unless they ask for that exact thing, never tell them, in a
conversation or a report:

- how many episodes a show has or has left ("spoiling episode counts is very much detrimental to my
  enjoyment");
- how many seasons there are, or that one is the last or a limited run, or that a show has ended;
- trailers, first looks, synopses, cast news or plot;
- anything that implies one of these, such as a show being nearly finished.

A report names each show, its list and where it lives. Asked whether more of a show is out, answer
only whether there is something to download and when the next is dated.
