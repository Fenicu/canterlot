import { describe, expect, it } from 'vitest';
import { fromPolicy, isDirty, toPolicy, type Policy } from '#lib/screens/settings/routingPolicy.js';
import { settingsChangeView } from '#lib/requests/settingsChangeView.js';
import { runDetails } from '#lib/screens/settings/schedules.js';
import { MODEL } from './fixtures.js';

const policy: Policy = {
  task_types: {
    bugfix: {
      title: 'Исправление',
      isolated: true,
      candidates: [
        {
          harness: 'opencode',
          model: MODEL,
          effort: 'high',
          go_intent: { kind: 'explicit', account: 'go-a' },
        },
        { harness: 'pi', model: MODEL, effort: 'high', go_intent: { kind: 'auto' } },
        { harness: 'codex', model: 'default' },
      ],
    },
  },
  providers: {},
  max_parallel: {},
  unlimited_models: [],
  unknown_limits: 'allow',
};

describe('routing policy Go round-trip', () => {
  it('keeps explicit, auto and absent distinct without reordering or null account', () => {
    const draft = fromPolicy(policy);
    expect(isDirty(draft, policy)).toBe(false);
    const saved = toPolicy(draft);
    const candidates = saved.task_types!.bugfix!.candidates;
    expect(candidates.map((candidate) => [candidate.harness, candidate.model])).toEqual([
      ['opencode', MODEL],
      ['pi', MODEL],
      ['codex', 'default'],
    ]);
    expect(candidates[0]!.go_intent).toEqual({ kind: 'explicit', account: 'go-a' });
    expect(candidates[1]!.go_intent).toEqual({ kind: 'auto' });
    expect(Object.prototype.hasOwnProperty.call(candidates[2]!, 'go_intent')).toBe(false);
    expect(JSON.stringify(candidates[1]!.go_intent)).toBe('{"kind":"auto"}');
    expect(JSON.stringify(candidates[1]!.go_intent)).not.toContain('account');
  });

  it('preserves an unknown saved Go intent untouched instead of turning it into auto', () => {
    const raw = { kind: 'future', marker: 'RAW_FUTURE_GO' };
    const savedPolicy: Policy = {
      ...policy,
      task_types: {
        bugfix: {
          ...policy.task_types!.bugfix!,
          candidates: [{ harness: 'pi', model: MODEL, effort: 'high', go_intent: raw as never }],
        },
      },
    };
    const draft = fromPolicy(savedPolicy);
    expect(isDirty(draft, savedPolicy)).toBe(false);
    expect(toPolicy(draft).task_types!.bugfix!.candidates[0]!.go_intent).toEqual(raw);
  });
});

