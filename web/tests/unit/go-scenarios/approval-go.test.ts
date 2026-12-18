import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { spawnApprovalView } from '#lib/requests/spawnApprovalView.js';
import type { RequestItem } from '#lib/stores/requests.svelte.js';
import { M1, MODEL, PRIVATE_BINDING, PRIVATE_OWNER, PRIVATE_PROFILE } from './fixtures.js';

const runtime = {
  machines: {
    items: new Map([[M1, { id: M1, name: 'workstation' }]]),
  },
};
vi.mock('#lib/app/runtime.js', () => ({ getRuntime: () => runtime }));

const { default: SpawnApprovalCard } = await import('#lib/requests/SpawnApprovalCard.svelte');
const { default: RequestCard } = await import('#lib/requests/RequestCard.svelte');

const GO = {
  choice: {
    owner_id: PRIVATE_OWNER,
    machine_id: M1,
    harness: 'pi',
    account: 'go-a',
    profile_id: PRIVATE_PROFILE,
    binding_revision: PRIVATE_BINDING,
    account_revision: 1,
    catalog_generation: 2,
    model: MODEL,
    pricing: 'paid',
  },
  intent: { kind: 'explicit', account: 'go-a' },
  basis: 'Explicit',
  effort: 'high',
  turn_cost: 5,
  needs_explicit_approval: true,
  explicit_approval: {
    approval_id: '00000000-0000-4000-8000-000000000401',
    requester_conversation_id: '00000000-0000-4000-8000-000000000501',
    operation_key: 'spawn:00000000-0000-4000-8000-000000000601',
  },
};

const PAYLOAD = {
  harness: 'pi',
  model: MODEL,
  effort: 'high',
  title: null,
  workdir: '/work/app',
  isolated: false,
  base: null,
  preset: 'clean',
  permission_mode: 'ask',
  brief: 'Разобрать падающий тест',
  subscribe: true,
  chain_depth: 0,
  machine_id: M1,
  go: GO,
};

function goFact(payload: unknown, label: string): string | undefined {
  return spawnApprovalView(payload).facts.find((fact) => fact.label === label)?.value;
}

describe('spawnApprovalView Go facts', () => {
  it('names the assigned account, price class, scope and machine without showing Auto as the account', () => {
    const view = spawnApprovalView(PAYLOAD, new Map([[M1, 'workstation']]));
    expect(view.facts.find((fact) => fact.label === 'Подписка Go')?.value).toBe('go-a');
    expect(view.facts.find((fact) => fact.label === 'Цена')?.value).toBe('платно');
    expect(view.facts.find((fact) => fact.label === 'Согласие Go')?.value).toContain('Разовое');
    expect(view.facts.find((fact) => fact.label === 'Согласие Go')?.value).toContain(
      'только на этот запуск',
    );
    expect(view.facts.find((fact) => fact.label === 'Машина')?.value).toBe('workstation');
    expect(view.facts.find((fact) => fact.label === 'Модель')?.value).toContain('deepseek-v4.1-flash');
    expect(view.facts.some((fact) => fact.label === 'Подписка Go' && fact.value === 'Авто')).toBe(false);
  });

  it('distinguishes standing rights from one-time consent', () => {
    expect(
      goFact({ ...PAYLOAD, go: { ...GO, needs_explicit_approval: false, explicit_approval: undefined } }, 'Согласие Go'),
    ).toContain('Постоянное');
    expect(
      goFact({ ...PAYLOAD, go: { ...GO, needs_explicit_approval: false, explicit_approval: undefined } }, 'Согласие Go'),
    ).toContain('не расширяет');
  });

  it('leaves a legacy approval card without Go facts', () => {
    const view = spawnApprovalView({ harness: 'codex', model: 'gpt-5', permission_mode: 'ask', brief: 'b' });
    expect(view.facts.some((fact) => fact.label.includes('Go'))).toBe(false);
    expect(view.facts.some((fact) => fact.label === 'Подписка Go')).toBe(false);
  });


  it('does not claim standing permission for malformed or unknown approval evidence', () => {
    const malformed = [
      { ...GO, needs_explicit_approval: undefined },
      { ...GO, needs_explicit_approval: 'false' },
      { ...GO, needs_explicit_approval: false, explicit_approval: GO.explicit_approval },
      { ...GO, needs_explicit_approval: false, explicit_approval: { approval_id: 123 } },
      { ...GO, needs_explicit_approval: false, explicit_approval: 'not-an-object' },
      { ...GO, needs_explicit_approval: false, explicit_approval: null },
    ];
    for (const go of malformed) {
      const view = spawnApprovalView({ ...PAYLOAD, go });
      const all = [view.warning ?? '', ...view.facts.map((fact) => `${fact.label}: ${fact.value}`)].join(' ');
      expect(all, JSON.stringify(go)).not.toContain('Постоянное');
      expect(all, JSON.stringify(go)).not.toContain('уже действует');
      expect(view.warning, JSON.stringify(go)).toBeTruthy();
    }
  });
});

