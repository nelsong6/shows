// Data layer. The desktop client's control server exposes a same-origin HTTP
// surface. Live state arrives over GET /status/stream; one-shot reads use
// GET /status, GET /shows, GET /history?show=<id>, while controls POST to
// /pause, /skip, /defer, etc. The server serves this page, so all URLs are
// relative to its origin.

export type RoundEntry = {
  show_id: string;
  show_name: string;
  episode_id: string;
  absolute_path: string;
  order_value: number;
  // Set on cross-playlist rounds so each entry shows which playlist it's from.
  playlist?: string;
};

export type RemovedShow = {
  id: string;
  name: string;
  date_added: string;
  last_played_at: string;
};

export type AdvanceResult = {
  advanced_count: number;
  removed_shows?: RemovedShow[];
};

export type Phase =
  | 'initializing'
  | 'auth'
  | 'syncing'
  | 'fetching'
  | 'playing'
  | 'drained'
  | 'error';

export type Track = {
  id: number;
  title: string;
  lang?: string | null;
  selected: boolean;
};

// Live mpv playback state, pushed by the desktop status stream.
export type Playback = {
  time_pos: number | null;
  duration: number | null;
  percent_pos: number | null;
  volume: number | null;
  paused: boolean;
  core_idle?: boolean;
  paused_for_cache?: boolean;
  sub_tracks: Track[];
  audio_tracks: Track[];
  sid: number | string | null;
  aid: number | string | null;
};

export type StatusAlert = {
  level: 'danger' | 'warning' | 'info';
  title: string;
  message: string;
  detail?: string;
};

export type FileSyncProblem = {
  episode_id: string;
  show_name: string;
  source_path: string;
  local_path: string;
  reason: string;
};

export type FileSyncStatus = {
  copied: number;
  cached: number;
  missing: number;
  // Downloaded before, and deleted by something other than Shows.
  gone: number;
  failed: number;
  summary: string;
  incomplete: boolean;
  problems: FileSyncProblem[];
  // The round's episodes already whole in the watching cache.
  ready: string[];
};

// The copy in flight, and the episode whose load waits for its copy.
export type FileCopyStatus = {
  copying: {
    episode_id: string;
    show_name: string;
    copied_bytes: number;
    total_bytes: number;
    bytes_per_sec: number;
  } | null;
  waiting: {
    episode_id: string;
    show_name: string;
    // Why its last copy failed; it is tried again.
    problem: string | null;
  } | null;
};

// Who plays, as this window knows it; see desktop-status.md.
export type Lead = {
  standing: 'away' | 'leading' | 'cut_off' | 'following' | 'offline';
  // Following: the device that leads, and whether it is playing.
  device?: string;
  playing?: boolean;
  // Another device took over while this one was cut off, and what was watched
  // here waits for a choice.
  apart: boolean;
};

// Hearing here what the leading device plays; null unless it is on.
export type Follow = {
  device: string;
  state: 'finding' | 'opening' | 'waiting' | 'playing' | 'paused' | 'trouble';
  trouble: string | null;
  // This device's own; the other's volume, muted or not, is its own.
  volume: number;
  later_ms: number;
};

export type Spot = {show: string; episode: string; episode_id: string; position: number};

export type CheckHome =
  | {found: 'nothing_waiting'}
  | {found: 'added'}
  | {found: 'moved_on'; leader: string | null; home: Spot | null; here: Spot | null; watched_here: number}
  | {found: 'failed'; why: string};

export type Bring = 'add_watched' | 'use_this_spot' | 'discard';

export type Status = {
  lead?: Lead | null;
  follow?: Follow | null;
  phase: Phase;
  message: string;
  // The playlist this computer plays, and every playlist it could switch to.
  playlist: string;
  playlists?: string[];
  round?: RoundEntry[];
  // Index into `round` of the entry currently playing (mpv playlist-pos).
  round_pos?: number;
  // The round's watched episodes, by episode_id. A tick in the queue means
  // this, never a place above the playing entry (SHOWS-38).
  round_watched?: string[];
  round_id?: number | null;
  last_advance?: AdvanceResult;
  playback?: Playback;
  database?: {
    path?: string;
    authoritative: boolean;
    revision: number;
    reachable: boolean;
    error: string | null;
    pending_watches: number;
    pending_leaves: number;
    // The phone's inbox on the NAS; see desktop-status.md.
    inbox?: {
      path: string;
      waiting: number;
      last_applied_at: string | null;
      last_error: string | null;
    };
  };
  file_sync?: FileSyncStatus;
  file_copy?: FileCopyStatus;
  alerts?: StatusAlert[];
  /** The episode playback stands on because its file can't be opened. */
  unopened?: {
    episode_id: string;
    show_name: string;
    // Not 0 when its downloaded file was deleted: how many of the round's were.
    gone: number;
    reason: string;
    local_path: string;
    source_path: string;
  } | null;
  window_maximized?: boolean;
  window_fullscreen?: boolean;
  window_on_top?: boolean;
};

