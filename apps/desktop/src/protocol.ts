// The same messages as in crates/dame-worker/src/protocol.rs.
import { invoke } from '@tauri-apps/api/core';

export type Status =
  | 'queued'
  | 'downloading'
  | 'verifying'
  | 'retrying'
  | 'paused'
  | 'completed'
  | 'failed'
  | 'cancelled';
export type Priority = 'low' | 'normal' | 'high';
export type Kind = 'video' | 'audio' | 'image' | 'document' | 'archive' | 'program' | 'other';
export type Range = [start: number, end: number];

export interface Item {
  id: string;
  url: string;
  path: string;
  part_path: string;
  filename: string;
  kind: Kind;
  kind_chosen: boolean;
  added_at: number;
  status: Status;
  running: boolean;
  downloaded: number;
  total: number | null;
  speed: number;
  priority: Priority;
  rate_limit: number | null;
  has_checksum: boolean;
  notice: string | null;
  error: string | null;
  retry_in: number | null;
}

export interface Connection {
  open: boolean;
  speed: number;
  pieces: Range[];
}

export interface Details {
  item: Item;
  ranges: Range[];
  connections: Connection[];
  speeds: number[];
}

export interface Settings {
  max_active: number | null;
  max_per_host: number | null;
  max_segments: number | null;
  max_retries: number | null;
  /** Zero means no limit. */
  rate_limit: number | null;
}

export interface NewDownload {
  url: string;
  dest_dir: string;
  filename: string | null;
  sha256: string | null;
  headers: [string, string][];
  priority: Priority;
  paused: boolean;
}

export interface Failure {
  message: string;
  other_version: boolean;
}

export interface StartInfo {
  downloads: string | null;
  platform: string;
  version: string;
}

export function asFailure(e: unknown): Failure {
  if (e && typeof e === 'object' && 'message' in e) {
    return { other_version: false, ...e, message: String(e.message) };
  }
  return { message: String(e), other_version: false };
}

type Reply =
  | 'done'
  | { item: Item }
  | { items: Item[] }
  | { details: Details }
  | { settings: Settings };

async function ask<K extends string>(request: unknown, key: K) {
  const reply = await invoke<Reply>('request', { request });
  if (typeof reply !== 'object' || !(key in reply)) throw new Error('unexpected answer');
  return (reply as Record<K, unknown>)[key];
}

const item = (request: unknown) => ask(request, 'item') as Promise<Item>;
const items = (request: unknown) => ask(request, 'items') as Promise<Item[]>;

export const worker = {
  list: () => items('list'),
  inspect: (id: string) => ask({ inspect: { id } }, 'details') as Promise<Details>,
  settings: () => ask('settings', 'settings') as Promise<Settings>,
  configure: (s: Partial<Settings>) => {
    const none = {
      max_active: null,
      max_per_host: null,
      max_segments: null,
      max_retries: null,
      rate_limit: null,
    };
    return invoke('request', { request: { configure: { ...none, ...s } } });
  },
  add: (d: NewDownload) => item({ add: d }),
  start: (id: string) => item({ start: { id, headers: [] } }),
  pause: (id: string) => item({ pause: { id } }),
  pauseAll: () => items('pause_all'),
  cancel: (id: string) => item({ cancel: { id, delete_partial: true } }),
  remove: (ids: string[]) => items({ remove: { ids } }),
  setUrl: (id: string, url: string, headers: [string, string][], start_over: boolean) =>
    item({ set_url: { id, url, headers, start_over } }),
  setPriority: (id: string, priority: Priority) => item({ set_priority: { id, priority } }),
  setKind: (id: string, kind: Kind | null) => item({ set_kind: { id, kind } }),
};

export const desktop = {
  startInfo: () => invoke<StartInfo>('start_info'),
  freeSpace: (folder: string) => invoke<[free: number, total: number] | null>('free_space', { folder }),
  pickFolder: (start: string) => invoke<string | null>('pick_folder', { start }),
  openFile: (id: string) => invoke<void>('open_file', { id }),
  showFile: (id: string) => invoke<void>('show_file', { id }),
  restartWorker: () => invoke<void>('restart_worker'),
};