beforeEach(() => {
  vi.stubGlobal('matchMedia', (query: string) => ({
    media: query,
    matches: false,
    addEventListener: vi.fn(),
    removeEventListener: vi.fn(),
    onchange: null,
    dispatchEvent: vi.fn(),
    addListener: vi.fn(),
    removeListener: vi.fn(),
  }));
});

let instance: ReturnType<typeof mount> | undefined;

afterEach(async () => {
  if (instance) await unmount(instance);
  instance = undefined;
  vi.unstubAllGlobals();
  document.body.textContent = '';
});

function renderCard(request: RequestItem): HTMLElement {
  const target = document.createElement('div');
  document.body.appendChild(target);
  instance = mount(SpawnApprovalCard, { target, props: { request, onDecision: vi.fn(async () => undefined) } });
  flushSync();
  return target;
}

function renderRequest(request: RequestItem): HTMLElement {
  const target = document.createElement('div');
  document.body.appendChild(target);
  instance = mount(RequestCard, { target, props: { request, onDecision: vi.fn(async () => undefined) } });
  flushSync();
  return target;
}

const openRequest = (payload: unknown): RequestItem => ({
  id: 'req-go',
  conversationId: 'conv-1',
  kind: 'spawn_approval',
  state: 'open',
  payload,
});

describe('Go approval cards', () => {
  it('shows assigned account, price, one-time scope and machine in the card', () => {
    const target = renderCard(openRequest(PAYLOAD));
    const text = target.textContent ?? '';
    expect(text).toContain('go-a');
    expect(text).toContain('платно');
    expect(text).toContain('Разовое');
    expect(text).toContain('workstation');
    expect(text).toContain('Pi');
    expect(text).toContain('deepseek-v4.1-flash');
    expect(text).not.toContain(PRIVATE_PROFILE);
    expect(text).not.toContain(PRIVATE_BINDING);
    expect(text).not.toContain('Подписка Go: Авто');
  });

  it('keeps a malformed approval card warning instead of claiming a standing right', () => {
    const target = renderCard(
      openRequest({
        ...PAYLOAD,
        go: { ...GO, needs_explicit_approval: false, explicit_approval: GO.explicit_approval },
      }),
    );
    const text = target.textContent ?? '';
    expect(text).toContain('не подтверждено');
    expect(text).not.toContain('Постоянное');
  });

  it('shows the assigned Go account in the collapsed subject line', () => {
    const target = renderRequest({
      ...openRequest(PAYLOAD),
      state: 'applied',
      winnerDecision: { kind: 'permission', behavior: 'allow' },
    });
    const text = target.textContent ?? '';
    expect(text).toContain('Подписка Go: go-a');
    expect(text).toContain('Запуск сессии');
  });
});
