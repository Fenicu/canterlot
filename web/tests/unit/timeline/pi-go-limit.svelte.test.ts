import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { RoutineReportsModel } from '#lib/routines/reports.js';
import { BlockModel } from '#lib/stores/blocks.js';
import type { ChatStore } from '#lib/stores/chat.svelte.js';
import { TimelineModel, type TimelineEntry } from '#lib/stores/timeline.js';
import { buildRows } from '#lib/timeline/rows.js';
import { apiErrorView } from '#lib/timeline/system.js';
import Timeline from '#lib/timeline/Timeline.svelte';

const PI = { id: 'pi', title: 'Pi', provider: 'pi' };
const ANSWERED_AT = Date.parse('2026-11-10T12:00:00Z');
const REOPENED_AT = Date.parse('2026-11-18T12:00:00Z');
const ANSWER = 'Подготовил черновик.';
const ACTIONS = ' To keep going now, turn on Use balance at ' +
  'https://example.invalid/console/synthetic/go?org=synthetic-org&use_balance=1 or ' +
  'upgrade to Go Plus at https://example.invalid/console/synthetic/go?upgrade=1.';

function refusal(payload: object): string {
  return `Ошибка Pi: 429: ${JSON.stringify(payload)}`;
}

function goPayload(window?: string) {
  return {
    type: 'GoUsageLimitError',
    message: `OpenCode Go usage limit reached${window ? ` (${window})` : ''}.${ACTIONS}`
  };
}

const WEEKLY = refusal(goPayload('weekly, resets in 2h 42m'));

function entry(id: string, seq: string, kind: BlockModel['kind'], text: string): TimelineEntry {
  const block = new BlockModel(id, kind);
  block.createdAt = ANSWERED_AT;
  block.createdSeq = seq;
  block.inputCommandId = 'synthetic-turn';
  block.state = 'final';
  block.text = text;
  return { kind: 'block', key: `block:${id}`, seq, block };
}

describe('Pi Go quota refusal projection', () => {
  it.each([
    { name: 'Pi harness metadata', harness: PI },
    { name: 'a legacy snapshot without a provider hint', harness: { id: 'pi' } }
  ])('moves the entire refusal to one dedicated system row with $name', ({ harness }) => {
    const answer = entry('answer', '1', 'text', ANSWER);
    const error = entry('refusal', '2', 'error', WEEKLY);
    const rows = buildRows([answer, error], { now: REOPENED_AT, harness }).filter(
      (row) => row.kind !== 'day'
    );
    expect(rows.map((row) => [row.kind, row.entries.map((item) => item.key)])).toEqual([
      ['answer', [answer.key]],
      ['system', [error.key]]
    ]);
  });

  it.each([
    ['monthly, resets in 1d 3h', /месячн/iu],
    ['5-hour, resets in 25m', /пятичасов|5[ -]часов/iu]
  ] as const)('labels the %s refusal with its actual window', (window, label) => {
    const view = apiErrorView({ kind: 'error', text: refusal(goPayload(window)) }, PI);
    expect(view?.tone).toBe('warning');
    expect(view?.title ?? '').toContain('OpenCode Go');
    const facts = view?.facts ?? [];
    const labels = [view?.title, view?.reason, ...facts.flatMap((fact) => [fact.label, fact.value])];
    expect(labels.join(' ')).toMatch(label);
  });

  it.each([
    { name: 'a generic rate limit', kind: 'error', text: refusal({
      type: 'rate_limit_error', message: 'Too many requests.'
    }) },
    { name: 'a Kimi quota', kind: 'error', text: refusal({
      type: 'exceeded_current_quota_error', message: "You've reached your 5-hour usage limit."
    }) },
    { name: 'Go wording under the wrong type', kind: 'error', text: refusal({
      ...goPayload('weekly'), type: 'OtherUsageLimitError'
    }) },
    { name: 'a Go match in history only', kind: 'error', text: refusal({
      type: 'rate_limit_error', message: 'Too many requests.',
      metadata: { previous_errors: [goPayload('weekly')] }
    }) },
    { name: 'an ordinary assistant message', kind: 'text', text: WEEKLY }
  ])('leaves $name outside the Go subscription card', ({ kind, text }) => {
    expect(apiErrorView({ kind, text }, PI)?.title ?? '').not.toContain('OpenCode Go');
  });
});

class QuietObserver {
  observe(): void {}
  unobserve(): void {}
  disconnect(): void {}
}

