import { KINDS, size, STATES, stateOf, type State } from '../model';
import type { Item, Kind } from '../protocol';
import { Icon, kindPaths, paths } from './icons';

export type View = 'all' | State | Kind;

export const inView = (view: View, i: Item) => view === 'all' || stateOf(i) === view || i.kind === view;

export const viewName = (view: View) =>
  view === 'all' ? 'All' : view in STATES ? STATES[view as State] : KINDS[view as Kind];

interface Props {
  items: Item[];
  view: View;
  setView: (v: View) => void;
  disk: [free: number, total: number] | null;
}

export function Sidebar({ items, view, setView, disk }: Props) {
  const count = (v: View) => items.filter((i) => inView(v, i)).length;
  const tab = (v: View, icon: string) => {
    const on = view === v;
    const n = count(v);
    const color = v === 'failed' && n ? 'var(--bad)' : on ? 'var(--color-amber)' : 'var(--soft)';
    return (
      <button
        key={v}
        aria-pressed={on}
        onClick={() => setView(v)}
        className={`flex h-[30px] shrink-0 items-center gap-2.5 rounded-md px-2.5 text-left ${on ? 'bg-on font-semibold' : 'hover:bg-hover'}`}
      >
        <Icon d={icon} color={color} />
        <span className="flex-1">{viewName(v)}</span>
        <span className="font-normal text-soft">{n || ''}</span>
      </button>
    );
  };
  // The usual ones are always there, so that nothing moves when a download is added.
  const kinds: Kind[] = ['video', 'audio', 'document', 'archive', 'program'];
  const rare = (['image', 'other'] as Kind[]).filter((k) => view === k || count(k));
  return (
    <nav
      aria-label="Filters"
      className="flex w-[184px] shrink-0 flex-col gap-px overflow-y-auto border-r border-edge bg-side px-2 py-2.5"
    >
      {(['all', 'active', 'waiting', 'paused', 'finished', 'failed'] as const).map((v) => tab(v, paths[v]))}
      <div className="h-3 shrink-0" />
      {[...kinds, ...rare].map((k) => tab(k, kindPaths[k]))}
      {disk && (
        <div className="mt-auto flex flex-col gap-1.5 px-2.5 pt-4 pb-0.5">
          <span>{size(disk[0])} free</span>
          <span aria-hidden="true" className="h-1 overflow-hidden rounded-sm bg-track">
            <span
              className="block h-full bg-soft"
              style={{ width: `${100 - (disk[0] / Math.max(1, disk[1])) * 100}%` }}
            />
          </span>
        </div>
      )}
    </nav>
  );
}
