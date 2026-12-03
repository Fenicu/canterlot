import { describe, expect, it } from 'vitest';
import { NOTE_DAY_RANGE, noteDays } from '#lib/limits/registry.js';

describe('note day ranges', () => {
  it('keeps the hub limits next to the types', () => {
    expect(NOTE_DAY_RANGE).toEqual({
      payment: { min: 1, max: 31 },
      login: { min: 1, max: 30 }
    });
  });

  it('accepts both ends of the payment range and refuses the neighbours', () => {
    expect(noteDays('payment', 1)).toBe(1);
    expect(noteDays('payment', 31)).toBe(31);
    expect(noteDays('payment', 0)).toBeNull();
    expect(noteDays('payment', 32)).toBeNull();
  });

  it('accepts both ends of the login range and refuses the neighbours', () => {
    expect(noteDays('login', 1)).toBe(1);
    expect(noteDays('login', 30)).toBe(30);
    expect(noteDays('login', 0)).toBeNull();
    expect(noteDays('login', 31)).toBeNull();
  });

  it('refuses fractions and non-numbers', () => {
    expect(noteDays('payment', 1.5)).toBeNull();
    expect(noteDays('login', Number.NaN)).toBeNull();
    expect(noteDays('login', Number.POSITIVE_INFINITY)).toBeNull();
  });
});
