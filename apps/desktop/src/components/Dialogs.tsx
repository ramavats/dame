import { Dialog } from 'radix-ui';
import { useMemo, useState, type FormEvent, type ReactNode } from 'react';
import { parseHeaders, parseLinks, size, type Link } from '../model';
import type { Prefs } from '../prefs';
import { asFailure, desktop, worker, type Item } from '../protocol';
import { Icon, paths } from './icons';

export function Modal(p: { title: string; onClose: () => void; children: ReactNode }) {
  const [before] = useState(() => document.activeElement as HTMLElement | null);
  return (
    <Dialog.Root open onOpenChange={(open) => !open && p.onClose()}>
      <Dialog.Portal>
        <Dialog.Overlay className="fixed inset-0 z-20 bg-black/50" />
        <Dialog.Content
          aria-describedby={undefined}
          onCloseAutoFocus={(e) => {
            // Back to the list, so that its keys keep working.
            e.preventDefault();
            before?.focus();
          }}
          className="fixed top-1/2 left-1/2 z-20 max-h-[94vh] w-[min(480px,94vw)] -translate-1/2 overflow-auto rounded-xl border border-edge bg-pop px-[18px] pt-4 pb-[18px] shadow-2xl"
        >
          <Dialog.Title className="mb-3 text-base font-semibold">{p.title}</Dialog.Title>
          {p.children}
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  );
}

const area = 'field resize-y font-normal';

interface AddProps {
  initial: string;
  items: Item[];
  folder: string;
  setFolder: (f: string) => void;
  onDone: (added: Item[], paused: boolean) => void;
  onClose: () => void;
}

export function AddDialog(p: AddProps) {
  const [text, setText] = useState(p.initial);
  const [sum, setSum] = useState('');
  const [headerText, setHeaderText] = useState('');
  const [problem, setProblem] = useState('');
  const [busy, setBusy] = useState(false);
  const links = useMemo(() => parseLinks(text), [text]);
  const known = useMemo(() => new Set(p.items.map((i) => i.url)), [p.items]);
  const usable = links.filter((l) => l.url);

  const add = async (paused: boolean) => {
    const bad = links.find((l) => !l.url);
    const { headers, bad: badHeader } = parseHeaders(headerText);
    if (!links.length) return setProblem('Paste at least one link.');
    if (bad) return setProblem(`“${bad.text.slice(0, 60)}” is not a web address. It should start with https://`);
    if (badHeader) return setProblem(`“${badHeader.slice(0, 40)}” is not a header. It should look like Name: value`);
    if (sum.trim() && links.length > 1) return setProblem('A checksum belongs to one file, so add that link alone.');
    setBusy(true);
    setProblem('');
    const added: Item[] = [];
    try {
      for (const l of usable) {
        const d = { url: l.url!, dest_dir: p.folder, filename: null, sha256: sum.trim() || null, headers };
        added.push(await worker.add({ ...d, priority: 'normal', paused }));
      }
      p.onDone(added, paused);
      p.onClose();
    } catch (e) {
      // Leave only what is still to be added.
      setText(links.slice(added.length).map((l) => l.text).join('\n'));
      setProblem(asFailure(e).message);
      if (added.length) p.onDone(added, paused);
      setBusy(false);
    }
  };
  const submit = (e: FormEvent) => {
    e.preventDefault();
    void add(false);
  };

  return (
    <Modal title="Add download" onClose={p.onClose}>
      <form onSubmit={submit} className="flex flex-col gap-3">
        <label className="label">
          Links, one per line
          <textarea
            id="links"
            autoFocus
            rows={3}
            value={text}
            placeholder="https://"
            onChange={(e) => (setText(e.target.value), setProblem(''))}
            onKeyDown={(e) => e.key === 'Enter' && (e.ctrlKey || e.metaKey) && submit(e)}
            className={area}
          />
        </label>
        {usable.length > 0 && <Found links={usable} known={known} />}
        <div className="label">
          <label htmlFor="folder">Save to</label>
          <span className="flex gap-1.5">
            <input
              id="folder"
              value={p.folder}
              onChange={(e) => p.setFolder(e.target.value)}
              className="field h-8 min-w-0 flex-1 font-normal"
            />
            <button
              type="button"
              className="btn-line h-8 font-normal"
              onClick={async () => {
                const picked = await desktop.pickFolder(p.folder);
                if (picked) p.setFolder(picked);
              }}
            >
              <Icon d={paths.folder} />
              Choose
            </button>
          </span>
        </div>
        <details>
          <summary className="leading-7 font-medium">More options</summary>
          <div className="flex flex-col gap-2.5 pt-1.5">
            <label className="label">
              SHA-256 checksum
              <input
                id="sum"
                value={sum}
                onChange={(e) => setSum(e.target.value)}
                placeholder="Finish only if the file matches"
                className="field h-8 font-normal"
              />
            </label>
            <label className="label">
              Extra request headers
              <textarea
                id="headers"
                rows={2}
                value={headerText}
                onChange={(e) => setHeaderText(e.target.value)}
                placeholder="Authorization: Bearer …"
                className={area}
              />
              <span className="font-normal text-soft">
                Kept in your system’s credential store, not in the download list.
              </span>
            </label>
          </div>
        </details>
        <Problem text={problem} />
        <div className="flex justify-end gap-2">
          <button type="button" className="btn-line h-8" disabled={busy} onClick={() => void add(true)}>
            Save for later
          </button>
          <button className="btn-go h-8 px-4" disabled={busy}>
            Download
          </button>
        </div>
      </form>
    </Modal>
  );
}