export type Show = {
  id: string;
  playlist: string;
  name: string;
  root_path: string;
  date_added: string;
  removed_at?: string;
};

export type HistoryEvent = {
  episode_id: string;
  relative_path: string;
  played_at: string;
};

export async function getStatus(): Promise<Status> {
  const r = await fetch('/status');
  if (!r.ok) throw new Error(`/status ${r.status}`);
  return r.json();
}

export async function listShows(): Promise<Show[]> {
  const r = await fetch('/shows');
  if (!r.ok) throw new Error(`/shows ${r.status}`);
  return r.json();
}

export async function listHistory(showId: string): Promise<HistoryEvent[]> {
  const r = await fetch(`/history?show=${encodeURIComponent(showId)}`);
  if (!r.ok) throw new Error(`/history ${r.status}`);
  return r.json();
}

export type ShowProgress = {
  name: string;
  playlist: string;
  watched: number;
  total: number;
  removed: boolean;
};

export type Stats = {
  total_shows: number;
  active_shows: number;
  finished_shows: number;
  episodes_total: number;
  episodes_watched: number;
  per_show: ShowProgress[];
  recent: {show: string; relative_path: string; played_at: string}[];
  by_day: Record<string, number>;
};

export async function getStats(): Promise<Stats> {
  const r = await fetch('/stats');
  if (!r.ok) throw new Error(`/stats ${r.status}`);
  return r.json();
}


export type ControlResult = {
  ok: boolean;
  status: string;
  message: string;
};

// A control that didn't happen, and the server's word for why.
export class ControlError extends Error {
  constructor(message: string, readonly status: string) {
    super(message);
  }
}

export async function pause(paused: boolean): Promise<ControlResult> {
  return postControl(`/pause?state=${paused}`);
}

export async function takeOver(): Promise<ControlResult> {
  return postControl('/home/take-over');
}

export async function followSound(on: boolean): Promise<ControlResult> {
  return postControl('/follow', {on});
}

export async function followLater(byMs: number): Promise<ControlResult> {
  return postControl('/follow/later', {by_ms: byMs});
}

export async function goOffline(): Promise<ControlResult> {
  return postControl('/home/offline', {confirmed: true});
}

export async function bringHome(choice: Bring): Promise<ControlResult> {
  return postControl('/home/bring', {choice});
}

export async function checkHome(): Promise<CheckHome> {
  const r = await fetch('/home/check', {method: 'POST'});
  if (!r.ok) throw new Error(`/home/check ${r.status}`);
  return r.json();
}

async function postControl(path: string, body?: unknown): Promise<ControlResult> {
  const r = await fetch(path, {
    method: 'POST',
    ...(body === undefined
      ? {}
      : {
          headers: {'Content-Type': 'application/json'},
          body: JSON.stringify(body),
        }),
  });
  const data = await r.json().catch(() => ({
    ok: false,
    status: 'invalid_response',
    message: `${path} returned ${r.status}`,
  }));
  if (!r.ok || !data.ok) {
    throw new ControlError(data.message || `${path} ${r.status}`, data.status ?? '');
  }
  return data;
}

export async function skip(): Promise<ControlResult> {
  return postControl('/skip');
}

// Step back to the previous show in the current round (navigation only — going
// back never marks anything watched).
export async function previous(): Promise<ControlResult> {
  return postControl('/prev');
}

// Play another playlist on this computer, from where it was left.
export async function selectPlaylist(playlist: string): Promise<ControlResult> {
  return postControl('/playlist', {playlist});
}

export async function playShow(showId: string): Promise<ControlResult> {
  return postControl('/play-show', {show_id: showId});
}

export async function markShowWatched(showId: string): Promise<void> {
  const r = await fetch('/library/mark-watched', {method: 'POST', body: JSON.stringify({show_id: showId})});
  if (!r.ok) {
    const msg = await r.json().catch(() => ({}));
    throw new Error(msg.message || `Failed to mark watched: ${r.status}`);
  }
}

