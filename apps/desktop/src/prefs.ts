import type { Settings } from './protocol';

/** Kept by the window. The worker forgets its settings when it ends. */
export interface Prefs extends Partial<Pick<Settings, 'max_active' | 'max_per_host' | 'max_segments' | 'rate_limit'>> {
  look: 'system' | 'light' | 'dark';
  folder: string;
  panel: boolean;
}

const KEY = 'prefs';

export function load(): Prefs {
  const usual: Prefs = { look: 'dark', folder: '', panel: true };
  try {
    return { ...usual, ...JSON.parse(localStorage.getItem(KEY) ?? '{}') };
  } catch {
    return usual;
  }
}

export const save = (p: Prefs) => localStorage.setItem(KEY, JSON.stringify(p));

export const workerSettings = ({ max_active, max_per_host, max_segments, rate_limit }: Partial<Prefs>) =>
  Object.fromEntries(
    Object.entries({ max_active, max_per_host, max_segments, rate_limit }).filter(([, v]) => v != null),
  ) as Partial<Settings>;
