import { useMemo } from 'react';
import { colorOf, folderOf, host, KINDS, pieceMap, rate, size, stateOf } from '../model';
import type { Details, Kind, Priority } from '../protocol';
import { Icon, paths } from './icons';

const CELLS = 192;
/** Two speeds a second for a minute. */
const POINTS = 120;

interface Props {
  details: Details;
  onOpen: () => void;
  onShow: () => void;
  onCopy: () => void;
  onChangeLink: () => void;
  onPriority: (p: Priority) => void;
  onKind: (k: Kind | null) => void;
}

export function DetailsPanel({ details: d, ...on }: Props) {
  const i = d.item;
  const state = stateOf(i);
  const facts: [string, string][] = [
    ['From', host(i.url)],
    ['Saved to', folderOf(i.path)],
    ['Received', i.total ? `${size(i.downloaded)} of ${size(i.total)}` : i.downloaded ? `${size(i.downloaded)}, full size unknown` : 'Nothing yet'],
    ['Checksum', !i.has_checksum ? 'None given' : state === 'finished' ? 'Verified' : 'Checked at the end'],
  ];
  if (state === 'finished') facts[2] = ['Size', size(i.total ?? i.downloaded)];
  const problem = state === 'failed' || i.status === 'retrying' ? i.error : null;
  return (
    <section
      aria-label="Details"
      className="flex h-[212px] shrink-0 gap-6 overflow-hidden border-t border-edge bg-side px-4 py-3"
    >
      {state === 'failed' ? (
        <div className="flex min-w-0 flex-[2_1_0] flex-col items-start justify-center gap-2 overflow-auto">
          <strong className="text-[15px] font-semibold text-bad select-text">{sentence(problem ?? 'It failed')}</strong>
          <span className="max-w-[60ch] text-soft">
            {i.downloaded > 0 ? `The ${size(i.downloaded)} received so far are kept. ` : ''}
            If the link has expired, get a new one to the same file and continue with that.
          </span>
          <button className="btn-go mt-1" onClick={on.onChangeLink}>
            Change link
          </button>
        </div>
      ) : state === 'finished' ? (
        <div className="flex min-w-0 flex-[2_1_0] flex-col items-start justify-center gap-2">
          <strong className="max-w-full truncate text-[15px] font-semibold">{i.filename}</strong>
          {i.notice && <span className="text-soft select-text">{sentence(i.notice)}</span>}
          {i.kind !== 'program' && (
            <button className="btn-go mt-1" onClick={on.onOpen}>
              Open file
            </button>
          )}
        </div>
      ) : (
        <>
          <Speed speeds={d.speeds} now={i.status === 'downloading' ? i.speed : 0} note={problem ?? i.notice} />
          <Pieces details={d} />
        </>
      )}
      <div className="flex min-w-[230px] flex-[0_1_270px] flex-col gap-1">
        <dl className="grid grid-cols-[68px_minmax(0,1fr)] gap-x-2 gap-y-1">
          {facts.map(([k, v]) => (
            <div key={k} className="contents">
              <dt className="text-soft">{k}</dt>
              <dd className="truncate select-text" title={v}>
                {v}
              </dd>
            </div>
          ))}
        </dl>
        <div className="mt-1 grid grid-cols-[68px_minmax(0,1fr)] items-center gap-x-2 gap-y-1">
          <label htmlFor="kind" className="text-soft">
            Type
          </label>
          <select
            id="kind"
            value={i.kind_chosen ? i.kind : ''}
            onChange={(e) => on.onKind((e.target.value || null) as Kind | null)}
            className="field h-[26px] px-1.5"
          >
            <option value="">{i.kind_chosen ? 'By file name' : `${KINDS[i.kind]} (by file name)`}</option>
            {Object.entries(KINDS).map(([k, name]) => (
              <option key={k} value={k}>
                {name}
              </option>
            ))}
          </select>
          {state !== 'finished' && (
            <>
              <label htmlFor="priority" className="text-soft">
                Priority
              </label>
              <select
                id="priority"
                value={i.priority}
                onChange={(e) => on.onPriority(e.target.value as Priority)}
                className="field h-[26px] px-1.5"
              >
                <option value="high">High</option>
                <option value="normal">Normal</option>
                <option value="low">Low</option>
              </select>
            </>
          )}
        </div>
        <div className="mt-auto flex gap-1.5">
          <button className="btn-line h-[28px]" onClick={on.onShow}>
            <Icon d={paths.folder} />
            Show in folder
          </button>
          <button className="btn-line h-[28px]" onClick={on.onCopy}>
            Copy link
          </button>
        </div>
      </div>
    </section>
  );
}

