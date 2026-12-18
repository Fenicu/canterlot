import { describe, expect, it } from 'vitest';
import {
  goChoiceFromIntent,
  goChoiceFromValue,
  goChoiceValue,
  toGoIntentPayload,
  withGoIntent,
} from '#lib/go/intent.js';

describe('go intent wire shape', () => {
  it('keeps absent, explicit and auto distinct and never defaults to auto', () => {
    expect(goChoiceFromIntent(undefined)).toEqual({ kind: 'absent' });
    expect(goChoiceFromIntent(null)).toEqual({ kind: 'absent' });
    expect(goChoiceFromIntent({ kind: 'auto' })).toEqual({ kind: 'auto' });
    expect(goChoiceFromIntent({ kind: 'explicit', account: 'go-primary' })).toEqual({
      kind: 'explicit',
      account: 'go-primary',
    });
    expect(goChoiceFromIntent({ kind: 'explicit', account: null })).toEqual({ kind: 'absent' });
    expect(goChoiceFromIntent({ kind: 'explicit' })).toEqual({ kind: 'absent' });

    expect(toGoIntentPayload({ kind: 'absent' })).toBeNull();
    expect(toGoIntentPayload({ kind: 'auto' })).toEqual({ kind: 'auto' });
    expect(Object.keys(toGoIntentPayload({ kind: 'auto' })!)).toEqual(['kind']);
    expect(JSON.stringify(toGoIntentPayload({ kind: 'auto' }))).toBe('{"kind":"auto"}');
    expect(toGoIntentPayload({ kind: 'explicit', account: 'go-primary' })).toEqual({
      kind: 'explicit',
      account: 'go-primary',
    });

    for (const choice of [
      { kind: 'absent' as const },
      { kind: 'explicit' as const, account: 'go-primary' },
      { kind: 'auto' as const },
    ]) {
      expect(goChoiceFromValue(goChoiceValue(choice))).toEqual(choice);
    }
  });

  it('omits go_intent for absent and sends only the checked payload otherwise', () => {
    const base = { machine_id: 'm1', task_type: 'bugfix' };
    const absent = withGoIntent(base, { kind: 'absent' });
    expect(absent).toEqual(base);
    expect('go_intent' in absent).toBe(false);

    const auto = withGoIntent(base, { kind: 'auto' });
    expect(auto).toEqual({ ...base, go_intent: { kind: 'auto' } });
    expect(JSON.stringify(auto.go_intent)).toBe('{"kind":"auto"}');
    expect(JSON.stringify(auto.go_intent)).not.toContain('account');

    const explicit = withGoIntent(base, { kind: 'explicit', account: 'go-primary' });
    expect(explicit).toEqual({ ...base, go_intent: { kind: 'explicit', account: 'go-primary' } });
    expect(JSON.stringify(explicit.go_intent)).toBe('{"kind":"explicit","account":"go-primary"}');
  });
});