function Problem({ text }: { text: string }) {
  if (!text) return null;
  return (
    <p role="alert" className="break-words text-bad select-text">
      {text.charAt(0).toUpperCase() + text.slice(1)}
    </p>
  );
}

function Found({ links, known }: { links: Link[]; known: Set<string> }) {
  return (
    <ul aria-label="Files found" className="max-h-[118px] overflow-auto rounded-md border border-edge px-2.5 py-1">
      {links.map((l) => (
        <li key={l.text} className="flex h-7 items-center gap-2">
          <span className="min-w-0 flex-1 truncate">{l.name}</span>
          {known.has(new URL(l.url!).href) && <span className="shrink-0 text-soft">Already in the list</span>}
        </li>
      ))}
    </ul>
  );
}

export function LinkDialog(p: { item: Item; onDone: () => void; onClose: () => void }) {
  const [url, setUrl] = useState('');
  const [startOver, setStartOver] = useState(false);
  const [problem, setProblem] = useState('');
  const submit = async (e: FormEvent) => {
    e.preventDefault();
    const [link, ...more] = parseLinks(url);
    if (!link?.url || more.length) return setProblem('Paste one link. It should start with https://');
    try {
      await worker.setUrl(p.item.id, link.url, [], startOver);
      await worker.start(p.item.id);
      p.onDone();
      p.onClose();
    } catch (e) {
      setProblem(asFailure(e).message);
    }
  };
  const has = p.item.downloaded > 0;
  return (
    <Modal title="Change link" onClose={p.onClose}>
      <form onSubmit={submit} className="flex flex-col gap-3">
        <label className="label">
          <span className="truncate">New link to {p.item.filename}</span>
          <input
            id="new-link"
            autoFocus
            value={url}
            placeholder="https://"
            onChange={(e) => (setUrl(e.target.value), setProblem(''))}
            className="field h-8 font-normal"
          />
        </label>
        {has && (
          <>
            <p className="text-soft">
              Dame continues after the {size(p.item.downloaded)} it already has, once the link proves to lead to the
              same file.
            </p>
            <label className="flex items-center gap-2">
              <input
                type="checkbox"
                checked={startOver}
                onChange={(e) => setStartOver(e.target.checked)}
                className="size-4 accent-amber"
              />
              It is a different file: delete what is here and start over
            </label>
          </>
        )}
        <Problem text={problem} />
        <button className="btn-go h-8 self-end px-4">Continue</button>
      </form>
    </Modal>
  );
}

export function CancelDialog(p: { items: Item[]; onConfirm: () => void; onClose: () => void }) {
  const bytes = p.items.reduce((sum, i) => sum + i.downloaded, 0);
  const one = p.items.length === 1;
  return (
    <Modal title={one ? 'Cancel this download?' : `Cancel ${p.items.length} downloads?`} onClose={p.onClose}>
      <p className="break-words">
        {one ? p.items[0]!.filename : 'They'} {one ? 'is' : 'are'} not finished. The {size(bytes)} received so far will
        be deleted.
      </p>
      <div className="mt-4 flex justify-end gap-2">
        <button autoFocus className="btn-line h-8" onClick={p.onClose}>
          Keep
        </button>
        <button
          className="btn h-8 bg-[#c8434d] px-3 font-semibold text-white hover:bg-[#b23a43]"
          onClick={() => (p.onConfirm(), p.onClose())}
        >
          {one ? 'Cancel download' : 'Cancel downloads'}
        </button>
      </div>
    </Modal>
  );
}

const row = 'flex min-h-9 items-center justify-between gap-4';

export function SettingsDialog(p: { prefs: Prefs; change: (c: Partial<Prefs>) => void; version: string; onClose: () => void }) {
  const number = (id: 'max_active' | 'max_per_host' | 'max_segments', name: string, usual: number, choices: number[]) => (
    <label className={row}>
      {name}
      <select
        id={id}
        value={p.prefs[id] ?? usual}
        onChange={(e) => p.change({ [id]: Number(e.target.value) })}
        className="field w-[150px]"
      >
        {choices.map((n) => (
          <option key={n}>{n}</option>
        ))}
      </select>
    </label>
  );
  return (
    <Modal title="Settings" onClose={p.onClose}>
      <div className="flex flex-col gap-1.5">
        <label className={row}>
          Appearance
          <select
            id="look"
            value={p.prefs.look}
            onChange={(e) => p.change({ look: e.target.value as Prefs['look'] })}
            className="field w-[150px]"
          >
            <option value="system">Same as system</option>
            <option value="light">Light</option>
            <option value="dark">Dark</option>
          </select>
        </label>
        {number('max_active', 'Downloads at once', 3, [1, 2, 3, 4, 5, 8, 10])}
        {number('max_per_host', 'Downloads at once from one website', 2, [1, 2, 3, 4, 5])}
        {number('max_segments', 'Connections per download', 4, [1, 2, 4, 6, 8])}
        <p className="text-soft">More connections can be faster, but some websites refuse them. Applies to the next start.</p>
        <div className="mt-2 flex items-center justify-between">
          <span className="text-soft">Dame {p.version}</span>
          <button className="btn-go h-8 px-4" onClick={p.onClose}>
            Done
          </button>
        </div>
      </div>
    </Modal>
  );
}
