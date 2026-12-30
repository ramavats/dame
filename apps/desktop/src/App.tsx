import { getCurrentWindow } from '@tauri-apps/api/window';
import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { AddDialog, CancelDialog, LinkDialog, SettingsDialog } from './components/Dialogs';
import { DetailsPanel } from './components/DetailsPanel';
import { Icon, paths } from './components/icons';
import { inView, Sidebar, viewName, type View } from './components/Sidebar';
import { Table, type MenuEntry, type Sort } from './components/Table';
import { TitleBar } from './components/TitleBar';
import { COLORS, host, part, rate, stateOf, type State } from './model';
import * as prefsStore from './prefs';
import { asFailure, desktop, worker, type Details, type Failure, type Item, type StartInfo } from './protocol';

type Open = { kind: 'add'; text: string } | { kind: 'settings' } | { kind: 'link'; id: string } | { kind: 'cancel'; ids: string[] };

const RANK: Record<State, number> = { active: 0, waiting: 1, failed: 2, paused: 3, finished: 4 };
const URGENCY = { high: 0, normal: 1, low: 2 };
const LIMITS = [0, 50e6, 20e6, 10e6, 5e6, 2e6, 1e6, 500e3];

export function App() {
  const [items, setItems] = useState<Item[] | null>(null);
  const [details, setDetails] = useState<Record<string, Details>>({});
  const [failure, setFailure] = useState<Failure | null>(null);
  const [selected, setSelected] = useState<string[]>([]);
  const [view, setView] = useState<View>('all');
  const [query, setQuery] = useState('');
  const [sort, setSort] = useState<Sort>({ key: null, down: false });
  const [open, setOpen] = useState<Open | null>(null);
  const [toast, setToast] = useState<{ text: string; bad: boolean } | null>(null);
  const [prefs, setPrefs] = useState(prefsStore.load);
  const [info, setInfo] = useState<StartInfo | null>(null);
  const [disk, setDisk] = useState<[number, number] | null>(null);

  // ---- What to show

  const all = useMemo(() => items ?? [], [items]);
  const rows = useMemo(() => {
    const q = query.trim().toLowerCase();
    const value = (i: Item): string | number => {
      switch (sort.key) {
        case 'name':
          return i.filename.toLowerCase();
        case 'size':
          return i.total ?? i.downloaded;
        case 'progress':
          return part(i);
        case 'speed':
          return i.speed;
        case 'added':
          return i.added_at;
        default:
          return RANK[stateOf(i)];
      }
    };
    const direction = sort.down ? -1 : 1;
    return all
      .filter((i) => inView(view, i) && (!q || `${i.filename} ${host(i.url)}`.toLowerCase().includes(q)))
      .sort((a, b) => {
        const [x, y] = [value(a), value(b)];
        const order = (x < y ? -1 : x > y ? 1 : 0) * direction;
        // Waiting ones in the order they will start, the others newest first.
        const queue = stateOf(a) === 'waiting' && stateOf(b) === 'waiting' && !sort.key;
        if (queue) return URGENCY[a.priority] - URGENCY[b.priority] || a.added_at - b.added_at;
        return order || b.added_at - a.added_at;
      });
  }, [all, view, query, sort]);

  // Only what can be seen: nothing hidden by a filter may be removed by accident.
  const chosen = rows.filter((i) => selected.includes(i.id));
  const picked = chosen.find((i) => i.id === selected[selected.length - 1])?.id ?? chosen[0]?.id;

  // ---- Talking to the worker

  const wanted = useRef<string | undefined>(undefined);
  wanted.current = prefs.panel ? picked : undefined;
  const calm = useRef(false);
  const polling = useRef<Promise<void> | null>(null);
  const poll = useCallback(async () => {
    try {
      const all = await worker.list();
      const ids = all.filter((i) => i.running && stateOf(i) === 'active').map((i) => i.id);
      const pick = wanted.current;
      if (pick && !ids.includes(pick) && all.some((i) => i.id === pick)) ids.push(pick);
      const found: Record<string, Details> = {};
      for (const id of ids) found[id] = await worker.inspect(id);
      calm.current = !all.some((i) => i.running && i.status !== 'completed');
      setItems(all);
      setDetails(found);
      setFailure(null);
    } catch (e) {
      setFailure(asFailure(e));
    }
  }, []);
  const refresh = useCallback(() => {
    // One at a time; a request during a poll waits for the next one.
    const next = (polling.current ?? Promise.resolve()).then(poll);
    polling.current = next;
    return next;
  }, [poll]);

  useEffect(() => {
    let timer = 0;
    let ended = false;
    const loop = async () => {
      await refresh();
      if (!ended) timer = window.setTimeout(loop, document.hidden ? 3000 : calm.current ? 2000 : 500);
    };
    void (async () => {
      setInfo(await desktop.startInfo());
      const settings = prefsStore.workerSettings(prefsStore.load());
      // If this fails, the list will say why.
      if (Object.keys(settings).length) await worker.configure(settings).catch(() => {});
      await loop();
    })();
    return () => {
      ended = true;
      clearTimeout(timer);
    };
  }, [refresh]);

  const ready = items !== null || failure !== null;
  useEffect(() => {
    // Hidden until there is something to see, so it does not flash up empty.
    if (ready) void getCurrentWindow().show();
  }, [ready]);

  // ---- Preferences

  const change = useCallback((c: Partial<prefsStore.Prefs>) => {
    setPrefs((old) => {
      const next = { ...old, ...c };
      prefsStore.save(next);
      return next;
    });
  }, []);
  const folder = prefs.folder || info?.downloads || '';

  useEffect(() => {
    const system = window.matchMedia('(prefers-color-scheme: light)');
    const apply = () => {
      const light = prefs.look === 'light' || (prefs.look === 'system' && system.matches);
      document.documentElement.dataset.theme = light ? 'light' : 'dark';
    };
    apply();
    system.addEventListener('change', apply);
    return () => system.removeEventListener('change', apply);
  }, [prefs.look]);

  useEffect(() => {
    if (!folder) return;
    const look = () => void desktop.freeSpace(folder).then(setDisk, () => setDisk(null));
    look();
    const timer = setInterval(look, 10_000);
    return () => clearInterval(timer);
  }, [folder]);

  // ---- Actions

  const say = useCallback((text: string, bad = false) => setToast({ text: text.charAt(0).toUpperCase() + text.slice(1), bad }), []);
  useEffect(() => {
    if (!toast) return;
    const timer = setTimeout(() => setToast(null), toast.bad ? 8000 : 3000);
    return () => clearTimeout(timer);
  }, [toast]);

  const act = useCallback(
    async (what: () => Promise<unknown>) => {
      try {
        await what();
      } catch (e) {
        say(asFailure(e).message, true);
      }
      await refresh();
    },
    [refresh, say],
  );
  /** Carries on with the others if one fails. */
  const each = (list: Item[], what: (id: string) => Promise<unknown>) =>
    act(async () => {
      const results = await Promise.allSettled(list.map((i) => what(i.id)));
      const bad = results.find((r) => r.status === 'rejected');
      if (bad) throw bad.reason;
    });

  const canPause = (i: Item) => ['active', 'waiting'].includes(stateOf(i));
  const canResume = (i: Item) => ['paused', 'failed'].includes(stateOf(i));
  const busy = all.some(canPause);
  const finished = (i: Item) => stateOf(i) === 'finished';

  const pause = (list: Item[]) => each(list.filter(canPause), worker.pause);
  const resume = (list: Item[]) => each(list.filter(canResume), worker.start);
  const reallyRemove = (list: Item[]) =>
    act(async () => {
      for (const i of list) if (!finished(i)) await worker.cancel(i.id);
      await worker.remove(list.map((i) => i.id));
      setSelected([]);
      const kept = list.every(finished);
      const name = list.length === 1 ? list[0]!.filename : `${list.length} downloads`;
      say(kept ? `${name} removed from the list. Files are kept` : `${name} removed`);
    });
  const remove = (list: Item[]) => {
    const unfinished = list.filter((i) => !finished(i) && i.downloaded > 0);
    if (unfinished.length) setOpen({ kind: 'cancel', ids: list.map((i) => i.id) });
    else if (list.length) void reallyRemove(list);
  };
  const toggle = (list: Item[]) => (list.some(canPause) ? pause(list) : resume(list));
  const copy = (i: Item) => act(() => navigator.clipboard.writeText(i.url).then(() => say('Link copied')));
  const openItem = (i: Item) => {
    if (finished(i)) void act(() => desktop.openFile(i.id));
    else if (stateOf(i) !== 'failed') void toggle([i]);
    else setOpen({ kind: 'link', id: i.id });
  };

  const menu = (i: Item): MenuEntry[] => {
    if (chosen.length > 1) {
      return [
        ...(chosen.some(canResume) ? [{ name: 'Resume', run: () => void resume(chosen) }] : []),
        ...(chosen.some(canPause) ? [{ name: 'Pause', run: () => void pause(chosen) }] : []),
        { name: `Remove ${chosen.length} downloads`, run: () => remove(chosen), danger: true },
      ];
    }
    const state = stateOf(i);
    return [
      ...(finished(i) && i.kind !== 'program' ? [{ name: 'Open file', run: () => openItem(i) }] : []),
      ...(canPause(i) ? [{ name: 'Pause', run: () => void pause([i]) }] : []),
      ...(canResume(i) ? [{ name: state === 'failed' ? 'Try again' : 'Resume', run: () => void resume([i]) }] : []),
      ...(canResume(i) ? [{ name: 'Change link', run: () => setOpen({ kind: 'link', id: i.id }) }] : []),
      { name: 'Show in folder', run: () => void act(() => desktop.showFile(i.id)) },
      { name: 'Copy link', run: () => void copy(i) },
      { name: finished(i) ? 'Remove from list' : 'Cancel download', run: () => remove([i]), danger: true },
    ];
  };

  useEffect(() => {
    const typing = (e: Event) => (e.target as Element | null)?.closest?.('input, textarea, select, [role=dialog]');
    const onKey = (e: KeyboardEvent) => {
      if (!e.ctrlKey && !e.metaKey) return;
      const key = e.key.toLowerCase();
      if (key === 'n' && !document.querySelector('[role=dialog]')) setOpen({ kind: 'add', text: '' });
      else if (key === 'f') document.getElementById('find')?.focus();
      // These would reload or print the page, which makes no sense in an app.
      else if (!['r', 'p'].includes(key)) return;
      e.preventDefault();
    };
    const onPaste = (e: ClipboardEvent) => {
      const text = e.clipboardData?.getData('text') ?? '';
      if (!typing(e) && text.trim()) setOpen({ kind: 'add', text: text.trim() });
    };
    const onMenu = (e: Event) => !typing(e) && e.preventDefault();
    document.addEventListener('keydown', onKey);
    document.addEventListener('paste', onPaste);
    document.addEventListener('contextmenu', onMenu);
    return () => {
      document.removeEventListener('keydown', onKey);
      document.removeEventListener('paste', onPaste);
      document.removeEventListener('contextmenu', onMenu);
    };
  }, []);

  const shown = prefs.panel && picked ? details[picked] : undefined;
  const count = (s: State) => all.filter((i) => stateOf(i) === s).length;
  const limit = prefs.rate_limit ?? 0;
  if (!ready) return null;

  const dialogItem = open?.kind === 'link' ? all.find((i) => i.id === open.id) : undefined;
  const close = () => setOpen(null);
  return (
    <div className="flex h-full flex-col">
      <TitleBar
        mac={info?.platform === 'macos'}
        query={query}
        setQuery={setQuery}
        canResume={chosen.some(canResume)}
        canPause={chosen.some(canPause)}
        canRemove={chosen.length > 0}
        busy={busy}
        canToggleAll={busy || all.some((i) => stateOf(i) === 'paused' && i.status !== 'cancelled')}
        on={{
          add: () => setOpen({ kind: 'add', text: '' }),
          resume: () => void resume(chosen),
          pause: () => void pause(chosen),
          remove: () => remove(chosen),
          toggleAll: () =>
            void (busy ? act(worker.pauseAll) : resume(all.filter((i) => stateOf(i) === 'paused' && i.status !== 'cancelled'))),
          settings: () => setOpen({ kind: 'settings' }),
        }}
      />
      {failure && (
        <div role="alert" className="flex shrink-0 items-center gap-3 border-b border-edge bg-pop px-4 py-2 text-bad">
          <span className="flex-1 select-text">
            {failure.other_version
              ? 'Another version of Dame is running in the background. Restart it to continue here.'
              : failure.message}
          </span>
          {failure.other_version && (
            <button className="btn-line text-ink" onClick={() => void act(desktop.restartWorker)}>
              Restart it
            </button>
          )}
        </div>
      )}
      <div className="flex min-h-0 flex-1">
        <Sidebar items={all} view={view} setView={setView} disk={disk} />
        <main className="flex min-w-0 flex-1 flex-col">
          <Table
            rows={rows}
            details={details}
            selected={selected.filter((id) => chosen.some((i) => i.id === id))}
            setSelected={setSelected}
            sort={sort}
            setSort={setSort}
            menu={menu}
            onOpen={openItem}
            onToggle={() => void toggle(chosen)}
            onRemove={() => remove(chosen)}
            empty={
              <Empty
                first={!all.length}
                query={query.trim()}
                view={view}
                onAdd={() => setOpen({ kind: 'add', text: '' })}
              />
            }
          />
          {shown && (
            <DetailsPanel
              key={shown.item.id}
              details={shown}
              onOpen={() => openItem(shown.item)}
              onShow={() => void act(() => desktop.showFile(shown.item.id))}
              onCopy={() => void copy(shown.item)}
              onChangeLink={() => setOpen({ kind: 'link', id: shown.item.id })}
              onPriority={(p) => void act(() => worker.setPriority(shown.item.id, p))}
              onKind={(k) => void act(() => worker.setKind(shown.item.id, k))}
            />
          )}
        </main>
      </div>
      <footer className="flex h-8 shrink-0 items-center gap-4 border-t border-edge bg-bar pr-2 pl-3.5">
        <span className="flex min-w-[92px] items-center gap-1.5 font-semibold">
          <Icon d={paths.down} size={14} />
          {rate(all.reduce((sum, i) => sum + (i.running ? i.speed : 0), 0))}
        </span>
        <label className="flex items-center gap-1.5 text-soft">
          Limit
          <select
            id="limit"
            value={limit}
            onChange={(e) => {
              const rate_limit = Number(e.target.value);
              change({ rate_limit });
              void act(() => worker.configure({ rate_limit }));
            }}
            className="field h-6 px-1 text-ink"
          >
            {LIMITS.map((l) => (
              <option key={l} value={l}>
                {l ? rate(l).replace('.0', '') : 'None'}
              </option>
            ))}
          </select>
        </label>
        <span className="text-soft">
          {chosen.length > 1 ? `${chosen.length} selected` : `${count('active')} downloading, ${count('waiting')} waiting`}
        </span>
        <button
          className="btn ml-auto h-6 text-soft"
          aria-pressed={prefs.panel}
          onClick={() => change({ panel: !prefs.panel })}
        >
          <Icon d={paths.panel} size={14} />
          Details
        </button>
      </footer>

      {open?.kind === 'add' && (
        <AddDialog
          initial={open.text}
          items={all}
          folder={folder}
          setFolder={(folder) => change({ folder })}
          onDone={(added, paused) => {
            setView('all');
            setQuery('');
            setSelected(added.slice(-1).map((i) => i.id));
            const what = added.length === 1 ? 'Download' : `${added.length} downloads`;
            say(paused ? `${what} saved for later` : `${what} added`);
            void refresh();
          }}
          onClose={close}
        />
      )}
      {open?.kind === 'settings' && (
        <SettingsDialog
          prefs={prefs}
          version={info?.version ?? ''}
          change={(c) => {
            change(c);
            const settings = prefsStore.workerSettings(c);
            if (Object.keys(settings).length) void act(() => worker.configure(settings));
          }}
          onClose={close}
        />
      )}
      {dialogItem && <LinkDialog item={dialogItem} onDone={() => void refresh()} onClose={close} />}
      {open?.kind === 'cancel' && all.some((i) => open.ids.includes(i.id) && !finished(i)) && (
        <CancelDialog
          items={all.filter((i) => open.ids.includes(i.id) && !finished(i))}
          onConfirm={() => void reallyRemove(all.filter((i) => open.ids.includes(i.id)))}
          onClose={close}
        />
      )}
      <div aria-live="polite" className="pointer-events-none fixed bottom-10 left-1/2 z-30 w-max max-w-[60ch] -translate-x-1/2">
        {toast && (
          <div className={`rounded-lg px-3 py-2 font-medium break-words shadow-lg ${toast.bad ? 'bg-bad text-bg' : 'bg-ink text-bg'}`}>
            {toast.text}
          </div>
        )}
      </div>
    </div>
  );
}

