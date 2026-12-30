import type { Connection, Details, Item, Kind, Range } from './protocol';

export const COLORS = ['#f2a541', '#4fb3a5', '#6c9be0', '#d9737a'];
/** Data from before the last pause or retry: here, but not known who fetched it. */
export const EARLIER = 'var(--earlier)';

/** What the user sees as the state. Several engine states look the same to them. */
export type State = 'active' | 'waiting' | 'paused' | 'failed' | 'finished';

export const STATES: Record<State, string> = {
  active: 'Downloading',
  waiting: 'Waiting',
  paused: 'Paused',
  finished: 'Finished',
  failed: 'Failed',
};

export const KINDS: Record<Kind, string> = {
  video: 'Video',
  audio: 'Audio',
  image: 'Pictures',
  document: 'Documents',
  archive: 'Archives',
  program: 'Programs',
  other: 'Other',
};

export function stateOf(i: Item): State {
  switch (i.status) {
    case 'downloading':
    case 'verifying':
    case 'retrying':
      return 'active';
    case 'queued':
      // Still in the queue, but nobody is working through it.
      return i.running ? 'waiting' : 'paused';
    case 'completed':
      return 'finished';
    case 'failed':
      return 'failed';
    default:
      return 'paused';
  }
}

export function size(bytes: number): string {
  let n = bytes;
  for (const unit of ['B', 'KB', 'MB', 'GB']) {
    if (n < 999.5) return unit === 'B' ? `${n} B` : `${n < 9.95 ? n.toFixed(1) : Math.round(n)} ${unit}`;
    if (unit === 'MB' && n < 999_500) return `${(n / 1000).toFixed(1)} GB`;
    n /= 1000;
  }
  return `${n.toFixed(1)} TB`;
}

export function rate(bytes: number): string {
  if (bytes < 999.5) return `${Math.round(bytes)} B/s`;
  if (bytes < 999_500) return `${Math.round(bytes / 1000)} KB/s`;
  return `${(bytes / 1e6).toFixed(1)} MB/s`;
}

export function timeLeft(i: Item): string {
  if (!i.total || i.speed <= 0) return '';
  const s = Math.max(1, Math.round((i.total - i.downloaded) / i.speed));
  if (s < 60) return `${s} s left`;
  if (s < 3600) return `${Math.round(s / 60)} min left`;
  if (s < 48 * 3600) return `${Math.floor(s / 3600)} h ${Math.round((s % 3600) / 60)} min left`;
  return `${Math.round(s / 86400)} days left`;
}

export function statusText(i: Item): string {
  switch (i.status) {
    case 'verifying':
      return 'Checking the file';
    case 'retrying':
      return i.retry_in ? `Trying again in ${i.retry_in} s` : 'Trying again';
    case 'downloading':
      return i.total ? timeLeft(i) || 'Starting' : 'Size unknown';
    case 'cancelled':
      return 'Cancelled';
    default:
      return i.status === 'queued' && !i.running ? 'Stopped' : STATES[stateOf(i)];
  }
}

export function part(i: Item): number {
  if (i.status === 'completed') return 1;
  return i.total ? Math.min(1, i.downloaded / i.total) : 0;
}

export function when(ms: number, now = new Date()): string {
  const d = new Date(ms);
  const day = (x: Date) => new Date(x.getFullYear(), x.getMonth(), x.getDate()).getTime();
  const days = Math.round((day(now) - day(d)) / 86_400_000);
  if (days === 0) return d.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
  if (days === 1) return 'Yesterday';
  const year = d.getFullYear() === now.getFullYear() ? undefined : 'numeric';
  return d.toLocaleDateString([], { day: 'numeric', month: 'short', year });
}

export function host(url: string): string {
  try {
    return new URL(url).hostname;
  } catch {
    return '';
  }
}

export const folderOf = (path: string) => path.replace(/[\\/][^\\/]*$/, '') || path;

export interface Bar {
  start: number;
  end: number;
  color: string;
}

export const colorOf = (connection: number) => COLORS[connection % COLORS.length]!;

/** Everything received so far as coloured stretches. Later ones go on top. */
export function bars(d: { ranges: Range[]; connections: Connection[] }): Bar[] {
  const earlier = d.ranges.map(([start, end]) => ({ start, end, color: EARLIER }));
  const now = d.connections.flatMap((c, i) =>
    c.pieces.map(([start, end]) => ({ start, end, color: colorOf(i) })),
  );
  return [...earlier, ...now].filter((b) => b.end > b.start);
}

/** The file as `count` cells. A cell shows what covers most of it, if at least half. */
export function pieceMap(d: Details, count: number): (string | null)[] {
  const total = d.item.total;
  if (!total) return [];
  const cells = Array.from({ length: count }, () => new Map<string, number>());
  const cell = total / count;
  for (const b of bars(d)) {
    for (let i = Math.floor(b.start / cell); i < count && i * cell < b.end; i++) {
      const covered = Math.min(b.end, (i + 1) * cell) - Math.max(b.start, i * cell);
      cells[i]!.set(b.color, (cells[i]!.get(b.color) ?? 0) + covered);
    }
  }
  return cells.map((c) => {
    const now = [...c].filter(([color]) => color !== EARLIER);
    const best = now.sort((a, b) => b[1] - a[1])[0];
    if (best && now.reduce((sum, x) => sum + x[1], 0) >= cell / 2) return best[0];
    return (c.get(EARLIER) ?? 0) >= cell / 2 ? EARLIER : null;
  });
}

export interface Link {
  text: string;
  /** Unset if this is not a usable link. */
  url?: string;
  name: string;
}

/** One link per line or word, without repeats. */
export function parseLinks(text: string): Link[] {
  const words = [...new Set(text.split(/\s+/).filter(Boolean))];
  return words.map((word) => {
    let url: URL;
    try {
      url = new URL(word);
    } catch {
      return { text: word, name: word };
    }
    if (!/^https?:$/.test(url.protocol)) return { text: word, name: word };
    const last = url.pathname.split('/').filter(Boolean).pop();
    let name = last ?? url.hostname;
    try {
      name = decodeURIComponent(name);
    } catch {
      // Keep it as written.
    }
    return { text: word, url: word, name };
  });
}

/** Lines of "Name: value". Returns the first line that is not one, if any. */
export function parseHeaders(text: string): { headers: [string, string][]; bad?: string } {
  const headers: [string, string][] = [];
  for (const line of text.split('\n').map((l) => l.trim())) {
    if (!line) continue;
    const colon = line.indexOf(':');
    if (colon < 1) return { headers, bad: line };
    headers.push([line.slice(0, colon).trim(), line.slice(colon + 1).trim()]);
  }
  return { headers };
}