describe('settings change view shows exact Go choices', () => {
  const baseSchedule = {
    name: 'Ночная проверка',
    enabled: true,
    cron: '0 3 * * *',
    timezone: 'UTC',
    target: {
      kind: 'new_session',
      machine_id: 'm1',
      workdir: '/work',
      route: { task_type: 'bugfix' },
      permission_mode: 'ask',
    },
    prompt: 'тесты',
    precheck: null,
    precheck_timeout_seconds: 60,
    catch_up_minutes: 30,
    overlap: 'skip',
    title_template: '{name} · {date}',
    machine_name: 'workstation',
    workdir: '/work',
    next_fires: [],
    parent_title: null,
    group_name: null,
  };

  it('shows explicit account and context on a cosmetic schedule edit without losing it', () => {
    const before = { ...baseSchedule, go_intent: { kind: 'explicit', account: 'go-a' } };
    const after = { ...before, name: 'Новое имя' };
    const view = settingsChangeView({
      setting: 'schedule',
      reason: 'x',
      base_revision: 1,
      before,
      after,
    });
    const texts = view.lines.map((line) => line.text);
    expect(texts).toContain('Подписка Go: аккаунт go-a');
    expect(texts).toContain('Название: Ночная проверка → Новое имя');
  });

  it('distinguishes prepared profiles from managed Auto in schedule consent', () => {
    const changed = settingsChangeView({
      setting: 'schedule', reason: 'x', base_revision: 1,
      before: { ...baseSchedule, go_intent: { kind: 'auto' } },
      after: { ...baseSchedule, go_intent: { kind: 'native_auto' } },
    }).lines;
    expect(changed).toContainEqual({
      mark: 'changed',
      text: 'Подписка Go: Авто → Авто · профили Go',
    });
  });

  it('shows change from explicit to auto and deliberate clear to the old path', () => {
    const explicit = { ...baseSchedule, go_intent: { kind: 'explicit', account: 'go-b' } };
    const auto = { ...explicit, go_intent: { kind: 'auto' } };
    const changed = settingsChangeView({
      setting: 'schedule',
      reason: 'x',
      base_revision: 1,
      before: explicit,
      after: auto,
    }).lines;
    expect(changed).toContainEqual({
      mark: 'changed',
      text: 'Подписка Go: аккаунт go-b → Авто',
    });
    const cleared = settingsChangeView({
      setting: 'schedule',
      reason: 'x',
      base_revision: 1,
      before: explicit,
      after: { ...explicit, go_intent: null },
    }).lines;
    expect(cleared).toContainEqual({
      mark: 'changed',
      text: 'Подписка Go: аккаунт go-b → прежний путь',
    });
  });

  it('shows candidate Go choice changes in routing policy proposals', () => {
    const before: Policy = {
      ...policy,
      task_types: {
        bugfix: {
          title: 'Исправление',
          candidates: [{ harness: 'pi', model: MODEL, go_intent: { kind: 'explicit', account: 'go-a' } }],
        },
      },
    };
    const after: Policy = {
      ...before,
      task_types: {
        bugfix: {
          title: 'Исправление',
          candidates: [{ harness: 'pi', model: MODEL, go_intent: { kind: 'auto' } }],
        },
      },
    };
    const view = settingsChangeView({
      setting: 'routing',
      reason: 'x',
      base_revision: 1,
      before,
      after,
    });
    expect(view.lines.map((line) => line.text)).toContain(
      'Подписка Go: аккаунт go-a → Авто',
    );
  });
});

describe('schedule run refusals', () => {
  it('reads Go refusals and revoked rights as actionable Russian', () => {
    expect(runDetails({ reason: 'go_policy_denied', detail: 'policy refused: delegates' }).reason).toMatch(
      /OpenCode Go|права/,
    );
    expect(runDetails({ reason: 'go_policy_denied', detail: 'policy refused: delegates' }).reason).not.toContain(
      'go_policy_denied',
    );
    expect(runDetails({ reason: 'pinned_account_mismatch' }).reason).toContain('аккаунт');
    expect(runDetails({ reason: 'go_intent_requires_route' }).reason).toContain('маршрут');
    expect(runDetails({ reason: 'declaration_changed' }).reason).toContain('Профиль');
    expect(runDetails({ reason: 'pricing_unavailable' }).reason).toContain('тариф');
  });
});