export async function markShowUnwatched(showId: string): Promise<void> {
  const r = await fetch('/library/mark-unwatched', {method: 'POST', body: JSON.stringify({show_id: showId})});
  if (!r.ok) {
    const msg = await r.json().catch(() => ({}));
    throw new Error(msg.message || `Failed to mark unwatched: ${r.status}`);
  }
}
// Re-roll the current show's next-round pick without marking it watched
// (server contract D1-D3). The runner jumps to the next entry too.
export async function defer(): Promise<ControlResult> {
  return postControl('/defer');
}

// Toggle the Qt window between windowed and fullscreen.
export async function toggleFullscreen(): Promise<ControlResult> {
  return postControl('/fullscreen');
}

// Set whether the window floats above others (pin / topmost Z-order). This is an
// idempotent set, not a flip: the caller passes the desired state (`!current`),
// so a single click that reaches the host as two POSTs lands on the same state
// instead of cancelling itself out.
export async function setStayOnTop(onTop: boolean, from?: boolean): Promise<ControlResult> {
  return postControl('/stay-on-top', {on_top: onTop, from});
}

export async function seekPercent(percent: number): Promise<ControlResult> {
  return postControl('/seek', {percent});
}

export async function seekRelative(seconds: number): Promise<ControlResult> {
  return postControl('/seek', {seconds});
}

export async function setVolume(volume: number): Promise<void> {
  const r = await fetch('/volume', {method: 'POST', body: JSON.stringify({volume})});
  if (!r.ok) throw new Error(`/volume ${r.status}`);
}

export async function setSub(sid: number | string): Promise<ControlResult> {
  return postControl('/sub', {sid});
}

export async function setAudio(aid: number | string): Promise<ControlResult> {
  return postControl('/audio', {aid});
}

// Manual "check connectivity" / reconcile — push queued changes + pull.
export async function reloadRound(): Promise<ControlResult> {
  return postControl('/round/reload');
}

// ── library management (desktop scans the dir and commits to the NAS DB) ──
export async function addShow(
  name: string,
  root_path: string,
  playlist: string,
): Promise<{id: string; episodes: number}> {
  const r = await fetch('/library/add', {
    method: 'POST',
    body: JSON.stringify({name, root_path, playlist}),
  });
  if (!r.ok) {
    const msg = await r.json().catch(() => ({}));
    throw new Error(msg.error || `add failed (${r.status})`);
  }
  return r.json();
}

export async function previewShow(root_path: string): Promise<string[]> {
  const r = await fetch('/library/preview', {
    method: 'POST',
    body: JSON.stringify({root_path}),
  });
  if (!r.ok) {
    const msg = await r.json().catch(() => ({}));
    throw new Error(msg.error || `preview failed (${r.status})`);
  }
  const data = await r.json();
  return data.episodes;
}

export async function pickFolder(): Promise<string | null> {
  const r = await fetch('/library/pick-folder', { method: 'POST' });
  const data = await r.json();
  return data.path;
}

export interface NextRoundEpisode {
  show_id: string;
  show_name: string;
  episode_id: string;
  relative_path: string;
}

export async function getNextRound(): Promise<NextRoundEpisode[]> {
  const r = await fetch('/library/next-round');
  if (!r.ok) {
    throw new Error(`failed to get next round (${r.status})`);
  }
  const data = await r.json();
  return data.next_round || [];
}

export type ShowNewEpisodes = {
  show_id: string;
  show_name: string;
  new_episodes: string[];
};

export async function detectNewEpisodes(): Promise<ShowNewEpisodes[]> {
  const r = await fetch('/library/detect-new-episodes', { method: 'POST' });
  if (!r.ok) {
    const err = await r.json().catch(() => ({}));
    throw new Error(err.error || `Failed to detect new episodes (${r.status})`);
  }
  const data = await r.json();
  return data.shows || [];
}

export async function detectNewFolders(parentPath: string): Promise<string[]> {
  const r = await fetch('/library/detect-unadded', {
    method: 'POST',
    body: JSON.stringify({ parent_path: parentPath }),
  });
  if (!r.ok) {
    const err = await r.json().catch(() => ({}));
    throw new Error(err.error || `Failed to detect new folders (${r.status})`);
  }
  const data = await r.json();
  return data.unadded || [];
}