describe('Pi quota refusals in the mounted timeline', () => {
  let instance: ReturnType<typeof mount> | undefined;
  let target: HTMLDivElement;

  beforeEach(() => {
    vi.stubGlobal('ResizeObserver', QuietObserver);
    vi.stubGlobal('IntersectionObserver', QuietObserver);
    vi.spyOn(HTMLElement.prototype, 'clientHeight', 'get').mockReturnValue(4000);
    target = document.createElement('div');
    document.body.appendChild(target);
  });

  afterEach(async () => {
    if (instance) await unmount(instance);
    instance = undefined;
    target.remove();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  function render(text: string, detail: { harness: typeof PI } | null = { harness: PI }): void {
    const timeline = new TimelineModel();
    timeline.applyHistoryPage([
      entry('answer', '1', 'text', ANSWER), entry('refusal', '2', 'error', text)
    ], 'tail');
    const chat = {
      id: 'synthetic-chat', detail, timeline, routineReports: new RoutineReportsModel(),
      requests: { items: new Map() }, deltaMarks: [], deltaSerial: 0,
      takeJumpRequest: () => null, markRead: () => undefined, settings: { effective: null }
    } as unknown as ChatStore;
    instance = mount(Timeline, { target, props: { chat, now: REOPENED_AT } });
    flushSync();
  }

  it('shows a single historical warning with inert details when old history is reopened', () => {
    render(WEEKLY, null);
    expect(target.textContent).toContain(ANSWER);
    expect.soft(target.querySelector('aside[data-kind="error"]')?.textContent ?? '').toBe('');
    const cards = target.querySelectorAll('article[data-tone="warning"]');
    expect(cards).toHaveLength(1);
    const card = cards[0]!;
    expect(card.getAttribute('aria-label')).toBe('Недельный лимит OpenCode Go исчерпан');
    expect(card.textContent).toMatch(/(?:на|в) момент (?:ответа|отказа|ошибки)/iu);
    expect(card.textContent).toMatch(/2\s*ч\.?\s+42\s*мин/iu);
    expect(card.textContent).not.toMatch(/Ошибка Pi|GoUsageLimitError|synthetic-org|Use balance|Go Plus|https:\/\//u);
    expect(card.textContent).not.toMatch(/(?:продолжится|возобновится) автоматически|автоматически (?:продолжится|возобновится)/iu);
    expect(card.querySelector('[href]')).toBeNull();

    const controls = [...card.querySelectorAll('button')];
    expect(controls.map((button) => button.textContent?.trim())).toEqual(['Подробнее']);
    const details = controls[0]!;
    expect(details.getAttribute('aria-expanded')).toBe('false');
    expect(card.querySelector('[data-role="system-body"]')).toBeNull();
    details.click();
    flushSync();
    expect(details.getAttribute('aria-expanded')).toBe('true');
    expect(card.querySelector('[data-role="system-body"]')?.textContent).toBe(WEEKLY);
    expect(card.querySelector('[href]')).toBeNull();
  });

  it.each([
    { name: 'unknown', window: 'quarterly' }, { name: 'absent', window: undefined }
  ])('shows a safe warning when the interval is $name', ({ window }) => {
    render(refusal(goPayload(window)));
    const card = target.querySelector('article[data-tone="warning"]');
    expect(card?.getAttribute('aria-label') ?? '').toContain('OpenCode Go');
    expect(card?.textContent).not.toMatch(/недель|месяч|пятичас|5[ -]часов|квартал|\d+\s*(?:ч|мин|дн)/iu);
    expect(card?.textContent).not.toMatch(/Ошибка Pi|GoUsageLimitError|Use balance|Go Plus|https:\/\//u);
    expect(card?.querySelector('[href]')).toBeNull();
  });

  it('still renders the Pi 402 credit refusal separately from the answer', () => {
    const text = `Ошибка Pi: 402 ${JSON.stringify({
      error: {
        type: 'billing_error', error_type: 'payment_required', message: 'This request requires more credits.'
      },
      metadata: { limit_source: 'openrouter_credits' }
    })}`;
    render(text);
    expect(target.textContent).toContain(ANSWER);
    expect(target.querySelector('article[aria-label="OpenRouter: недостаточно кредитов для этого запроса"]')).not.toBeNull();
    expect(target.querySelector('aside[data-kind="error"]')).toBeNull();
  });
});
