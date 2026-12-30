import type { Kind } from '../protocol';

export const paths = {
  all: 'M2.5 4h11M2.5 8h11M2.5 12h11',
  active: 'M8 2.5v7.5M4.8 7L8 10.2 11.2 7M3 13.2h10',
  waiting: 'M2.5 8a5.5 5.5 0 1 0 11 0 5.5 5.5 0 1 0-11 0M8 5v3.2l2 1.3',
  paused: 'M5.5 3.5v9M10.5 3.5v9',
  finished: 'M3 8.4l3.4 3.4L13 4.8',
  failed: 'M8 2.6l6 10.6H2zM8 6.6v3M8 11.4v.1',
  play: 'M5 3.2v9.6l7.6-4.8z',
  close: 'M4 4l8 8M12 4l-8 8',
  minimise: 'M4 8h8',
  maximise: 'M4 4h8v8H4z',
  trash: 'M3 4.5h10M6.2 4.5V3h3.6v1.5M4.4 4.5l.6 8.5h6l.6-8.5',
  plus: 'M8 3v10M3 8h10',
  folder: 'M2 4.2h4l1.4 1.5H14v7H2z',
  settings:
    'M2 5h6.5M12 5h2M2 11h2M7.5 11H14M8.5 5a1.75 1.75 0 1 0 3.5 0 1.75 1.75 0 1 0-3.5 0M4 11a1.75 1.75 0 1 0 3.5 0 1.75 1.75 0 1 0-3.5 0',
  search: 'M2.8 7a4.2 4.2 0 1 0 8.4 0 4.2 4.2 0 1 0-8.4 0M10.2 10.2l3 3',
  down: 'M8 2.5v10M4.5 9L8 12.5 11.5 9',
  panel: 'M2.5 3h11v10h-11zM2.5 9h11',
};

export const kindPaths: Record<Kind, string> = {
  video: 'M2 3.5h12v9H2zM6.7 6v4l3.3-2z',
  audio:
    'M6 12V4l7-1.5v8M2.5 12a1.75 1.5 0 1 0 3.5 0 1.75 1.5 0 1 0-3.5 0M9.5 10.5a1.75 1.5 0 1 0 3.5 0 1.75 1.5 0 1 0-3.5 0',
  image: 'M2 3h12v10H2zM2 11l3.5-3.5 2.5 2.5 2-2 4 4M10.2 6v.1',
  document: 'M4 2h5.5L12.5 5v9H4zM9.5 2v3h3M6 8.5h4.5M6 11h4.5',
  archive: 'M2.5 3h11v3h-11zM3.5 6v7h9V6M6.5 8.5h3',
  program: 'M2 3h12v10H2zM2 5.8h12M4.5 8l1.6 1.5L4.5 11M8 11h3',
  other: 'M4 2h5.5L12.5 5v9H4zM9.5 2v3h3',
};

export function Icon({ d, size = 16, color }: { d: string; size?: number; color?: string }) {
  return (
    <svg
      aria-hidden="true"
      width={size}
      height={size}
      viewBox="0 0 16 16"
      fill="none"
      stroke={color ?? 'currentColor'}
      strokeWidth="1.4"
      strokeLinecap="round"
      strokeLinejoin="round"
      className="shrink-0"
    >
      <path d={d} />
    </svg>
  );
}
