import { expect, test } from 'vitest';
import { parseServerFrame, seq } from '../../../src/lib/sync/wire';

test('wire_ignores_unknown_frames_and_keeps_decimal_precision', () => {
  expect(parseServerFrame('{')).toEqual({ op: 'unknown' });
  expect(parseServerFrame('{"op":"future"}')).toEqual({ op: 'unknown' });
  expect(parseServerFrame('{"op":"pong","t":2,"future":true}')).toMatchObject({ op: 'pong', t: 2 });
  expect(seq.inc('9007199254740993')).toBe('9007199254740994');
  expect(seq.cmp('9007199254740993', '9007199254740992')).toBe(1);
});

test('wire_keeps_known_frames_with_an_unknown_code_or_reason', () => {
  // Новый хаб может прислать код, которого эта сборка не знает: кадр не должен пропасть.
  expect(parseServerFrame('{"op":"error","id":"s1","code":"future_code"}')).toMatchObject({ op: 'error', code: 'future_code' });
  expect(parseServerFrame('{"op":"resync_required","id":"s1","reason":"future_reason"}')).toMatchObject({ op: 'resync_required', reason: 'future_reason' });
  expect(parseServerFrame('{"op":"close","reason":"future_reason"}')).toMatchObject({ op: 'close', reason: 'future_reason' });
});
