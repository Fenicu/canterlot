import type { GoAccountsView, GoAccountView, GoConsumerView, GoIntentInput } from '#lib/go/types.js';
import type { ChatStore } from '#lib/stores/chat.svelte.js';
import type { ListRow } from '#lib/stores/list.svelte.js';

export const M1 = '00000000-0000-4000-8000-000000000101';
export const M2 = '00000000-0000-4000-8000-000000000102';
export const PROFILE = '00000000-0000-4000-8000-000000000201';
export const BINDING = '00000000-0000-4000-8000-000000000301';
export const MODEL = 'opencode-go/deepseek-v4.1-flash';
export const MODEL_ALT = 'opencode-go/deepseek-v4-pro';
const NOW = '2026-12-17T09:00:00.000Z';

export function consumer(patch: Partial<GoConsumerView> = {}): GoConsumerView {
  return {
    machine_id: M1,
    machine_name: 'workstation',
    harness: 'opencode',
    profile_id: PROFILE,
    binding_revision: BINDING,
    account_revision: 1,
    catalog_state: 'ready',
    catalog_generation: 2,
    models: [{ model: MODEL, efforts: ['medium', 'high'], default_effort: 'medium' }],
    ...patch,
  };
}

export function account(name: string, patch: Partial<GoAccountView> = {}): GoAccountView {
  return {
    account: name,
    status: 'ready',
    evidence: 'published',
    blockers: [],
    permissions: { auto_enabled: false, delegates_allowed: false, revision: 1 },
    lifecycle: {
      mode: 'named',
      origin: 'fresh',
      polling_machine_id: M1,
      polling_machine_name: 'workstation',
      converted_at: NOW,
      updated_at: NOW
    },
    sources: [
      {
        machine_id: M1,
        machine_name: 'workstation',
        profile_id: PROFILE,
        binding_revision: BINDING,
        source_state: 'ready',
        account_revision: 1
      }
    ],
    consumers: [consumer({ harness: 'opencode' }), consumer({ harness: 'pi' })],
    legacy_scopes: [],
    windows: null,
    poll: {
      started_at: NOW,
      fetched_at: NOW,
      received_at: NOW,
      age_seconds: 10,
      last_failure_at: null,
      last_failure: null,
      retry_after_seconds: null,
      in_flight: false,
      last_good_retained: false
    },
    ...patch
  };
}

/** A is declared for OpenCode and Pi, B only for Pi; one shared model on both. */
export function twoAccountsView(): GoAccountsView {
  return {
    accounts: [
      account('go-primary', {
        permissions: { auto_enabled: true, delegates_allowed: false, revision: 2 }
      }),
      account('go-pi', {
        permissions: { auto_enabled: true, delegates_allowed: true, revision: 1 },
        sources: [
          {
            machine_id: M1,
            machine_name: 'workstation',
            profile_id: '00000000-0000-4000-8000-000000000202',
            binding_revision: '00000000-0000-4000-8000-000000000302',
            source_state: 'ready',
            account_revision: 1
          }
        ],
        consumers: [consumer({ harness: 'pi' })]
      })
    ],
    notice: 'Публичное уведомление',
    turn_cost: { turn_cost: 5, revision: 1 }
  };
}

export function listRow(patch: Partial<ListRow> = {}): ListRow {
  return {
    id: 'conv-go-1',
    title: 'Именованный чат',
    title_source: 'user',
    color: null,
    pinned: false,
    archived: false,
    groups: [],
    group_pins: [],
    parent_id: null,
    spawn_depth: 0,
    machine: { id: M1, name: 'workstation' },
    harness: { id: 'opencode', title: 'OpenCode', provider: 'opencode' },
    workdir: '/srv/demo',
    created_at: '2026-12-17T09:00:00.000Z',
    model: MODEL,
    effort: 'high',
    permission_mode: 'owner',
    activity: { state: 'idle', evidence: {} },
    unread_count: 0,
    queue: { queued: 0, pause_reasons: [], hold_reasons: [] },
    crunch: { enabled: false },
    last_activity_at: null,
    ...patch
  };
}

export function chatWith(detail: Record<string, unknown> = {}, patch: Record<string, unknown> = {}): ChatStore {
  return {
    id: 'conv-go-1',
    detail: {
      title: 'Именованный чат',
      harness: { id: 'opencode', title: 'OpenCode', provider: 'opencode' },
      machine: { id: M1, name: 'workstation' },
      model: MODEL,
      effort: 'high',
      ...detail
    },
    settings: { effective: { model: MODEL, effort: 'high', permission_mode: 'owner' }, pending: {}, rev: 1 },
    execution: { state: 'running', live: true, generation: 2 },
    activity: { state: 'working', evidence: { phase: 'generating' } },
    phase: null,
    queue: { pause_reasons: [], hold_reasons: [], run_slot: 'free', queued: 0 },
    requests: { items: new Map() },
    alarms: [],
    spawnQueue: [],
    timeline: { entries: [] },
    blocks: new Map(),
    backgroundFacts: new Map(),
    nudge: null,
    goal: null,
    turnRecorded: true,
    crunch: { enabled: false, resume_text: null },
    ...patch
  } as unknown as ChatStore;
}

export const explicit = (name = 'go-primary'): GoIntentInput => ({ kind: 'explicit', account: name });
