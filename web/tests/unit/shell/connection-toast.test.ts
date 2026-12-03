import { beforeEach, describe, expect, it } from 'vitest';
import { ConnectionToast } from '#lib/shell/connectionToast.svelte.js';
import type { ConnectionPhase } from '#lib/sync/connection.js';

describe('shell/connection toast', () => {
  let clock = 0;
  let timers: { at: number; run: () => void }[] = [];
  let model: ConnectionToast;

  beforeEach(() => {
    clock = 10_000;
    timers = [];
    model = new ConnectionToast({
      schedule: (run, ms) => {
        const timer = { at: clock + ms, run };
        timers.push(timer);
        return () => { timers = timers.filter((item) => item !== timer); };
      }
    });
    phase = 'connecting';
    since = clock;
    enter('live');
  });

  /** Часы идут вперёд, а запланированное срабатывает в свой срок. */
  function advance(ms: number): void {
    const end = clock + ms;
    for (;;) {
      const next = timers.filter((item) => item.at <= end).sort((a, b) => a.at - b.at)[0];
      if (!next) break;
      timers = timers.filter((item) => item !== next);
      clock = next.at;
      next.run();
    }
    clock = end;
  }

  let since = 0;
  let phase: ConnectionPhase = 'connecting';
  function enter(next: ConnectionPhase): void {
    if (next !== phase) since = clock;
    phase = next;
    model.update(phase, since, clock);
  }
  const tick = (ms: number) => { advance(ms); model.update(phase, since, clock); };
  const kind = () => model.toast?.kind ?? null;

  it('stays quiet while the first connection is live', () => {
    expect(kind()).toBeNull();
  });

  it('announces a reconnect only after three seconds', () => {
    enter('reconnecting');
    tick(2_999);
    expect(kind()).toBeNull();
    tick(1);
    expect(model.toast).toMatchObject({ kind: 'down', tone: 'warning', text: 'Нет связи. Переподключаюсь…' });
  });

  it('announces an offline hub at once and hides the toast after five seconds', () => {
    enter('offline');
    expect(model.toast).toMatchObject({ kind: 'down', text: 'Нет связи с сервером. Переподключаюсь…' });
    advance(4_999);
    expect(kind()).toBe('down');
    advance(1);
    expect(kind()).toBeNull();
  });

  it('does not come back during one long outage, however the phase flickers', () => {
    enter('reconnecting');
    tick(3_000);
    advance(5_000);
    for (let attempt = 0; attempt < 5; attempt++) {
      enter('offline');
      tick(4_000);
      enter('reconnecting');
      tick(4_000);
      expect(kind()).toBeNull();
    }
  });

  it('counts the three seconds from the start of the outage, not from the last phase change', () => {
    enter('reconnecting');
    tick(2_000);
    // Новая попытка переставила отметку фазы: срок обрыва от этого не обнуляется.
    since = clock;
    model.update(phase, since, clock);
    tick(1_000);
    expect(kind()).toBe('down');
  });

  it('replaces the outage toast with the restored one for two seconds', () => {
    enter('offline');
    advance(1_000);
    enter('live');
    expect(model.toast).toMatchObject({ kind: 'restored', tone: 'success', text: 'Связь восстановлена' });
    // Таймер прежнего тоста не гасит новый раньше срока и не продлевает его.
    advance(1_999);
    expect(kind()).toBe('restored');
    advance(1);
    expect(kind()).toBeNull();
  });

  it('says restored after a short reconnect that never raised the outage toast', () => {
    enter('reconnecting');
    tick(500);
    enter('live');
    expect(kind()).toBe('restored');
  });

  it('shows the outage again after the link was restored', () => {
    enter('offline');
    advance(5_000);
    enter('live');
    advance(500);
    enter('offline');
    expect(kind()).toBe('down');
    advance(4_999);
    expect(kind()).toBe('down');
    advance(1);
    expect(kind()).toBeNull();
  });

  it('stays dismissed while the state is the same and returns on the next state', () => {
    enter('offline');
    model.dismiss();
    expect(kind()).toBeNull();
    tick(10_000);
    enter('reconnecting');
    tick(10_000);
    expect(kind()).toBeNull();
    enter('live');
    expect(kind()).toBe('restored');
    model.dismiss();
    tick(1_000);
    expect(kind()).toBeNull();
    enter('offline');
    expect(kind()).toBe('down');
  });

  it('drops the outage toast when the link is no longer being retried', () => {
    for (const stopped of ['auth_required', 'incompatible'] as const) {
      enter('offline');
      enter(stopped);
      expect(kind()).toBeNull();
      enter('live');
      expect(kind()).toBeNull();
    }
  });

  it('cancels its timer when disposed', () => {
    enter('offline');
    model.dispose();
    expect(timers).toEqual([]);
  });
});
