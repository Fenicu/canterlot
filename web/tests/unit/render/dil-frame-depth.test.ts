import { describe, expect, test } from 'vitest';
import { padding } from '../../../src/lib/render/dil/presentation';

describe('DIL frame default padding', () => {
  test('keeps_omitted_framed_padding_within_the_depth_cap', () => {
    expect([0, 1, 2, 3, 23].map((depth) => padding(undefined, depth, true)))
      .toEqual(['2', '2', '1', '0', '0']);
    const totalSteps = Array.from({ length: 24 }, (_, depth) => Number(padding(undefined, depth, true)))
      .reduce((sum, value) => sum + value, 0);
    expect(totalSteps).toBeLessThanOrEqual(7);
  });

  test('preserves_explicit_zero_authored_and_unframed_padding', () => {
    for (const depth of [0, 1, 2, 3, 23]) {
      expect(padding(0, depth, true)).toBe('0');
      expect(padding(undefined, depth, false)).toBe('0');
    }
    expect(padding(4, 0, true)).toBe('4');
    expect(padding(16, 0, true)).toBe('4');
    expect(padding(3, 0, false)).toBe('3');
    expect(padding(16, 1, true)).toBe('2');
    expect(padding(16, 2, false)).toBe('1');
    expect(padding(16, 3, true)).toBe('0');
    expect(padding(64, 23, true)).toBe('0');
  });
});
