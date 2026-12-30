import { expect, test } from 'vitest';
import { bars, EARLIER, parseHeaders, parseLinks, pieceMap, rate, size, stateOf, timeLeft, when } from './model';
import type { Details, Item } from './protocol';

const item = (i: Partial<Item>) => ({ status: 'downloading', running: true, ...i }) as Item;

test('sizes and speeds', () => {
  expect([0, 999, 1500, 8_400_000, 30e6, 999e6, 6.3e9, 31.4e9, 2e12].map(size)).toEqual([
    '0 B', '999 B', '1.5 KB', '8.4 MB', '30 MB', '999 MB', '6.3 GB', '31.4 GB', '2.0 TB',
  ]);
  expect([0, 1000, 450_000, 64e6].map(rate)).toEqual(['0 B/s', '1 KB/s', '450 KB/s', '64.0 MB/s']);
});

test('time left', () => {
  const left = (bytes: number) => timeLeft(item({ total: bytes, downloaded: 0, speed: 1 }));
  expect([1, 59, 300, 7260, 864000].map(left)).toEqual([
    '1 s left', '59 s left', '5 min left', '2 h 1 min left', '10 days left',
  ]);
  expect(timeLeft(item({ total: null, speed: 5 }))).toBe('');
  expect(timeLeft(item({ total: 5, downloaded: 1, speed: 0 }))).toBe('');
});

test('a queued download that nobody works on is not waiting', () => {
  expect(stateOf(item({ status: 'queued', running: true }))).toBe('waiting');
  expect(stateOf(item({ status: 'queued', running: false }))).toBe('paused');
});

test('dates', () => {
  const now = new Date(2026, 0, 1, 0, 30);
  expect(when(new Date(2025, 11, 31, 23, 50).getTime(), now)).toBe('Yesterday');
  expect(when(new Date(2025, 11, 20).getTime(), now)).toContain('2025');
  expect(when(new Date(2026, 0, 1, 0, 5).getTime(), now)).toMatch(/12:05|00:05/);
});

test('piece map', () => {
  const d = {
    item: { total: 100 },
    ranges: [[0, 30]],
    connections: [
      { open: true, speed: 1, pieces: [[20, 45]] },
      { open: false, speed: 0, pieces: [[70, 70], [80, 84]] },
    ],
  } as unknown as Details;
  expect(bars(d)).toHaveLength(3);
  const map = pieceMap(d, 10);
  expect(map.slice(0, 6)).toEqual([EARLIER, EARLIER, '#f2a541', '#f2a541', '#f2a541', null]);
  expect(map[8]).toBeNull();
  expect(pieceMap({ ...d, item: { total: null } } as unknown as Details, 10)).toEqual([]);
});

test('links', () => {
  const links = parseLinks('https://a.b/x%20y.zip?t=1\n\n ftp://a/b nope https://a.b/x%20y.zip?t=1 https://c.d/%zz http://e.f');
  expect(links.map((l) => [l.name, !!l.url])).toEqual([
    ['x y.zip', true], ['ftp://a/b', false], ['nope', false], ['%zz', true], ['e.f', true],
  ]);
});

test('headers', () => {
  expect(parseHeaders('Cookie: a=b: c\n\n X-Key:1')).toEqual({ headers: [['Cookie', 'a=b: c'], ['X-Key', '1']] });
  expect(parseHeaders('oops').bad).toBe('oops');
});
