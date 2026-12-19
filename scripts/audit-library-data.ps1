param(
  # The authoritative database on the NAS; SHOWS_SHARED_DB overrides it as it does for the app.
  [string]$DbPath = $(if ($env:SHOWS_SHARED_DB) { $env:SHOWS_SHARED_DB } else { "S:\shows.db" }),
  [string[]]$LibraryRoots = @("S:\Jellyfin\Shows", "S:\Jellyfin\Movies")
)

$ErrorActionPreference = "Stop"

if (-not (Test-Path $DbPath)) {
  throw "Database not found: $DbPath"
}

$python = Get-Command python -ErrorAction SilentlyContinue
if (-not $python) {
  throw "python is required for sqlite audit"
}

$script = @'
import collections
import os
import sqlite3
import sys

db_path = sys.argv[1]
library_roots = sys.argv[2:]
# Read-only: the audit never writes to the shared database.
conn = sqlite3.connect("file:" + db_path.replace("\\", "/") + "?mode=ro", uri=True)
conn.row_factory = sqlite3.Row

shows = conn.execute(
    "SELECT id, playlist, name, root_path, removed_at FROM shows ORDER BY name"
).fetchall()
episodes = conn.execute(
    "SELECT id, show_id, relative_path, watched_at FROM episodes ORDER BY show_id, position"
).fetchall()
history = conn.execute(
    "SELECT id, show_id, episode_id, relative_path FROM watch_history ORDER BY played_at"
).fetchall()
queue = conn.execute(
    "SELECT episode_id, show_id, playlist, state FROM round_queue ORDER BY play_order"
).fetchall()

show_ids = {s["id"] for s in shows}
episode_ids = {e["id"] for e in episodes}
shows_by_id = {s["id"]: s for s in shows}

def report(title, rows):
    print(f"\n== {title} ({len(rows)}) ==")
    for row in rows[:100]:
        print(row)
    if len(rows) > 100:
        print(f"... {len(rows) - 100} more")

weird_roots = []
for s in shows:
    root = s["root_path"] or ""
    under_library = any(root.lower().startswith(lib.lower() + "\\") or root.lower() == lib.lower() for lib in library_roots)
    if not root or not os.path.isabs(root) or (not s["removed_at"] and not under_library):
        weird_roots.append(f'{s["name"]} [{s["playlist"]}] root={root!r}')

removed_with_live = []
for s in shows:
    if not s["removed_at"]:
        continue
    live = [e for e in episodes if e["show_id"] == s["id"] and not e["watched_at"]]
    if live:
        removed_with_live.append(f'{s["name"]}: {len(live)} unwatched episode(s)')

orphan_episodes = [
    f'{e["id"]} show_id={e["show_id"]} path={e["relative_path"]}'
    for e in episodes
    if e["show_id"] not in show_ids
]
orphan_history = [
    f'{h["id"]} show_id={h["show_id"]} episode_id={h["episode_id"]} path={h["relative_path"]}'
    for h in history
    if h["show_id"] not in show_ids or h["episode_id"] not in episode_ids
]
orphan_queue = [
    f'{q["episode_id"]} show_id={q["show_id"]} playlist={q["playlist"]} state={q["state"]}'
    for q in queue
    if q["show_id"] not in show_ids or q["episode_id"] not in episode_ids
]

path_counts = collections.defaultdict(list)
for e in episodes:
    s = shows_by_id.get(e["show_id"])
    if not s:
        continue
    key = (s["root_path"].rstrip("\\/").lower(), (e["relative_path"] or "").replace("/", "\\").lower())
    path_counts[key].append((s["name"], e["id"], e["relative_path"]))
duplicate_paths = [
    f'{root}\\{rel}: ' + ", ".join(f"{name}/{eid}" for name, eid, _ in rows)
    for (root, rel), rows in path_counts.items()
    if len(rows) > 1
]

playlist_mismatch = []
for q in queue:
    s = shows_by_id.get(q["show_id"])
    if s and s["playlist"] != q["playlist"]:
        playlist_mismatch.append(
            f'{s["name"]} queue_playlist={q["playlist"]} show_playlist={s["playlist"]} episode={q["episode_id"]}'
        )

# Show folders in the library that no show's root is in or under: on disk, on no list.
# Movies is one show (the kept Movies list), so only Shows' folders are checked.
roots = [(s["root_path"] or "").rstrip("\\/").lower() for s in shows]
unlisted = []
for lib in library_roots:
    if lib.lower() in roots or not os.path.isdir(lib):
        continue
    for d in sorted(os.listdir(lib)):
        p = os.path.join(lib, d).lower()
        if os.path.isdir(os.path.join(lib, d)) and not any(r == p or r.startswith(p + "\\") for r in roots):
            unlisted.append(os.path.join(lib, d))

missing_files = [
    f'{shows_by_id[e["show_id"]]["name"]}: {e["relative_path"]}'
    for e in episodes
    if e["show_id"] in shows_by_id
    and not shows_by_id[e["show_id"]]["removed_at"]
    and not e["watched_at"]
    and not os.path.exists(os.path.join(shows_by_id[e["show_id"]]["root_path"], e["relative_path"]))
]

print(f"Database: {db_path}")
print(f"Shows: {len(shows)}  Episodes: {len(episodes)}  History: {len(history)}  Queue: {len(queue)}")
report("weird roots", weird_roots)
report("removed shows with live episodes", removed_with_live)
report("orphan episodes", orphan_episodes)
report("orphan history", orphan_history)
report("orphan round queue", orphan_queue)
report("duplicate absolute paths", duplicate_paths)
report("queue playlist mismatches", playlist_mismatch)
report("library folders on no list", unlisted)
report("unwatched episodes missing on disk", missing_files)
'@

$temp = New-TemporaryFile
try {
  Set-Content -LiteralPath $temp -Value $script -Encoding UTF8
  & $python.Source -I $temp $DbPath @LibraryRoots
} finally {
  Remove-Item -LiteralPath $temp -Force
}