const sentence = (text: string) => text.charAt(0).toUpperCase() + text.slice(1);

function Speed({ speeds, now, note }: { speeds: number[]; now: number; note: string | null }) {
  const top = Math.max(0, ...speeds);
  const peak = top || 1;
  const average = speeds.reduce((a, b) => a + b, 0) / Math.max(1, speeds.length);
  const points = speeds.map((y, n) => {
    const x = ((POINTS - speeds.length + n) / (POINTS - 1)) * 300;
    return `${x.toFixed(1)} ${(97 - (y / peak) * 88).toFixed(1)}`;
  });
  const curve = `M${points.join('L')}`;
  const start = points[0]?.split(' ')[0];
  return (
    <div className="flex min-w-0 flex-[1_1_0] flex-col gap-1.5">
      <div className="flex items-baseline justify-between gap-3">
        <h2 className="text-soft">Speed, last minute</h2>
        <strong className="text-[19px] leading-none font-semibold">{now ? rate(now) : ''}</strong>
      </div>
      <svg
        role="img"
        aria-label={`Speed over the last minute, at most ${rate(top)}`}
        viewBox="0 0 300 100"
        preserveAspectRatio="none"
        className="min-h-0 w-full flex-1 border-b border-edge"
      >
        <path d="M0 25H300M0 50H300M0 75H300" stroke="var(--edge)" vectorEffect="non-scaling-stroke" />
        {top > 0 && points.length > 1 && (
          <>
            <path d={`${curve}L300 100L${start} 100Z`} fill="var(--color-amber)" fillOpacity="0.2" />
            <path d={curve} fill="none" stroke="var(--color-amber)" strokeWidth="1.75" vectorEffect="non-scaling-stroke" />
          </>
        )}
      </svg>
      <div className="flex justify-between gap-3 text-xs text-soft">
        {note ? (
          <span className="truncate" title={note}>
            {sentence(note)}
          </span>
        ) : (
          top > 0 && (
            <>
              <span>Peak {rate(peak)}</span>
              <span>Average {rate(average)}</span>
            </>
          )
        )}
      </div>
    </div>
  );
}

function Pieces({ details: d }: { details: Details }) {
  const cells = useMemo(() => pieceMap(d, CELLS), [d]);
  const open = d.connections.map((c, n) => ({ ...c, n })).filter((c) => c.open);
  return (
    <div className="flex min-w-0 flex-[1_1_0] flex-col gap-2">
      <h2 className="leading-[19px] text-soft">Pieces of the file</h2>
      {cells.length ? (
        <div
          role="img"
          aria-label={`${Math.floor((d.item.downloaded / d.item.total!) * 100)}% of the file is here`}
          className="grid min-h-0 flex-1 auto-rows-fr grid-cols-[repeat(24,minmax(0,1fr))] gap-0.5"
        >
          {cells.map((color, n) => (
            <span key={n} className="rounded-[2px] bg-track" style={{ background: color ?? undefined }} />
          ))}
        </div>
      ) : (
        <p className="flex-1 text-soft">
          {d.item.status === 'downloading' ? 'The server did not say how large the file is.' : 'Nothing received yet.'}
        </p>
      )}
      <div className="flex min-h-[17px] flex-wrap gap-x-3 text-xs">
        {open.map((c) => (
          <span key={c.n} className="flex items-center gap-1.5">
            <span aria-hidden="true" className="size-2 rounded-[2px]" style={{ background: colorOf(c.n) }} />
            {rate(c.speed)}
          </span>
        ))}
      </div>
    </div>
  );
}
