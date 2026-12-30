import { getCurrentWindow } from '@tauri-apps/api/window';
import { Icon, paths } from './icons';

interface Props {
  mac: boolean;
  query: string;
  setQuery: (q: string) => void;
  canResume: boolean;
  canPause: boolean;
  canRemove: boolean;
  /** Something is running, so the button pauses everything instead of resuming it. */
  busy: boolean;
  canToggleAll: boolean;
  on: Record<'add' | 'resume' | 'pause' | 'remove' | 'toggleAll' | 'settings', () => void>;
}

function Tool(p: { label: string; icon: string; disabled: boolean; onClick: () => void }) {
  return (
    <button className="btn" disabled={p.disabled} onClick={p.onClick} title={p.label} aria-label={p.label}>
      <Icon d={p.icon} />
      <span className="max-[860px]:hidden">{p.label}</span>
    </button>
  );
}

export function TitleBar({ mac, on, ...p }: Props) {
  const window = getCurrentWindow();
  const control = 'grid h-[45px] w-[42px] shrink-0 place-items-center hover:bg-hover';
  return (
    <header
      data-tauri-drag-region
      className={`flex h-[46px] shrink-0 items-center gap-1 border-b border-edge bg-bar ${mac ? 'pr-2 pl-20' : 'pl-3.5'}`}
    >
      <h1 className="pointer-events-none mr-4 font-mono text-lg font-bold">dame</h1>
      <button className="btn-go mr-2" onClick={on.add} title="Add download (Ctrl+N)">
        <Icon d={paths.plus} />
        Add
      </button>
      <Tool label="Resume" icon={paths.play} disabled={!p.canResume} onClick={on.resume} />
      <Tool label="Pause" icon={paths.paused} disabled={!p.canPause} onClick={on.pause} />
      <Tool label="Remove" icon={paths.trash} disabled={!p.canRemove} onClick={on.remove} />
      <span aria-hidden="true" className="mx-1.5 h-[18px] w-px bg-edge" />
      <button className="btn" disabled={!p.canToggleAll} onClick={on.toggleAll}>
        {p.busy ? 'Pause all' : 'Resume all'}
      </button>
      <label className="relative ml-auto flex w-[230px] min-w-16 shrink items-center">
        <span className="pointer-events-none absolute left-2 text-soft">
          <Icon d={paths.search} size={14} />
        </span>
        <input
          id="find"
          type="search"
          aria-label="Search downloads"
          placeholder="Search"
          value={p.query}
          onChange={(e) => p.setQuery(e.target.value)}
          className="field h-[30px] w-full pl-7"
        />
      </label>
      <button
        className="btn mx-1 px-2"
        onClick={on.settings}
        title="Settings"
        aria-label="Settings"
      >
        <Icon d={paths.settings} />
      </button>
      {!mac && (
        <>
          <button className={control} aria-label="Minimise window" onClick={() => window.minimize()}>
            <Icon d={paths.minimise} size={14} />
          </button>
          <button className={control} aria-label="Maximise window" onClick={() => window.toggleMaximize()}>
            <Icon d={paths.maximise} size={14} />
          </button>
          <button
            className={`${control} hover:bg-[#c8434d]! hover:text-white`}
            aria-label="Close window"
            title="Close. Downloads continue"
            onClick={() => window.close()}
          >
            <Icon d={paths.close} size={14} />
          </button>
        </>
      )}
    </header>
  );
}