describe('settings change view preserves duplicate candidates and task Go changes', () => {
  const basePolicy = {
    providers: {},
    max_parallel: {},
    unlimited_models: [],
    unknown_limits: 'allow' as const,
  };
  const first = {
    harness: 'pi',
    model: MODEL,
    effort: 'high',
    nudge: false,
    exclude_workdirs: [],
    go_intent: { kind: 'explicit' as const, account: 'go-a' },
  };
  const second = {
    harness: 'pi',
    model: MODEL,
    effort: 'high',
    nudge: false,
    exclude_workdirs: [],
    go_intent: { kind: 'explicit' as const, account: 'go-b' },
  };

  it('shows only the changed first candidate when duplicate harness/model A+B differ in Go choice', () => {
    const before: Policy = {
      ...basePolicy,
      task_types: {
        bugfix: {
          title: 'Исправление',
          candidates: [first, second],
        },
      },
    };
    const after: Policy = {
      ...basePolicy,
      task_types: {
        bugfix: {
          title: 'Исправление',
          candidates: [{ ...first, go_intent: { kind: 'auto' as const } }, second],
        },
      },
    };
    const view = settingsChangeView({
      setting: 'routing',
      reason: 'x',
      base_revision: 1,
      before,
      after,
    });
    const texts = view.lines.map((line) => line.text);
    expect(texts).toContain(`Кандидат 1 pi/${MODEL} · Подписка Go: аккаунт go-a → Авто`);
    expect(texts.some((text) => text.includes('go-b'))).toBe(false);
  });

  it('keeps duplicate order swaps visible with before and after accounts', () => {
    const before: Policy = {
      ...basePolicy,
      task_types: {
        bugfix: { title: 'Исправление', candidates: [first, second] },
      },
    };
    const after: Policy = {
      ...basePolicy,
      task_types: {
        bugfix: { title: 'Исправление', candidates: [second, first] },
      },
    };
    const lines = settingsChangeView({
      setting: 'routing',
      reason: 'x',
      base_revision: 1,
      before,
      after,
    }).lines;
    const order = lines.find((line) => line.text.includes('Порядок кандидатов'));
    expect(order, 'order line').toBeDefined();
    expect(order!.text).toContain('Подписка Go: аккаунт go-a');
    expect(order!.text).toContain('Подписка Go: аккаунт go-b');
    expect(order!.text).toContain('было');
    expect(order!.text).toContain('стало');
  });

  it('shows account or Auto when adding and removing a whole task or candidate', () => {
    const before: Policy = {
      ...basePolicy,
      task_types: {
        old: {
          title: 'Старый',
          candidates: [{ harness: 'opencode', model: MODEL, go_intent: { kind: 'auto' as const } }],
        },
      },
    };
    const after: Policy = {
      ...basePolicy,
      task_types: {
        fresh: {
          title: 'Новый',
          candidates: [
            { harness: 'pi', model: MODEL, effort: 'high', go_intent: { kind: 'explicit' as const, account: 'go-c' } },
            { harness: 'pi', model: MODEL, go_intent: { kind: 'auto' as const } },
          ],
        },
      },
    };
    const texts = settingsChangeView({
      setting: 'routing',
      reason: 'x',
      base_revision: 1,
      before,
      after,
    }).lines.map((line) => line.text);
    expect(texts).toContain('Тип задачи «Старый» удалён');
    expect(texts).toContain(`Удалён кандидат opencode/${MODEL} · Подписка Go: Авто`);
    expect(texts).toContain('Тип задачи «Новый» добавлен');
    expect(texts).toContain(`Добавлен кандидат pi/${MODEL} · Подписка Go: аккаунт go-c`);
    expect(texts).toContain(`Добавлен кандидат pi/${MODEL} · Подписка Go: Авто`);
  });

  it('shows affected candidate and account when a repeated model candidate is removed', () => {
    const before: Policy = {
      ...basePolicy,
      task_types: {
        bugfix: { title: 'Исправление', candidates: [first, second] },
      },
    };
    const after: Policy = {
      ...basePolicy,
      task_types: {
        bugfix: { title: 'Исправление', candidates: [second] },
      },
    };
    const texts = settingsChangeView({
      setting: 'routing',
      reason: 'x',
      base_revision: 1,
      before,
      after,
    }).lines.map((line) => line.text);
    expect(texts).toContain(`Удалён кандидат pi/${MODEL} · Подписка Go: аккаунт go-a`);
    expect(texts.some((text) => text.includes('go-b'))).toBe(false);
  });
});

it('accepts a disabled nudge on the first eligible model without bypassing other models', async () => {
  const { nativeRoute } = await import('#lib/go/nativeAuto.js');
  const candidate = { harness: 'pi', model: MODEL, effort: 'high', nudge: false };
  const task = { isolated: false, candidates: [candidate] };
  const view = { native_start_available: true, native_choices: [
    { ...candidate, machine_id: 'm', label: 'secondary', status: 'measured', revision: 'r', owner_auto_allowed: true }
  ] } as unknown as import('#lib/go/types.js').GoAccountsView;
  const scope = (candidates: unknown[]) => nativeRoute(view, 'm', { ...task, candidates }, 'high', '/srv/demo');
  expect(scope([{ ...candidate, nudge: true }])).toBeNull();
  const first = { ...candidate, model: 'other' };
  expect(scope([first, candidate])).toBeNull();
  expect(scope([{ ...first, exclude_workdirs: ['/srv'] }, candidate])?.model).toBe(MODEL);
});
