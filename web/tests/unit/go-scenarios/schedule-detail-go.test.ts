import { runDetails, runGoSummary } from '#lib/screens/settings/schedules.js';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, tick, unmount } from 'svelte';

const api = vi.hoisted(() => ({
  scheduleRuns: vi.fn(),
  runSchedule: vi.fn(),
  pauseSchedule: vi.fn(),
  resumeSchedule: vi.fn(),
  deleteSchedule: vi.fn(),
}));
vi.mock('#lib/api/client.js', async (original) => ({
  ...(await original<typeof import('#lib/api/client.js')>()),
  ...api,
}));

import ScheduleDetail from '#lib/screens/settings/ScheduleDetail.svelte';
import { SCHEDULE_ID, scheduleFixture } from './fixtures.js';

let component: ReturnType<typeof mount> | undefined;

beforeEach(() => {
  api.scheduleRuns.mockResolvedValue({ data: { items: [] } });
});

afterEach(async () => {
  if (component) await unmount(component);
  component = undefined;
  document.body.textContent = '';
  vi.clearAllMocks();
});

function render(schedule: Record<string, unknown>, runs: unknown[]): HTMLElement {
  api.scheduleRuns.mockResolvedValue({ data: { items: runs } });
  const target = document.createElement('div');
  document.body.appendChild(target);
  component = mount(ScheduleDetail, {
    target,
    props: {
      schedule: schedule as never,
      sessions: new Map(),
      store: { load: vi.fn(async () => undefined), version: 0 } as never,
      back: vi.fn(),
      edit: vi.fn(),
      removed: vi.fn(),
    },
  });
  flushSync();
  return target;
}

async function settle(): Promise<void> {
  for (let i = 0; i < 8; i += 1) {
    await Promise.resolve();
    await tick();
  }
  flushSync();
}

describe('ScheduleDetail and run history Go facts', () => {
  it('explains the saved winner and a stale approval in Russian', () => {
    expect(runGoSummary({ go: { intent: 'native_auto', account: 'secondary', harness: 'pi',
      reason: 'highest_headroom' } })).toContain('secondary · Pi · наибольший запас');
    expect(runDetails({ reason: 'go_policy_denied', detail: 'native_go_choice_unavailable' }).reason)
      .toContain('Сохранённый выбор профилей Go недоступен');
  });

  it('shows auto without fabricating an account and shows the real run account only from run detail', async () => {
    const schedule = scheduleFixture({ go_intent: { kind: 'auto' }, go_account: null });
    const target = render(schedule, [
      {
        id: 'run-1',
        schedule_id: SCHEDULE_ID,
        scheduled_at: '2026-12-18T03:00:00.000Z',
        claimed_revision: 3,
        state: 'started',
        created_at: '2026-12-18T03:00:00.000Z',
        started_at: '2026-12-18T03:00:01.000Z',
        manual: false,
        run_anyway: false,
        idempotency_key: 'k1',
        detail: { go: { account: 'go-b', harness: 'pi', model: 'opencode-go/deepseek-v4.1-flash', pricing: 'paid', intent: 'auto' } },
      },
      {
        id: 'run-2',
        schedule_id: SCHEDULE_ID,
        scheduled_at: '2026-12-18T04:00:00.000Z',
        claimed_revision: 3,
        state: 'skipped_limits',
        created_at: '2026-12-18T04:00:00.000Z',
        manual: false,
        run_anyway: false,
        idempotency_key: 'k2',
        detail: { reason: 'go_policy_denied', detail: 'policy refused: delegates' },
      },
    ]);
    await settle();
    const facts = target.querySelector('[data-schedule-detail]')!;
    expect(facts.textContent).toContain('Подписка Go');
    expect(facts.textContent).toContain('Авто');
    const rows = [...target.querySelectorAll<HTMLElement>('[data-run-row]')];
    const firstRow = rows[0]!;
    expect(firstRow.textContent).toContain('go-b');
    expect(firstRow.textContent).toContain('платно');
    const secondRow = rows[1]!;
    expect(secondRow.textContent).not.toContain('go-b');
    expect(secondRow.textContent).not.toContain('Подписка Go:');
    expect(secondRow.textContent).toMatch(/OpenCode Go|права/);
    expect(secondRow.textContent).not.toContain('go_policy_denied');
  });
});
