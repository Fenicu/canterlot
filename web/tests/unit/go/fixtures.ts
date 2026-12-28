import type { components } from '#lib/api/generated/openapi.js';

export type GoAccountView = components['schemas']['GoAccountView'];
export type GoAccountsView = components['schemas']['GoAccountsView'];
export type GoAccountConsumerView = components['schemas']['GoConsumerView'];
export type GoAccountBlockerView = components['schemas']['GoAccountBlockerView'];
export type GoConversionPreviewView = components['schemas']['GoConversionPreviewView'];
export type GoModelEffortView = components['schemas']['GoModelEffortView'];

export const M1 = '00000000-0000-4000-8000-000000000101';
export const M2 = '00000000-0000-4000-8000-000000000102';
export const PROFILE = '00000000-0000-4000-8000-000000000201';
export const BINDING = '00000000-0000-4000-8000-000000000301';
export const CONFIRM = '00000000-0000-4000-8000-000000000401';
export const CONVERSATION = '00000000-0000-4000-8000-000000000501';
export const SCHEDULE = '00000000-0000-4000-8000-000000000701';
export const MODEL = 'opencode-go/deepseek-v4.1-flash';
export const MODEL_ALT = 'opencode-go/deepseek-v4-pro';

export function makeModel(
  model = MODEL,
  efforts = ['medium', 'high'],
  default_effort = 'medium',
): GoModelEffortView {
  return { model, efforts, default_effort };
}

export function makeConsumer(patch: Partial<GoAccountConsumerView> = {}): GoAccountConsumerView {
  return {
    machine_id: M1,
    machine_name: 'workstation',
    harness: 'opencode',
    profile_id: PROFILE,
    binding_revision: BINDING,
    account_revision: 1,
    catalog_state: 'ready',
    catalog_generation: 2,
    models: [makeModel()],
    ...patch,
  };
}

export function makeBlocker(
  code: string,
  message = 'RAW_SERVER_BLOCKER',
  patch: Partial<GoAccountBlockerView> = {},
): GoAccountBlockerView {
  return { code, message, ...patch };
}

export function makeAccount(
  account: string,
  patch: Partial<GoAccountView> = {},
): GoAccountView {
  return {
    account,
    status: 'ready',
    evidence: 'published',
    blockers: [],
    permissions: { auto_enabled: false, delegates_allowed: false, revision: 1 },
    lifecycle: {
      mode: 'named',
      origin: 'fresh',
      polling_machine_id: M1,
      polling_machine_name: 'workstation',
      converted_at: '2026-12-17T09:00:00.000Z',
      updated_at: '2026-12-17T09:00:00.000Z',
    },
    sources: [
      {
        machine_id: M1,
        machine_name: 'workstation',
        profile_id: PROFILE,
        binding_revision: BINDING,
        source_state: 'ready',
        account_revision: 1,
      },
    ],
    consumers: [
      makeConsumer({ harness: 'opencode' }),
      makeConsumer({ harness: 'pi' }),
    ],
    legacy_scopes: [],
    windows: null,
    poll: {
      started_at: null,
      fetched_at: null,
      received_at: null,
      age_seconds: null,
      last_failure_at: null,
      last_failure: null,
      retry_after_seconds: null,
      in_flight: false,
      last_good_retained: false,
    },
    ...patch,
  };
}

export function makeView(
  accounts: GoAccountView[] = [makeAccount('go-primary')],
  patch: Partial<GoAccountsView> = {},
): GoAccountsView {
  return {
    accounts,
    notice: 'Публичное уведомление хаба',
    turn_cost: { turn_cost: 5, revision: 4 },
    ...patch,
  };
}

export function makePreview(
  account = 'owner',
  kind: 'fresh' | 'conversion' = 'conversion',
  patch: Partial<GoConversionPreviewView> = {},
): GoConversionPreviewView {
  return {
    preview_id: 'preview-1',
    confirmation_id: CONFIRM,
    kind,
    account,
    status: 'ready',
    blockers: [],
    polling_machine_id: M1,
    polling_machine_name: 'workstation',
    legacy_scopes:
      kind === 'conversion'
        ? [{ machine_id: M1, machine_name: 'workstation', harness: 'pi' }]
        : [],
    required_legacy_scopes:
      kind === 'conversion'
        ? [{ machine_id: M1, machine_name: 'workstation', harness: 'pi' }]
        : [],
    expected: {
      polling_machine_id: M1,
      legacy_scopes:
        kind === 'conversion'
          ? [{ machine_id: M1, machine_name: 'workstation', harness: 'pi' }]
          : [],
      lifecycle_updated_at: '2026-12-17T09:00:00.000Z',
      source_profile_id: PROFILE,
      source_binding_revision: BINDING,
      source_account_revision: 1,
      snapshot_attempt: 7,
      snapshot_hub_started_at: '2026-12-17T09:59:00.000Z',
      launches: [{ harness: 'pi', generation: 2 }],
      permission_revision: 1,
      turn_cost_revision: 4,
    },
    affected: {
      chats: [],
      rules: [],
      schedules: [],
    },
    notice: 'Публичное уведомление предпросмотра',
    ...patch,
  };
}

export function trialAccount(name: string, monthly: number, at: string) {
  const account = makeAccount(name);
  const window = (used: number) => ({
    observed_at: at, used_permille: used, status: used === 1000 ? 'rate_limited' as const : 'ok' as const,
    resets_at: new Date(Date.parse(at) + 3600000).toISOString(),
  });
  return makeAccount(name, {
    status: 'missing', evidence: 'trial',
    lifecycle: { ...account.lifecycle, mode: 'legacy', origin: 'legacy' },
    poll: { ...account.poll, started_at: at, age_seconds: 30 },
    windows: { five_hour: window(0), weekly: window(110), monthly: window(monthly) },
  });
}