export async function removeShow(show_id: string): Promise<void> {
  const r = await fetch('/library/remove', {method: 'POST', body: JSON.stringify({show_id})});
  if (!r.ok) {
    const msg = await r.json().catch(() => ({}));
    throw new Error(msg.message || `remove failed (${r.status})`);
  }
}

export async function updateShow(
  show_id: string,
  fields: {name?: string; root_path?: string; playlist?: string},
): Promise<void> {
  const r = await fetch('/library/update', {method: 'POST', body: JSON.stringify({show_id, ...fields})});
  if (!r.ok) {
    const msg = await r.json().catch(() => ({}));
    throw new Error(msg.message || `update failed (${r.status})`);
  }
}

export async function rescanShow(show_id: string, episodes?: string[]): Promise<{added: number}> {
  const body: any = {show_id};
  if (episodes) body.episodes = episodes;
  const r = await fetch('/library/rescan', {method: 'POST', body: JSON.stringify(body)});
  if (!r.ok) throw new Error(`rescan failed (${r.status})`);
  return r.json();
}

export async function rescanWatchedShow(show_id: string, episodes?: string[]): Promise<{added: number}> {
  const body: any = {show_id};
  if (episodes) body.episodes = episodes;
  const r = await fetch('/library/rescan-watched', {method: 'POST', body: JSON.stringify(body)});
  if (!r.ok) throw new Error(`rescan watched failed (${r.status})`);
  return r.json();
}

export type BrowseItem = {
  name: string;
  path: string;
  is_drive?: boolean;
};

export async function browseDirectory(path?: string): Promise<BrowseItem[]> {
  const url = path ? `/library/browse?path=${encodeURIComponent(path)}` : '/library/browse';
  const r = await fetch(url);
  if (!r.ok) {
    const msg = await r.json().catch(() => ({}));
    throw new Error(msg.error || `browse failed (${r.status})`);
  }
  return r.json();
}

// Subscribe to the desktop status stream. The control server sends an initial
// snapshot immediately, then publishes runner/window/mpv updates as they occur.
export function subscribeStatus(onStatus: (s: Status) => void): () => void {
  let stopped = false;
  const events = new EventSource('/status/stream');

  getStatus()
    .then((status) => {
      if (!stopped) onStatus(status);
    })
    .catch(() => {});

  events.addEventListener('status', (event) => {
    if (stopped) return;
    try {
      onStatus(JSON.parse((event as MessageEvent<string>).data) as Status);
    } catch {
      // Ignore malformed frames; EventSource will keep the stream alive.
    }
  });

  events.onerror = () => {
    getStatus()
      .then((status) => {
        if (!stopped) onStatus(status);
      })
      .catch(() => {});
  };

  return () => {
    stopped = true;
    events.close();
  };
}

export async function minimizeWindow(): Promise<ControlResult> {
  return postControl('/window/minimize');
}

export async function maximizeWindow(): Promise<ControlResult> {
  return postControl('/window/maximize');
}

export async function closeWindow(): Promise<ControlResult> {
  return postControl('/window/close');
}

// Begin a native window move (caption drag). Used in pin mode, where the bare
// video surface is the drag handle — the host starts the standard move loop.
export async function beginWindowDrag(): Promise<ControlResult> {
  return postControl('/window/begin-drag');
}


export interface ShowDetailsEpisode {
  id: string;
  relative_path: string;
  position: number;
  watched_at: string | null;
  resume_pos: number | null;
}

export interface ShowDetailsResponse {
  show: {
    id: string;
    name: string;
    playlist: string;
    root_path: string;
  };
  all_episodes: ShowDetailsEpisode[];
  previous_episodes: ShowDetailsEpisode[];
  upcoming_episodes: ShowDetailsEpisode[];
  history: any[];
}

export async function fetchShowDetails(show_id: string): Promise<ShowDetailsResponse> {
  const r = await fetch('/library/show-details', {
    method: 'POST',
    body: JSON.stringify({ show_id }),
  });
  if (!r.ok) {
    throw new Error(`failed to fetch show details (${r.status})`);
  }
  return r.json();
}

// What the palette's info view shows. Each value is read from the build stamp or the
// running process; one the desktop could not read arrives as a sentence saying so.
export type AppInfo = {
  repo: string;
  repo_url: string | null;
  version: string;
  built_unix: number | null;
  built: string;
  executable: string;
  checkout: string;
};

export async function getInfo(): Promise<AppInfo> {
  const r = await fetch('/info');
  if (!r.ok) throw new Error(`/info ${r.status}`);
  return r.json();
}