function Empty({ first, query, view, onAdd }: { first: boolean; query: string; view: View; onAdd: () => void }) {
  return (
    <div className="flex h-full min-h-[240px] flex-col items-center justify-center gap-2 p-6 text-center">
      {first && (
        <div aria-hidden="true" className="mb-3.5 grid grid-cols-[repeat(20,9px)] gap-[3px]">
          {Array.from({ length: 80 }, (_, i) => {
            const line = Math.floor(i / 20);
            return (
              <span
                key={i}
                className="h-[9px] rounded-[2px] bg-track"
                style={{ background: i % 20 < [13, 8, 10, 5][line]! ? COLORS[line] : undefined }}
              />
            );
          })}
        </div>
      )}
      <h2 className="text-[17px] font-semibold">
        {first ? 'Paste a link to download it' : query ? `No download matches “${query}”` : `Nothing under ${viewName(view)}`}
      </h2>
      <p className="max-w-[46ch] text-soft">
        {first
          ? 'If the connection drops or the computer restarts, Dame continues where it stopped.'
          : query
            ? 'Search looks at file names and websites.'
            : 'Choose All to see every download.'}
      </p>
      {first && (
        <button className="btn-go mt-2 h-8 px-4" onClick={onAdd}>
          Add download
        </button>
      )}
    </div>
  );
}
