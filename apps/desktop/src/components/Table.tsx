import { ContextMenu } from 'radix-ui';
import { useEffect, useRef, useState, type KeyboardEvent, type MouseEvent, type ReactNode } from 'react';
import { bars, COLORS, part, rate, size, stateOf, statusText, when, type Bar } from '../model';
import type { Details, Item } from '../protocol';
import { Icon, kindPaths } from './icons';

export type SortKey = 'name' | 'size' | 'progress' | 'speed' | 'status' | 'added';
export interface Sort {
  key: SortKey | null;
  down: boolean;
}

const COLUMNS: { key: SortKey; name: string; width: string; right?: boolean }[] = [
  { key: 'name', name: 'Name', width: '34%' },
  { key: 'size', name: 'Size', width: '9%', right: true },
  { key: 'progress', name: 'Progress', width: '21%' },
  { key: 'speed', name: 'Speed', width: '10%', right: true },
  { key: 'status', name: 'Status', width: '16%' },
  { key: 'added', name: 'Added', width: '10%' },
];
/** Long histories are shown a page at a time. */
const PAGE = 300;

export interface MenuEntry {
  name: string;
  run: () => void;
  danger?: boolean;
}

interface Props {
  rows: Item[];
  details: Record<string, Details>;
  selected: string[];
  setSelected: (ids: string[]) => void;
  sort: Sort;
  setSort: (s: Sort) => void;
  menu: (i: Item) => MenuEntry[];
  onOpen: (i: Item) => void;
  onToggle: () => void;
  onRemove: () => void;
  empty: ReactNode;
}

