// Общие публичные фикстуры сценариев Go: только имена аккаунтов и машин,
// никаких профилей, ключей и локальных путей.

export const M1 = '00000000-0000-4000-8000-000000000101';
export const MODEL = 'opencode-go/deepseek-v4.1-flash';
export const PRIVATE_PROFILE = '00000000-0000-4000-8000-000000000201';
export const PRIVATE_BINDING = '00000000-0000-4000-8000-000000000301';
export const PRIVATE_OWNER = '00000000-0000-4000-8000-0000000000d1';

export function accountsView(accounts: 'two' | 'only-a' | 'none' = 'two') {
  const consumer = (harness: string) => ({
    machine_id: M1,
    machine_name: 'workstation',
    harness,
    profile_id: PRIVATE_PROFILE,
    binding_revision: PRIVATE_BINDING,
    account_revision: 1,
    catalog_state: 'ready' as const,
    catalog_generation: 2,
    models: [{ model: MODEL, efforts: ['high'], default_effort: 'high' }],
  });
  const account = (name: string, harnesses: string[]) => ({
    account: name,
    status: 'ready' as const,
    evidence: 'published' as const,
    blockers: [],
    permissions: { auto_enabled: true, delegates_allowed: false, revision: 1 },
    lifecycle: {
      mode: 'named' as const,
      origin: 'fresh' as const,
      polling_machine_id: M1,
      polling_machine_name: 'workstation',
      converted_at: '2026-12-17T09:00:00.000Z',
      updated_at: '2026-12-17T09:00:00.000Z',
    },
    sources: [],
    consumers: harnesses.map(consumer),
    legacy_scopes: [],
    windows: null,
    poll: {
      started_at: '2026-12-17T10:00:00.000Z',
      fetched_at: '2026-12-17T10:00:05.000Z',
      received_at: '2026-12-17T10:00:06.000Z',
      age_seconds: 30,
      last_failure_at: null,
      last_failure: null,
      retry_after_seconds: null,
      in_flight: false,
      last_good_retained: false,
    },
  });
  const list =
    accounts === 'none'
      ? []
      : accounts === 'only-a'
        ? [account('go-a', ['opencode', 'pi'])]
        : [account('go-a', ['opencode', 'pi']), account('go-b', ['pi'])];
  return {
    accounts: list,
    notice: 'Публичное уведомление хаба',
    turn_cost: { turn_cost: 5, revision: 4 },
  };
}

export function goTrace() {
  const profile = PRIVATE_PROFILE;
  const binding = PRIVATE_BINDING;
  return {
    policy_revision: 51,
    turn_cost: 5,
    decision: {
      policy_revision: 51,
      task_type: 'bugfix',
      level: 'high',
      harness: 'pi',
      model: MODEL,
      effort: 'high',
      preset: null,
      nudge: false,
      watchdog_minutes: null,
      expected_minutes: 60,
      go_account: 'go-b',
      go_pricing: 'paid',
      go_basis: 'auto_paid',
      go_intent: 'auto',
      considered: [
        { harness: 'opencode', model: MODEL, verdict: 'account_refused', reason: 'RAW_CONSIDERED_REASON' },
        { harness: 'pi', model: MODEL, verdict: 'chosen', reason: 'account selected' },
      ],
    },
    error: null,
    selected: {
      account: 'go-b',
      harness: 'pi',
      model: MODEL,
      pricing: 'paid',
      profile_id: profile,
      binding_revision: binding,
      account_revision: 1,
      catalog_generation: 2,
      basis: 'auto_paid',
      intent: 'auto',
    },
    approval_required: null,
    candidates: [
      {
        harness: 'opencode',
        model: MODEL,
        resolved_model: null,
        account_intent: 'explicit:go-a',
        verdict: 'account_refused',
        reason: 'RAW_CANDIDATE_REASON',
        selected_account: null,
        selected_price: null,
        effective_price: 'paid',
        accounts: [
          {
            account: 'go-a',
            harness: 'opencode',
            model: MODEL,
            profile_id: profile,
            binding_revision: binding,
            effective_price: 'paid',
            outcome: 'refused',
            basis: null,
            refusal: { code: 'not_auto_eligible', detail: 'RAW_REFUSAL_DETAIL' },
            reason: 'refused: RAW_ACCOUNT_REASON',
            score: null,
          },
        ],
      },
      {
        harness: 'pi',
        model: MODEL,
        resolved_model: null,
        account_intent: 'auto',
        verdict: 'chosen',
        reason: 'account selected',
        selected_account: 'go-b',
        selected_price: 'paid',
        effective_price: 'paid',
        accounts: [
          {
            account: 'go-b',
            harness: 'pi',
            model: MODEL,
            profile_id: profile,
            binding_revision: binding,
            effective_price: 'paid',
            outcome: 'selected',
            basis: 'auto_paid',
            refusal: null,
            reason: 'chosen: M=6, K=5, active=1, awaiting=1, unobserved=2, score=1',
            score: {
              M: 6,
              K: 5,
              margin: 6,
              k: 5,
              active_paid: 1,
              awaiting_reflection_paid: 1,
              unobserved: 2,
              score: 1,
            },
          },
        ],
      },
    ],
  };
}

export const SCHEDULE_ID = '00000000-0000-4000-8000-000000000701';
export const CONVERSATION_ID = '00000000-0000-4000-8000-000000000501';

export function scheduleFixture(patch: Record<string, unknown> = {}) {
  return {
    id: SCHEDULE_ID,
    owner_id: PRIVATE_OWNER,
    name: 'Ночная проверка',
    enabled: true,
    cron: '0 3 * * *',
    timezone: 'UTC',
    target: {
      kind: 'new_session',
      machine_id: M1,
      workdir: '/work',
      route: { task_type: 'bugfix' },
      permission_mode: 'ask',
      preset: 'clean',
    },
    prompt: 'Прогони тесты',
    precheck: null,
    precheck_timeout_seconds: 60,
    catch_up_minutes: 30,
    overlap: 'skip',
    title_template: '{name} · {date}',
    next_fire_at: '2026-12-18T03:00:00.000Z',
    created_at: '2026-12-17T09:00:00.000Z',
    updated_at: '2026-12-17T09:00:00.000Z',
    revision: 3,
    go_intent: { kind: 'explicit', account: 'go-a' },
    go_account: 'go-a',
    ...patch,
  };
}
