import { afterEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { SvelteMap } from 'svelte/reactivity';
import { FeedFolds } from '../../../src/lib/timeline/folds';
import { cardCall } from '../../../src/lib/timeline/cards/call';
import type { CardCall, CardEnv, SessionFacts } from '../../../src/lib/timeline/cards/types';
import { callBlock, hub, made, resultBlock } from '../timeline/cards/helpers';
import { M1, MODEL, PRIVATE_BINDING, PRIVATE_PROFILE, goTrace } from './fixtures.js';

const NOW = Date.parse('2026-12-17T10:05:00Z');
const CHILD = '01a1b3b9-406e-7682-a3db-31c68b993844';

const plan = { clear() {} };
const items = new SvelteMap<string, Record<string, unknown>>();
const machines = new Map<string, unknown>([[M1, { id: M1, name: 'workstation' }]]);
const runtime = { list: { items, plan, deleted: new Set<string>(), routingRevision: 0 }, machines: { items: machines } };
vi.mock('#lib/app/runtime.js', () => ({ getRuntime: () => runtime }));
vi.mock('#lib/routing/titles.svelte.js', () => ({ routingTitles: { ensure: () => undefined, title: (key: string) => key } }));

const { resolveCard } = await import('../../../src/lib/timeline/cards/registry');
const mounts: ReturnType<typeof mount>[] = [];

afterEach(() => {
  for (const instance of mounts) void unmount(instance);
  mounts.length = 0;
  document.body.textContent = '';
  items.clear();
});

function flat(target: ParentNode): string {
  return (target.textContent ?? '').replace(/\s+/g, ' ').trim();
}

function role(target: ParentNode, name: string): HTMLElement | null {
  return target.querySelector<HTMLElement>(`[data-role="${name}"]`);
}

function roleAll(target: ParentNode, name: string): HTMLElement[] {
  return [...target.querySelectorAll<HTMLElement>(`[data-role="${name}"]`)];
}

function mountCard(call: CardCall) {
  const resolved = resolveCard(call, NOW);
  expect(resolved, `${call.id} resolves`).not.toBeNull();
  const target = document.createElement('div');
  document.body.appendChild(target);
  const folds = new FeedFolds();
  const env = {
    open: false,
    onToggle: () => {},
    load: async () => {
      throw new Error('unused');
    },
    now: NOW,
    working: call.state === 'running',
    links: {} as never,
    background: null,
    conversationId: call.conversationId,
    folds,
    icon: null,
    requested: false,
  } as unknown as CardEnv;
  const instance = mount(resolved!.view.render as Parameters<typeof mount>[0], {
    target,
    props: {
      call,
      data: resolved!.data,
      line: resolved!.line,
      link: resolved!.link,
      word: resolved!.word,
      grows: false,
      quiet: resolved!.def.quiet,
      env,
    },
  });
  flushSync();
  mounts.push(instance);
  return { target, resolved: resolved! };
}

function session(id: string): SessionFacts | null {
  const row = items.get(id);
  if (!row) return null;
  const activity = row.activity as { state?: string } | null | undefined;
  const harness = row.harness as { id?: string } | null | undefined;
  return {
    id,
    title: String(row.title ?? ''),
    state: activity?.state ?? '',
    accepted: Boolean(row.accepted),
    harness: harness?.id ?? '',
    model: String(row.model ?? ''),
  };
}

describe('Go route preview and launch tool cards', () => {
  it('renders the public Go trace with actual account, structured score and Russian refusals without raw data', () => {
    const answer = hub({ decision: goTrace().decision, machine: {}, guard: { stale: false, blocked: false, violations: [] }, go: goTrace() });
    const call = made('mcp__canterlot__route_preview', { task_type: 'bugfix', level: 'high' }, answer);
    const { target } = mountCard(call);

    const trace = role(target, 'go-trace');
    expect(trace, 'go-trace').not.toBeNull();
    expect(flat(role(trace!, 'go-selected')!)).toContain('go-b');
    expect(flat(role(trace!, 'go-selected')!)).toContain('платно');

    const accounts = roleAll(trace!, 'go-account');
    expect(accounts.length).toBe(2);
    const refused = accounts.find((item) => item.dataset.account === 'go-a')!;
    expect(flat(refused)).toContain('не включена в Авто');
    expect(flat(refused)).not.toContain('RAW_REFUSAL_DETAIL');
    expect(flat(refused)).not.toContain('RAW_ACCOUNT_REASON');
    const selected = accounts.find((item) => item.dataset.account === 'go-b')!;
    expect(flat(selected)).toContain('выбран');
    const score = flat(role(selected, 'go-score')!);
    expect(score).toContain('M=6');
    expect(score).toContain('K=5');
    expect(score).toContain('2');
    const all = flat(target);
    expect(all).not.toContain(PRIVATE_PROFILE);
    expect(all).not.toContain(PRIVATE_BINDING);
    expect(all).not.toContain('RAW_CANDIDATE_REASON');
    expect(all).not.toContain('RAW_CONSIDERED_REASON');
    expect(all).not.toContain('refused:');
    expect(all).not.toContain('chosen:');
  });

  it.each([
    { name: 'paid Auto', history: 1, basis: 'auto_paid', price: 'paid', intent: 'auto', shows: true },
    { name: 'missing history', history: undefined },
    { name: 'zero history', history: 0 },
    { name: 'negative history', history: -1 },
    { name: 'fractional history', history: 0.5 },
    { name: 'text history', history: 'RAW_HISTORY' },
    { name: 'unsafe history', history: Number.MAX_SAFE_INTEGER + 1 },
    { name: 'history greater than total', history: 2 },
    { name: 'free Auto', history: 1, basis: 'auto_free', price: 'free', intent: 'auto' },
    { name: 'explicit selection', history: 1, basis: 'explicit', price: 'paid', intent: 'explicit:go-b' },
  ])('renders the stored score for $name', ({ history, basis = 'auto_paid', price = 'paid', intent = 'auto', shows }) => {
    const trace = goTrace();
    const candidate = trace.candidates[1]!;
    candidate.account_intent = intent;
    const account = candidate.accounts[0]!;
    Object.assign(account, {
      basis,
      effective_price: price,
      reason: 'chosen: historical_paid=1 RAW_ACCOUNT_REASON',
      score: {
        M: 18, K: 5, score: 8, active_paid: 0, awaiting_reflection_paid: 0, unobserved: 1,
        ...(history === undefined ? {} : { historical_paid: history }),
      },
    });
    const answer = hub({ decision: trace.decision, go: trace });
    const call = made('mcp__canterlot__route_preview', { task_type: 'bugfix', level: 'high' }, answer);
    const { target } = mountCard(call);
    const score = flat(role(target, 'go-score')!);

    const legacy = 'M=18 п.п. · K=5 · активных=0 · ждут отражения=0 · вне снимка=1';
    expect(score).toBe(shows
      ? legacy + ' (в том числе возможная нагрузка прошлых платных ходов — 1)'
      : legacy);
    expect(flat(target)).not.toMatch(/historical_paid|RAW_HISTORY|RAW_ACCOUNT_REASON/);
  });

  it('shows the Go account and confirmation state on a spawned launch without claiming confirmation early', () => {
    const input = { title: 'Проверка', brief: 'x', harness: 'pi', model: MODEL, effort: 'high' };
    const pending = hub({
      request_id: 'req-1',
      status: 'pending_approval',
      model: MODEL,
      go_account: 'go-b',
      go_confirmed: false,
    }, 'Waiting for the owner.');
    const pendingCall = made('mcp__canterlot__session_spawn', input, pending, { session });
    const first = mountCard(pendingCall);
    const goLine = flat(role(first.target, 'spawn-go')!);
    expect(goLine).toContain('go-b');
    expect(goLine).toContain('Ожидает');
    expect(goLine).not.toContain('подтвердил');

    const allowed = { kind: 'approval', decision: 'allowed', request_id: 'req-1', session_id: CHILD };
    const laterCall = made('mcp__canterlot__session_spawn', input, pending, {
      session,
      events: () => [allowed] as never,
    });
    const later = mountCard(laterCall);
    expect((later.resolved.data as { status?: string }).status).toBe('started');
    const laterLine = flat(role(later.target, 'spawn-go')!);
    expect(laterLine).toContain('go-b');
    expect(laterLine).toContain('не подтвердил');
    expect(laterLine).not.toContain('подтвердил запуск');
  });

  it('shows worker confirmation only when the result carries go_confirmed true', () => {
    const input = { title: 'Проверка', brief: 'x', harness: 'pi', model: MODEL, effort: 'high' };
    const answer = hub({
      session_id: CHILD,
      status: 'started',
      model: MODEL,
      go_account: 'go-b',
      go_confirmed: true,
    });
    const call = made('mcp__canterlot__session_spawn', input, answer, { session });
    const { target } = mountCard(call);
    const line = flat(role(target, 'spawn-go')!);
    expect(line).toContain('go-b');
    expect(line).toContain('Воркер подтвердил запуск');
  });

  it('maps a Go approval conflict on launch to actionable Russian without raw wording', () => {
    const input = { title: 'Проверка', brief: 'x', harness: 'pi', model: MODEL, effort: 'high' };
    const call = cardCall(
      callBlock('mcp__canterlot__session_spawn', input),
      resultBlock('no_executor_available: approval conflict: approval already decided', { summary: 'error' }),
      { root: true },
    );
    const { target } = mountCard(call);
    const error = flat(role(target, 'spawn-error')!);
    expect(error).toContain('согласие');
    expect(error).not.toContain('approval conflict');
    expect(error).not.toContain('already decided');
  });
});