export function Table(p: Props) {
  const [shown, setShown] = useState(PAGE);
  const [menuFor, setMenuFor] = useState<Item | null>(null);
  const anchor = useRef<string | null>(null);
  const grid = useRef<HTMLTableElement>(null);
  const rows = p.rows.slice(0, shown);
  const last = p.selected[p.selected.length - 1];

  const between = (id: string) => {
    const a = p.rows.findIndex((i) => i.id === (anchor.current ?? id));
    const b = p.rows.findIndex((i) => i.id === id);
    const ids = p.rows.slice(Math.min(a, b), Math.max(a, b) + 1).map((i) => i.id);
    return a <= b ? ids : ids.reverse();
  };
  const pick = (id: string, e: { ctrlKey: boolean; metaKey: boolean; shiftKey: boolean }) => {
    if (e.shiftKey) return p.setSelected(between(id));
    anchor.current = id;
    if (!e.ctrlKey && !e.metaKey) return p.setSelected([id]);
    const without = p.selected.filter((s) => s !== id);
    p.setSelected(without.length < p.selected.length ? without : [...without, id]);
  };

  useEffect(() => {
    if (last) document.getElementById(`row-${last}`)?.scrollIntoView({ block: 'nearest' });
  }, [last]);

  const onKeyDown = (e: KeyboardEvent) => {
    const at = p.rows.findIndex((i) => i.id === last);
    const move = (to: number) => {
      const next = rows[Math.max(0, Math.min(rows.length - 1, to))];
      if (next) pick(next.id, { ctrlKey: false, metaKey: false, shiftKey: e.shiftKey });
    };
    const actions: Record<string, () => void> = {
      ArrowDown: () => move(at + 1),
      ArrowUp: () => move(at < 0 ? 0 : at - 1),
      Home: () => move(0),
      End: () => move(rows.length - 1),
      Enter: () => at >= 0 && p.onOpen(p.rows[at]!),
      ' ': p.onToggle,
      Delete: p.onRemove,
    };
    const all = (e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'a';
    const action = all ? () => p.setSelected(p.rows.map((i) => i.id)) : actions[e.key];
    // Buttons in the header keep their own keys.
    if (!action || e.target !== grid.current) return;
    e.preventDefault();
    action();
  };

  const onContextMenu = (e: MouseEvent, i: Item) => {
    if (!p.selected.includes(i.id)) pick(i.id, { ctrlKey: false, metaKey: false, shiftKey: false });
    setMenuFor(i);
    e.currentTarget.scrollIntoView({ block: 'nearest' });
  };

  if (!p.rows.length) return <div className="min-h-0 flex-1 overflow-auto">{p.empty}</div>;
  return (
    <ContextMenu.Root>
      <div className="min-h-0 flex-1 overflow-auto">
        <ContextMenu.Trigger asChild onContextMenu={(e) => !(e.target as Element).closest('tbody') && e.preventDefault()}>
          <table
            ref={grid}
            role="grid"
            aria-label="Downloads"
            aria-multiselectable="true"
            aria-activedescendant={last && `row-${last}`}
            tabIndex={0}
            onKeyDown={onKeyDown}
            className="w-full min-w-[720px] table-fixed border-separate border-spacing-0"
          >
            <thead>
              <tr>
                {COLUMNS.map((c) => {
                  const on = p.sort.key === c.key;
                  return (
                    <th
                      key={c.key}
                      scope="col"
                      aria-sort={on ? (p.sort.down ? 'descending' : 'ascending') : undefined}
                      style={{ width: c.width }}
                      className={`sticky top-0 z-1 border-b border-edge bg-bg px-2.5 ${c.right ? 'text-right' : 'text-left'}`}
                    >
                      <button
                        className="-mx-1 h-7 rounded-sm px-1 font-medium text-soft hover:text-ink"
                        onClick={() =>
                          // Third click: back to the usual order.
                          p.setSort(!on ? { key: c.key, down: false } : p.sort.down ? { key: null, down: false } : { key: c.key, down: true })
                        }
                      >
                        {c.name}
                        {on && (p.sort.down ? ' ↓' : ' ↑')}
                      </button>
                    </th>
                  );
                })}
              </tr>
            </thead>
            <tbody>
              {rows.map((i) => (
                <Row
                  key={i.id}
                  item={i}
                  details={p.details[i.id]}
                  on={p.selected.includes(i.id)}
                  onClick={(e) => pick(i.id, e)}
                  onDoubleClick={() => p.onOpen(i)}
                  onContextMenu={(e) => onContextMenu(e, i)}
                />
              ))}
            </tbody>
          </table>
        </ContextMenu.Trigger>
        {p.rows.length > shown && (
          <button className="btn m-2" onClick={() => setShown(shown + PAGE)}>
            Show more ({p.rows.length - shown} left)
          </button>
        )}
      </div>
      <ContextMenu.Portal>
        <ContextMenu.Content className="z-10 w-[190px] rounded-[9px] border border-edge bg-pop p-1 shadow-xl">
          {menuFor &&
            p.menu(p.rows.find((i) => i.id === menuFor.id) ?? menuFor).map((m) => (
              <ContextMenu.Item
                key={m.name}
                onSelect={m.run}
                className={`flex h-7 items-center rounded-md px-2 outline-none data-[highlighted]:bg-on ${m.danger ? 'text-bad' : ''}`}
              >
                {m.name}
              </ContextMenu.Item>
            ))}
        </ContextMenu.Content>
      </ContextMenu.Portal>
    </ContextMenu.Root>
  );
}

interface RowProps {
  item: Item;
  details?: Details;
  on: boolean;
  onClick: (e: MouseEvent) => void;
  onDoubleClick: () => void;
  onContextMenu: (e: MouseEvent) => void;
}

const cell = 'h-[38px] truncate px-2.5';

function Row({ item: i, details, on, ...events }: RowProps) {
  const state = stateOf(i);
  const color = { failed: 'text-bad', finished: 'text-ok', active: '', waiting: 'text-soft', paused: 'text-soft' }[state];
  const status = statusText(i);
  const percent = Math.floor(part(i) * 100);
  return (
    <tr id={`row-${i.id}`} aria-selected={on} className={on ? 'bg-on' : 'hover:bg-hover'} {...events}>
      <th scope="row" title={i.filename} className={`${cell} text-left font-medium`}>
        <span className="flex items-center gap-2.5">
          <Icon d={kindPaths[i.kind]} size={18} color="var(--soft)" />
          <span className="truncate">{i.filename}</span>
        </span>
      </th>
      <td className={`${cell} text-right`}>{i.total || i.downloaded ? size(i.total ?? i.downloaded) : ''}</td>
      <td className={cell}>
        <span className="flex items-center gap-2.5">
          <ProgressBar item={i} details={details} percent={percent} />
          <span className="w-[34px] text-right">{i.total || state === 'finished' ? `${percent}%` : ''}</span>
        </span>
      </td>
      <td className={`${cell} text-right`}>{i.status === 'downloading' ? rate(i.speed) : ''}</td>
      <td className={`${cell} ${color}`} title={state === 'failed' ? (i.error ?? '') : status}>
        {status}
      </td>
      <td className={`${cell} text-soft`}>{when(i.added_at)}</td>
    </tr>
  );
}

function ProgressBar({ item: i, details, percent }: { item: Item; details?: Details; percent: number }) {
  const state = stateOf(i);
  const total = i.total ?? 0;
  let stretches: Bar[] = [{ start: 0, end: i.downloaded, color: 'var(--earlier)' }];
  if (details && total && state !== 'finished') stretches = bars(details);
  if (state === 'finished') stretches = [{ start: 0, end: total || 1, color: 'var(--ok)' }];
  const unknown = !total && state === 'active';
  return (
    <span
      role="progressbar"
      aria-label={i.filename}
      aria-valuemin={0}
      aria-valuemax={100}
      aria-valuenow={unknown ? undefined : percent}
      className="relative h-1.5 flex-1 overflow-hidden rounded-[3px] bg-track"
      style={{
        opacity: state === 'active' || state === 'finished' ? 1 : 0.6,
        background: unknown
          ? `repeating-linear-gradient(115deg, ${COLORS[0]} 0 8px, var(--track) 8px 16px)`
          : undefined,
      }}
    >
      {(total > 0 || state === 'finished') &&
        stretches.map((b, n) => (
          <span
            key={n}
            className="absolute inset-y-0"
            style={{
              left: `${(b.start / (total || 1)) * 100}%`,
              width: `${((b.end - b.start) / (total || 1)) * 100}%`,
              background: b.color,
            }}
          />
        ))}
    </span>
  );
}
