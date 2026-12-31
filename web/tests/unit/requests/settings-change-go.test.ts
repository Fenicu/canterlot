import { afterEach, describe, expect, it } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import SettingsChangeCard from '#lib/requests/SettingsChangeCard.svelte';
import { settingsChangeView, settingsOutcome } from '#lib/requests/settingsChangeView.js';
import type { RequestItem } from '#lib/stores/requests.svelte.js';

const PRIVATE_MACHINE = 'PRIVATE_MACHINE_ID_00000000-0000-4000-8000-000000000101';
const PRIVATE_CHAT = 'PRIVATE_CONVERSATION_ID_00000000-0000-4000-8000-000000000501';
const PRIVATE_SCHEDULE = 'PRIVATE_SCHEDULE_ID_00000000-0000-4000-8000-000000000701';
const PRIVATE_PROOF = 'PRIVATE_READ_PROOF_TOKEN';
const PRIVATE_CONFIRM = 'PRIVATE_CONFIRMATION_ID';
const PRIVATE_PREVIEW = 'PRIVATE_PREVIEW_ID';
const PRIVATE_NESTED = 'PRIVATE_NESTED_TOKEN';
const PRIVATE_UNKNOWN = 'PRIVATE_UNKNOWN_FIELD';

const scope = {
  conversations: 'unchanged',
  routes: 'unchanged',
  pending_work: 'unchanged',
  schedules: 'unchanged'
};

const privateFields = {
  machine_id: PRIVATE_MACHINE,
  conversation_id: PRIVATE_CHAT,
  schedule_id: PRIVATE_SCHEDULE,
  read_proof: PRIVATE_PROOF,
  confirmation_id: PRIVATE_CONFIRM,
  preview_id: PRIVATE_PREVIEW,
  private_nested: { token: PRIVATE_NESTED }
};

function expectNoPrivate(view: unknown): void {
  const text = JSON.stringify(view);
  for (const marker of [
    PRIVATE_MACHINE,
    PRIVATE_CHAT,
    PRIVATE_SCHEDULE,
    PRIVATE_PROOF,
    PRIVATE_CONFIRM,
    PRIVATE_PREVIEW,
    PRIVATE_NESTED,
    PRIVATE_UNKNOWN
  ]) {
    expect(text).not.toContain(marker);
  }
  expect(text).not.toContain('[object Object]');
  expect(text).not.toContain('undefined');
}

function pairBefore(extra: Record<string, unknown> = {}) {
  return {
    linked: false,
    machine_name: 'workstation',
    harness: 'opencode',
    profile: 'go-main',
    usage_source: 'main',
    owner_chats: false,
    delegates_allowed: false,
    owner_auto_allowed: false,
    delegate_auto_allowed: false,
    affected: scope,
    paid_readiness: 'not_established',
    ...privateFields,
    ...extra
  };
}

function pairAfter(extra: Record<string, unknown> = {}) {
  return {
    ...pairBefore(),
    linked: true,
    owner_chats: true,
    ...extra
  };
}

function permissionEffect(extra: Record<string, unknown> = {}) {
  return {
    account: 'go-main',
    change: 'Авто управляемой пары go-main включается',
    summary: 'Авто управляемой пары go-main включается.',
    unissued_operations: 'Существующие неисполненные операции не отменяются.',
    conversations: 'Чаты, привязки и очереди не удаляются; чатов с неисполненными операциями: 1.',
    explicit_approvals: 'Разовые одобрения не меняются.',
    schedules: 'Расписания и правила не переписываются.',
    native_profile_rights: 'Права нативного профиля не меняются.',
    paid_readiness: 'Платная готовность не устанавливается.',
    ...extra
  };
}

function permissionsBefore(extra: Record<string, unknown> = {}) {
  return {
    account: 'go-main',
    auto_enabled: false,
    delegates_allowed: false,
    revision: 3,
    lifecycle: { mode: 'named', origin: 'fresh' },
    effective: {
      owner_explicit: 'not_governed_by_managed_permissions',
      owner_auto: 'disabled',
      delegates_explicit: 'requires_explicit_approval',
      delegate_auto: 'disabled_auto_and_delegates',
      delegate_auto_requires_both: true,
      native_profile_rights: 'separate',
      paid_readiness: 'not_established'
    },
    blockers: [],
    unknowns: ['paid_readiness_not_established'],
    affected: {
      complete: true,
      unissued_operations: { auto: 2, delegate: 1, total: 3 },
      conversations: { bound: 4, with_unissued_operations: 1 },
      explicit_approvals: { pending: 1, granted: 2 },
      schedules: { total: 5, enabled: 3 },
      rules: { total: 6 },
      claimed_or_running: 'not_stopped'
    },
    incomplete: [],
    paid_readiness: 'not_established',
    notice: 'Сохранённые права управляемой пары go-main',
    ...privateFields,
    ...extra
  };
}

function permissionsAfter(extra: Record<string, unknown> = {}) {
  return {
    ...permissionsBefore(),
    auto_enabled: true,
    revision: 4,
    effective: {
      ...permissionsBefore().effective,
      owner_auto: 'enabled',
      delegate_auto: 'disabled_delegates'
    },
    effect: permissionEffect(),
    ...extra
  };
}

function legacyConversionBefore(extra: Record<string, unknown> = {}) {
  return {
    action: 'convert',
    kind: 'conversion',
    account: 'go-main',
    machine_name: 'workstation',
    converted: false,
    lifecycle: 'legacy',
    saved_polling_machine_id: null,
    proposed_lifecycle: 'named',
    proposed_polling_machine_id: PRIVATE_MACHINE,
    proposed_origin: 'converted',
    status: 'ready',
    blocked: false,
    blockers: [],
    pending_work: 'not_detected',
    work_blockers: [],
    legacy_scopes: [{ machine_id: PRIVATE_MACHINE, machine_name: 'workstation', harness: 'opencode' }],
    affected: {
      complete: true,
      chats: [
        {
          conversation_id: PRIVATE_CHAT,
          machine_id: PRIVATE_MACHINE,
          machine_name: 'workstation',
          harness: 'opencode'
        }
      ],
      rules: [
        {
          machine_id: PRIVATE_MACHINE,
          machine_name: 'workstation',
          harness: 'opencode',
          group_kind: 'prefix',
          provider_group: 'opencode-go',
          target_kind: 'pair',
          target_subscription: 'opencode',
          target_account: 'go-main'
        }
      ],
      schedules: [
        { schedule_id: PRIVATE_SCHEDULE, enabled: true, will_suspend: true },
        {
          schedule_id: 'PRIVATE_SCHEDULE_ID_00000000-0000-4000-8000-000000000702',
          enabled: false,
          will_suspend: false
        }
      ]
    },
    carry_over: {
      free_blocks: {
        total: 1,
        by_scope: [
          {
            machine_id: PRIVATE_MACHINE,
            machine_name: 'workstation',
            harness: 'opencode',
            count: 1
          }
        ]
      }
    },
    effect: {
      conversion: 'not_converted',
      transition_reading: 'not_published',
      limit_alarms: 'not_evaluated',
      free_blocks_carry_over: 1,
      schedules_suspended: [PRIVATE_SCHEDULE],
      paid_readiness: 'not_established'
    },
    proposed: {
      applied: false,
      lifecycle: 'named',
      origin: 'converted',
      effect: 'convert_legacy_pair',
      paid_readiness: 'not_established'
    },
    unchanged: {
      conversations: true,
      routes: true,
      queued_work: true,
      permission_reset: false,
      authorizations: {
        owner_auto: 'unchanged',
        delegate_access: 'unchanged',
        delegate_auto: 'unchanged',
        native_approval: 'unchanged',
        native_execution: 'unchanged'
      }
    },
    not_performed: [
      'recovery',
      'legacy_poller_shutdown',
      'measurement_start',
      'native_pair_grant',
      'auto_or_delegate_grant',
      'subscription_continuity_confirmation',
      'paid_readiness'
    ],
    next_steps: [
      'owner_confirm_conversion',
      'fresh_named_measurement_before_paid_use'
    ],
    incomplete: [],
    paid_readiness: 'not_established',
    ...privateFields,
    ...extra
  };
}

function legacyConversionAfter(extra: Record<string, unknown> = {}) {
  const before = legacyConversionBefore();
  return {
    ...before,
    converted: true,
    lifecycle: 'named',
    saved_polling_machine_id: PRIVATE_MACHINE,
    effect: {
      ...before.effect,
      conversion: 'converted_named_pair',
      transition_reading: 'published',
      limit_alarms: 'may_evaluate'
    },
    proposed: {
      ...before.proposed,
      applied: true,
      effect: 'converted_named_pair',
      transition_reading: 'published',
      limit_alarms: 'may_evaluate'
    },
    next_steps: ['fresh_named_measurement_before_paid_use'],
    ...extra
  };
}

describe('settingsChangeView для go_native_pair', () => {
  it('подтверждение показывает пару, машину, связку и неизменные права без платной готовности', () => {
    const view = settingsChangeView({
      setting: 'go_native_pair',
      reason: 'связать чаты владельца с проверенной парой',
      base_revision: 12,
      before: pairBefore(),
      after: pairAfter()
    });
    expect(view.title).toBe('Связка профиля Go');
    expect(view.reason).toBe('связать чаты владельца с проверенной парой');
    const texts = view.lines.map((line) => line.text);
    expect(texts).toContain('Машина: workstation');
    expect(texts).toContain('Пара Go: профиль go-main · харнесс OpenCode · источник main');
    expect(texts).toContain('Действие: подтвердить связку пары с чатами владельца');
    expect(texts).toContain('Связка пары: сейчас — не связана; предлагается — связана');
    expect(texts).toContain('Чаты владельца: сейчас — доступа нет; предлагается — доступ разрешён');
    expect(texts).toContain('Доступ делегатов: без изменений — запрещён');
    expect(texts).toContain('Авто владельца: без изменений — выключено');
    expect(texts).toContain('Авто делегатов: без изменений — выключено');
    expect(texts).toContain(
      'Охват: чаты — без изменений; маршруты — без изменений; очередь — без изменений; расписания — без изменений'
    );
    expect(texts).toContain('Платная готовность не установлена: до платных ходов нужен свежий именованный замер');
    expectNoPrivate(view);
  });

  it('все шесть действий разрешений названы точно и не смешивают Авто с доступом делегатов', () => {
    const cases: Array<{
      action: string;
      before: Record<string, unknown>;
      after: Record<string, unknown>;
      actionLine: string;
      changeLine: string;
      extra?: string;
    }> = [
      {
        action: 'grant',
        before: { delegates_allowed: false },
        after: { delegates_allowed: true },
        actionLine: 'Действие: разрешить доступ делегатам',
        changeLine: 'Доступ делегатов: сейчас — запрещён; предлагается — разрешён'
      },
      {
        action: 'revoke',
        before: { delegates_allowed: true },
        after: { delegates_allowed: false },
        actionLine: 'Действие: запретить доступ делегатам',
        changeLine: 'Доступ делегатов: сейчас — разрешён; предлагается — запрещён'
      },
      {
        action: 'grant_owner_auto',
        before: { owner_auto_allowed: false },
        after: { owner_auto_allowed: true },
        actionLine: 'Действие: включить Авто для чатов владельца',
        changeLine: 'Авто владельца: сейчас — выключено; предлагается — включено'
      },
      {
        action: 'revoke_owner_auto',
        before: { owner_auto_allowed: true },
        after: { owner_auto_allowed: false },
        actionLine: 'Действие: выключить Авто для чатов владельца',
        changeLine: 'Авто владельца: сейчас — включено; предлагается — выключено'
      },
      {
        action: 'grant_delegate_auto',
        before: { delegates_allowed: false, delegate_auto_allowed: false },
        after: {
          delegates_allowed: false,
          delegate_auto_allowed: true,
          effect: {
            owner_chats: 'linked',
            delegate_chats: 'blocked',
            owner_auto: 'disabled',
            delegate_auto: 'enabled',
            delegate_auto_without_delegate_access: true,
            paid_readiness: 'not_established'
          }
        },
        actionLine: 'Действие: включить Авто для делегатов',
        changeLine: 'Авто делегатов: сейчас — выключено; предлагается — включено',
        extra: 'Авто делегатов не даёт ручного доступа делегатам'
      },
      {
        action: 'revoke_delegate_auto',
        before: { delegates_allowed: true, delegate_auto_allowed: true },
        after: { delegates_allowed: true, delegate_auto_allowed: false },
        actionLine: 'Действие: выключить Авто для делегатов',
        changeLine: 'Авто делегатов: сейчас — включено; предлагается — выключено'
      }
    ];

    for (const item of cases) {
      const base = {
        action: item.action,
        linked: true,
        owner_chats: true,
        delegates_allowed: false,
        owner_auto_allowed: false,
        delegate_auto_allowed: false,
        affected: scope,
        paid_readiness: 'not_established'
      };
      const view = settingsChangeView({
        setting: 'go_native_pair',
        reason: 'изменить одно право пары',
        base_revision: 13,
        before: { ...base, ...item.before, ...privateFields },
        after: { ...base, ...item.after, ...privateFields }
      });
      const texts = view.lines.map((line) => line.text);
      expect(texts, item.action).toContain(item.actionLine);
      expect(texts, item.action).toContain(item.changeLine);
      if (item.extra) expect(texts, item.action).toContain(item.extra);
      expect(view.lines.find((line) => line.text === item.actionLine)?.mark).toBe('changed');
      expect(view.lines.find((line) => line.text === item.changeLine)?.mark).toBe('changed');
      expectNoPrivate(view);
    }
  });

  it('битые и отсутствующие поля не превращаются в выдуманные права и не показывают сырой JSON', () => {
    const view = settingsChangeView({
      setting: 'go_native_pair',
      reason: 'проверка',
      base_revision: 1,
      before: {
        linked: false,
        delegates_allowed: 'yes',
        machine_id: PRIVATE_MACHINE,
        affected: null,
        [PRIVATE_UNKNOWN]: PRIVATE_UNKNOWN
      },
      after: {
        action: 'grant_everything',
        linked: true,
        delegates_allowed: 'no',
        owner_chats: true,
        machine_name: '  workstation  ',
        profile: 'go-main',
        affected: { conversations: 'unchanged' },
        paid_readiness: 'mystery',
        nested: { token: PRIVATE_NESTED }
      }
    });
    const texts = view.lines.map((line) => line.text);
    expect(view.title).toBe('Связка профиля Go');
    expect(texts).toContain('Предлагаемое действие не распознано; показаны только сохранённые и предлагаемые права');
    expect(texts).toContain('Машина: workstation');
    expect(texts).toContain('Чаты владельца: сейчас — неизвестно; предлагается — доступ разрешён');
    expect(texts.join('\n')).toContain('В предложении не указан охват');
    expect(texts).toContain('Платная готовность: состояние не распознано');
    expect(view.lines.some((line) => line.mark === 'warning')).toBe(true);
    expect(texts.join('\n')).not.toContain('grant_everything');
    expect(texts.join('\n')).not.toContain('mystery');
    expect(texts.join('\n')).not.toContain('yes');
    expectNoPrivate(view);

    const empty = settingsChangeView({
      setting: 'go_native_pair',
      reason: 'пусто',
      base_revision: 0,
      before: null,
      after: null
    });
    expect(empty.lines.some((line) => line.mark === 'warning')).toBe(true);
    expect(empty.lines.map((line) => line.text).join('\n')).not.toContain('null');
  });
});

describe('settingsChangeView для go_permissions', () => {
  it('включение Авто показывает охват, очереди, одобрения, расписания и отдельные права профиля', () => {
    const view = settingsChangeView({
      setting: 'go_permissions',
      reason: 'включить управляемое Авто',
      base_revision: 4,
      before: permissionsBefore(),
      after: permissionsAfter()
    });
    expect(view.title).toBe('Права аккаунта Go');
    const texts = view.lines.map((line) => line.text);
    expect(texts).toContain('Аккаунт Go: go-main');
    expect(texts).toContain('Пара Go: именованная пара, без перевода прежнего входа');
    expect(texts).toContain('Авто: сейчас — выключено; предлагается — включено');
    expect(texts).toContain('Доступ делегатов: без изменений — запрещён');
    expect(texts).toContain('Неисполненные операции: всего 3 (Авто — 2, делегаты — 1)');
    expect(texts).toContain('Существующие неисполненные операции не отменяются');
    expect(texts).toContain('Разовые одобрения: ожидают 1, выдано 2');
    expect(texts).toContain(
      'Чаты и очереди: привязано 4, с неисполненными операциями 1; чаты и привязки не удаляются'
    );
    expect(texts).toContain(
      'Расписания и правила: расписаний 5 (включено 3), правил 6; они не переписываются'
    );
    expect(texts).toContain('Уже захваченная или выполняющаяся работа не останавливается');
    expect(texts).toContain('Права нативного профиля не меняются');
    expect(texts).toContain('Платная готовность не устанавливается: управляемые права её не подтверждают');
    expectNoPrivate(view);
  });

  it('происхождение пары не выдаёт себя за свежий замер', () => {
    const fresh = settingsChangeView({
      setting: 'go_permissions',
      reason: 'проверить происхождение',
      base_revision: 4,
      before: permissionsBefore({ lifecycle: { mode: 'named', origin: 'fresh' } }),
      after: permissionsAfter({ lifecycle: { mode: 'named', origin: 'fresh' } })
    });
    const freshTexts = fresh.lines.map((line) => line.text);
    expect(freshTexts).toContain('Пара Go: именованная пара, без перевода прежнего входа');
    expect(freshTexts.join('\n')).not.toContain('свежий замер');

    const converted = settingsChangeView({
      setting: 'go_permissions',
      reason: 'проверить происхождение',
      base_revision: 4,
      before: permissionsBefore({ lifecycle: { mode: 'named', origin: 'converted' } }),
      after: permissionsAfter({ lifecycle: { mode: 'named', origin: 'converted' } })
    });
    const convertedTexts = converted.lines.map((line) => line.text);
    expect(convertedTexts).toContain(
      'Пара Go: именованная пара, переведена с прежнего входа'
    );
    expect(convertedTexts.join('\n')).not.toContain('свежий замер');
  });

  it('отзыв делегатов показывает отмену неисполненных операций и отзыв разовых одобрений', () => {
    const before = permissionsBefore({
      auto_enabled: true,
      delegates_allowed: true,
      affected: {
        complete: true,
        unissued_operations: { auto: 1, delegate: 4, total: 5 },
        conversations: { bound: 2, with_unissued_operations: 2 },
        explicit_approvals: { pending: 1, granted: 2 },
        schedules: { total: 0, enabled: 0 },
        rules: { total: 0 },
        claimed_or_running: 'not_stopped'
      }
    });
    const after = {
      ...before,
      delegates_allowed: false,
      revision: 5,
      effect: permissionEffect({
        change: 'Доступ делегатов к управляемой паре go-main выключается',
        unissued_operations: 'Будут отменены неисполненные операции (делегатов): 4.',
        explicit_approvals: 'Будут отозваны разовые одобрения: 3.'
      })
    };
    const view = settingsChangeView({
      setting: 'go_permissions',
      reason: 'закрыть доступ делегатов',
      base_revision: 5,
      before,
      after
    });
    const texts = view.lines.map((line) => line.text);
    expect(texts).toContain('Авто: без изменений — включено');
    expect(texts).toContain('Доступ делегатов: сейчас — разрешён; предлагается — запрещён');
    expect(texts).toContain('Неисполненные операции: всего 5 (Авто — 1, делегаты — 4)');
    expect(texts).toContain('Неисполненные операции делегатов будут отменены: 4');
    expect(texts).toContain('Разовые одобрения: ожидают 1, выдано 2');
    expect(texts).toContain('Разовые одобрения будут отозваны: 3');
    expect(texts).not.toContain('Существующие неисполненные операции не отменяются');
    expect(view.lines.find((line) => line.text.includes('будут отменены'))?.mark).toBe('warning');
    expectNoPrivate(view);
  });

  it('нулевые счётчики остаются нулями, а отсутствующие — неизвестны', () => {
    const zeroBefore = permissionsBefore({
      affected: {
        complete: true,
        unissued_operations: { auto: 0, delegate: 0, total: 0 },
        conversations: { bound: 0, with_unissued_operations: 0 },
        explicit_approvals: { pending: 0, granted: 0 },
        schedules: { total: 0, enabled: 0 },
        rules: { total: 0 },
        claimed_or_running: 'not_stopped'
      }
    });
    const zero = settingsChangeView({
      setting: 'go_permissions',
      reason: 'включить Авто без охвата',
      base_revision: 2,
      before: zeroBefore,
      after: { ...zeroBefore, auto_enabled: true, revision: 3, effect: permissionEffect() }
    });
    const zeroTexts = zero.lines.map((line) => line.text);
    expect(zeroTexts).toContain('Неисполненные операции: всего 0 (Авто — 0, делегаты — 0)');
    expect(zeroTexts).toContain('Разовые одобрения: ожидают 0, выдано 0');
    expect(zeroTexts).toContain(
      'Чаты и очереди: привязано 0, с неисполненными операциями 0; чаты и привязки не удаляются'
    );
    expect(zeroTexts).toContain(
      'Расписания и правила: расписаний 0 (включено 0), правил 0; они не переписываются'
    );
    expect(zeroTexts.join('\n')).not.toContain('неизвестно');

    const missingBefore = permissionsBefore({
      affected: {
        complete: true,
        unissued_operations: { auto: '0', delegate: null },
        conversations: undefined,
        explicit_approvals: undefined,
        schedules: undefined,
        rules: undefined,
        claimed_or_running: undefined
      }
    });
    const missing = settingsChangeView({
      setting: 'go_permissions',
      reason: 'неполные счётчики',
      base_revision: 2,
      before: missingBefore,
      after: { ...missingBefore, auto_enabled: true, revision: 3, effect: permissionEffect() }
    });
    const missingTexts = missing.lines.map((line) => line.text);
    expect(missingTexts).toContain(
      'Неисполненные операции: всего неизвестно (Авто — неизвестно, делегаты — неизвестно)'
    );
    expect(missingTexts).toContain('Разовые одобрения: счётчики не указаны в предложении');
    expect(missingTexts).toContain('Чаты и очереди: счётчики не указаны в предложении');
    expect(missingTexts).toContain('Расписания и правила: счётчики не указаны в предложении');
    expect(missingTexts).toContain('Не указано, останавливается ли уже выполняющаяся работа');

    const incomplete = settingsChangeView({
      setting: 'go_permissions',
      reason: 'скрытый охват',
      base_revision: 2,
      before: permissionsBefore({
        affected: {
          complete: false,
          reason: 'hidden_or_incomplete_scope',
          incomplete: ['hidden_chat'],
          claimed_or_running: 'not_stopped'
        }
      }),
      after: permissionsAfter()
    });
    const incompleteTexts = incomplete.lines.map((line) => line.text);
    expect(incompleteTexts).toContain(
      'Охват неполный: часть чатов, правил или расписаний скрыта; точные счётчики не переданы'
    );
    expect(incompleteTexts.join('\n')).not.toContain('Неисполненные операции:');

    const noScope = settingsChangeView({
      setting: 'go_permissions',
      reason: 'нет охвата',
      base_revision: 2,
      before: permissionsBefore({ affected: undefined }),
      after: permissionsAfter({ affected: undefined })
    });
    expect(noScope.lines.map((line) => line.text)).toContain(
      'Охват не указан: в предложении нет данных о неисполненных операциях, чатах, расписаниях и правилах'
    );
  });

  it('неполный охват в любом направлении и по верхнему incomplete скрывает точные счётчики', () => {
    const hiddenWarning =
      'Охват неполный: часть чатов, правил или расписаний скрыта; точные счётчики не переданы';
    const genericWarning =
      'Охват неполный: полный охват не подтверждён; точные счётчики не переданы';

    const afterIncomplete = settingsChangeView({
      setting: 'go_permissions',
      reason: 'скрытый охват после',
      base_revision: 2,
      before: permissionsBefore(),
      after: permissionsAfter({
        affected: {
          complete: false,
          reason: 'hidden_or_incomplete_scope',
          incomplete: ['hidden_chat'],
          claimed_or_running: 'not_stopped'
        }
      })
    });
    const afterTexts = afterIncomplete.lines.map((line) => line.text);
    expect(afterTexts).toContain(hiddenWarning);
    expect(afterTexts.join('\n')).not.toContain('Неисполненные операции:');
    expect(afterTexts.join('\n')).not.toContain('Разовые одобрения:');

    const beforeTopIncomplete = settingsChangeView({
      setting: 'go_permissions',
      reason: 'верхний incomplete до',
      base_revision: 2,
      before: permissionsBefore({ incomplete: ['hidden_chat'] }),
      after: permissionsAfter()
    });
    const beforeTopTexts = beforeTopIncomplete.lines.map((line) => line.text);
    expect(beforeTopTexts).toContain(hiddenWarning);
    expect(beforeTopTexts.join('\n')).not.toContain('Неисполненные операции:');

    const budget = settingsChangeView({
      setting: 'go_permissions',
      reason: 'только предел ответа',
      base_revision: 2,
      before: permissionsBefore(),
      after: permissionsAfter({ incomplete: ['response_budget'] })
    });
    const budgetTexts = budget.lines.map((line) => line.text);
    expect(budgetTexts).toContain(genericWarning);
    expect(budgetTexts.join('\n')).not.toContain('часть чатов');
    expect(budgetTexts.join('\n')).not.toContain('Неисполненные операции:');

    const generic = settingsChangeView({
      setting: 'go_permissions',
      reason: 'общая неполнота без кодов',
      base_revision: 2,
      before: permissionsBefore({
        affected: {
          complete: false,
          reason: 'hidden_or_incomplete_scope',
          claimed_or_running: 'not_stopped'
        }
      }),
      after: permissionsAfter()
    });
    const genericTexts = generic.lines.map((line) => line.text);
    expect(genericTexts).toContain(genericWarning);
    expect(genericTexts.join('\n')).not.toContain('часть чатов');
    expect(genericTexts.join('\n')).not.toContain('Неисполненные операции:');
  });

  it('битые поля и вложенные секреты не выводятся в карточку', () => {
    const view = settingsChangeView({
      setting: 'go_permissions',
      reason: 'проверка',
      base_revision: 2,
      before: {
        ...permissionsBefore(),
        auto_enabled: 'true',
        delegates_allowed: 0,
        lifecycle: { mode: 'unknown-mode', origin: privateFields.private_nested },
        effective: { native_profile_rights: 'PRIVATE_NESTED_TOKEN', paid_readiness: PRIVATE_UNKNOWN },
        notice: PRIVATE_UNKNOWN,
        unknown_nested: { token: PRIVATE_NESTED }
      },
      after: {
        ...permissionsAfter(),
        auto_enabled: null,
        delegates_allowed: 'false',
        affected: { complete: 'yes', secret: PRIVATE_UNKNOWN }
      }
    });
    const texts = view.lines.map((line) => line.text);
    expect(view.title).toBe('Права аккаунта Go');
    expect(texts).toContain('Авто: сейчас — неизвестно; предлагается — неизвестно');
    expect(texts).toContain('Полнота охвата не указана в предложении');
    expect(view.lines.some((line) => line.mark === 'warning')).toBe(true);
    expect(texts.join('\n')).not.toContain('unknown-mode');
    expect(texts.join('\n')).not.toContain('true');
    expectNoPrivate(view);
  });
});

describe('settingsChangeView для go_registration', () => {
  function registrationBefore(extra: Record<string, unknown> = {}) {
    return {
      action: 'register',
      kind: 'fresh',
      registered: false,
      account: 'go-main',
      machine_name: 'workstation',
      status: 'ready',
      lifecycle: 'none',
      saved_polling_machine_id: null,
      blockers: [],
      next_steps: ['owner_confirm_registration', 'fresh_named_measurement_before_paid_use'],
      unknowns: ['paid_readiness_not_established'],
      affected: scope,
      effect: {
        registration: 'not_registered',
        transition_reading: 'not_published',
        limit_alarms: 'not_evaluated',
        auto: 'unchanged',
        delegates: 'unchanged',
        native_approval: 'unchanged',
        native_execution: 'unchanged',
        routes: 'unchanged',
        queued_work: 'unchanged',
        paid_readiness: 'not_established'
      },
      paid_readiness: 'not_established',
      ...privateFields,
      ...extra
    };
  }

  function registrationAfter(extra: Record<string, unknown> = {}) {
    const before = registrationBefore();
    return {
      ...before,
      registered: true,
      lifecycle: 'named',
      saved_polling_machine_id: PRIVATE_MACHINE,
      next_steps: ['fresh_named_measurement_before_paid_use'],
      effect: {
        ...before.effect,
        registration: 'registered_named_fresh_pair',
        transition_reading: 'published',
        limit_alarms: 'may_evaluate'
      },
      ...extra
    };
  }

  it('регистрация показывает машину опроса, жизненный цикл, эффект и неизменные границы', () => {
    const view = settingsChangeView({
      setting: 'go_registration',
      reason: 'зарегистрировать именованную пару',
      base_revision: 7,
      before: registrationBefore(),
      after: registrationAfter()
    });
    expect(view.title).toBe('Регистрация именованной пары Go');
    const texts = view.lines.map((line) => line.text);
    expect(texts).toContain('Аккаунт Go: go-main');
    expect(texts).toContain('Машина опроса: сейчас — не задана; предлагается — workstation');
    expect(texts).toContain(
      'Жизненный цикл пары: сейчас — не зарегистрирована; предлагается — именованная пара'
    );
    expect(texts).toContain('Состояние данных замера: готова');
    expect(texts).toContain('Блокировок нет');
    expect(texts).toContain(
      'Эффект регистрации: сейчас — не зарегистрирована; предлагается — зарегистрирована новая именованная пара'
    );
    expect(texts).toContain('Переходный снимок: сейчас — не опубликован; предлагается — опубликован');
    expect(texts).toContain(
      'Будильники лимитов: сейчас — не проверяются; предлагается — могут проверяться'
    );
    expect(texts).toContain(
      'Не меняются: Авто, делегаты, нативная привязка, нативный запуск, маршруты, очередь'
    );
    expect(texts).toContain(
      'Охват: чаты — без изменений; маршруты — без изменений; очередь — без изменений; расписания — без изменений'
    );
    expect(texts).toContain('Платная готовность не установлена: до платных ходов нужен свежий именованный замер');
    expectNoPrivate(view);
  });

  it('недостающие поля машины, эффекта и охвата названы предупреждениями', () => {
    const view = settingsChangeView({
      setting: 'go_registration',
      reason: 'неполные данные',
      base_revision: 7,
      before: {
        machine_id: PRIVATE_MACHINE,
        machine_name: 'workstation',
        lifecycle: 'legacy',
        saved_polling_machine_id: privateFields.machine_id,
        blockers: ['private-blocker-code'],
        affected: { conversations: 'unchanged' },
        status: 'mystery',
        secret_nested: PRIVATE_NESTED
      },
      after: {
        registered: true,
        lifecycle: 'named',
        saved_polling_machine_id: PRIVATE_MACHINE,
        effect: { registration: 'unexpected' }
      }
    });
    const texts = view.lines.map((line) => line.text);
    expect(texts).toContain('Жизненный цикл пары: сейчас — прежний вход Go; предлагается — именованная пара');
    expect(texts).toContain('Состояние данных замера: не распознано');
    expect(texts).toContain('Блокировки: 1');
    expect(texts).toContain('В предложении не указан охват: маршруты, очередь, расписания');
    expect(texts).toContain('Платная готовность: неизвестно');
    expect(texts.join('\n')).not.toContain('private-blocker-code');
    expect(texts.join('\n')).not.toContain('unexpected');
    expect(view.lines.some((line) => line.mark === 'warning')).toBe(true);
    expectNoPrivate(view);
  });
});

describe('settingsChangeView для go_legacy_conversion', () => {
  it('перевод показывает области, чаты, правила, расписания, перенос запретов и границы', () => {
    const view = settingsChangeView({
      setting: 'go_legacy_conversion',
      reason: 'перевести прежний вход в именованную пару',
      base_revision: 9,
      before: legacyConversionBefore(),
      after: legacyConversionAfter()
    });
    expect(view.title).toBe('Перевод прежнего входа Go');
    const texts = view.lines.map((line) => line.text);
    expect(texts).toContain('Аккаунт Go: go-main');
    expect(texts).toContain('Машина опроса: сейчас — не задана; предлагается — workstation');
    expect(texts).toContain(
      'Жизненный цикл пары: сейчас — прежний вход Go; предлагается — именованная пара'
    );
    expect(texts).toContain('Прежние области учёта: 1');
    expect(texts).toContain('Прежняя область: workstation · OpenCode');
    expect(texts).toContain('Затронутые чаты: 1');
    expect(texts).toContain('Чат: workstation · OpenCode');
    expect(texts).toContain('Затронутые правила: 1');
    expect(texts).toContain(
      'Правило: workstation · OpenCode · группа по префиксу opencode-go → пара (подписка opencode, аккаунт go-main)'
    );
    expect(texts).toContain(
      'Затронутые расписания: всего 2; включённых — 1; будут приостановлены — 1'
    );
    expect(view.lines.find((line) => line.text.startsWith('Затронутые расписания'))?.mark).toBe(
      'warning'
    );
    expect(texts).toContain('Незавершённая работа: не обнаружена');
    expect(texts).toContain('Перенос бесплатных запретов: 1');
    expect(texts).toContain('Перевод пары: сейчас — не переведена; предлагается — переведена в именованную пару');
    expect(texts).toContain('Переходный снимок: сейчас — не опубликован; предлагается — опубликован');
    expect(texts).toContain(
      'Будильники лимитов: сейчас — не проверяются; предлагается — могут проверяться'
    );
    expect(texts).toContain(
      'Не выполняется: восстановление, прекращение старого опроса, запуск замеров, нативная привязка, Авто и доступ делегатов, подтверждение непрерывности подписки'
    );
    expect(texts).toContain(
      'Сохранение: чаты — без изменений; маршруты — без изменений; очередь — без изменений'
    );
    expect(texts).toContain(
      'Права доступа: Авто владельца — без изменений; доступ делегатов — без изменений; Авто делегатов — без изменений; нативная привязка — без изменений; нативный запуск — без изменений'
    );
    expect(texts).toContain('Платная готовность не устанавливается: до платных ходов нужен свежий именованный замер');
    expectNoPrivate(view);
  });

  it('неполный охват в любом направлении не подменяется полными списками', () => {
    const incompleteCounts = {
      complete: false,
      chats_count: 1,
      rules_count: 0,
      schedules_count: 2,
      enabled_schedules_count: 1
    };
    const warning =
      'Охват неполный: полный состав чатов, правил и расписаний скрыт или не передан; ниже только видимые счётчики';
    const counts =
      'Видимая часть охвата: чаты — 1, правила — 0, расписания — 2 (включено 1)';

    const beforeIncomplete = settingsChangeView({
      setting: 'go_legacy_conversion',
      reason: 'неполный охват до',
      base_revision: 2,
      before: legacyConversionBefore({ affected: incompleteCounts }),
      after: legacyConversionAfter()
    });
    const beforeTexts = beforeIncomplete.lines.map((line) => line.text);
    expect(beforeTexts).toContain(warning);
    expect(beforeTexts).toContain(counts);
    expect(beforeTexts.join('\n')).not.toContain('Затронутые чаты:');
    expect(beforeTexts.join('\n')).not.toContain('Затронутые правила:');
    expect(beforeTexts.join('\n')).not.toContain('Затронутые расписания:');

    const afterIncomplete = settingsChangeView({
      setting: 'go_legacy_conversion',
      reason: 'неполный охват после',
      base_revision: 2,
      before: legacyConversionBefore(),
      after: legacyConversionAfter({ affected: incompleteCounts })
    });
    const afterTexts = afterIncomplete.lines.map((line) => line.text);
    expect(afterTexts).toContain(warning);
    expect(afterTexts).toContain(counts);
    expect(afterTexts.join('\n')).not.toContain('Затронутые чаты:');
    expect(afterTexts.join('\n')).not.toContain('Затронутые правила:');
    expect(afterTexts.join('\n')).not.toContain('Затронутые расписания:');

    const topIncomplete = settingsChangeView({
      setting: 'go_legacy_conversion',
      reason: 'верхний incomplete',
      base_revision: 2,
      before: legacyConversionBefore(),
      after: legacyConversionAfter({ incomplete: ['response_budget'] })
    });
    const topTexts = topIncomplete.lines.map((line) => line.text);
    expect(topTexts).toContain(warning);
    expect(topTexts.join('\n')).not.toContain('Затронутые чаты:');
  });

  it('неполный и отсутствующий охват честно показывает видимые счётчики и пробелы', () => {
    const incompleteBefore = legacyConversionBefore({
      affected: {
        complete: false,
        chats_count: 1,
        rules_count: 0,
        schedules_count: 2,
        enabled_schedules_count: 1
      },
      legacy_scopes: undefined,
      pending_work: 'unknown',
      carry_over: undefined
    });
    const incomplete = settingsChangeView({
      setting: 'go_legacy_conversion',
      reason: 'неполный охват',
      base_revision: 2,
      before: incompleteBefore,
      after: { ...legacyConversionAfter(), affected: incompleteBefore.affected, legacy_scopes: undefined, pending_work: 'unknown', carry_over: undefined }
    });
    const incompleteTexts = incomplete.lines.map((line) => line.text);
    expect(incompleteTexts).toContain(
      'Охват неполный: полный состав чатов, правил и расписаний скрыт или не передан; ниже только видимые счётчики'
    );
    expect(incompleteTexts).toContain(
      'Видимая часть охвата: чаты — 1, правила — 0, расписания — 2 (включено 1)'
    );
    expect(incompleteTexts).toContain('Прежние области учёта не указаны в предложении');
    expect(incompleteTexts).toContain('Незавершённая работа: неизвестно');
    expect(incompleteTexts).toContain('Перенос бесплатных запретов не указан в предложении');
    expect(incompleteTexts.join('\n')).not.toContain('Затронутые чаты:');

    const malformed = settingsChangeView({
      setting: 'go_legacy_conversion',
      reason: 'битые поля',
      base_revision: 2,
      before: legacyConversionBefore({
        affected: {
          complete: true,
          chats: ['not-an-object', { machine_name: 'workstation', harness: 'pi', conversation_id: PRIVATE_CHAT }],
          rules: [{ machine_id: PRIVATE_MACHINE, provider_group: PRIVATE_UNKNOWN }],
          schedules: [{ schedule_id: PRIVATE_SCHEDULE, enabled: 'yes', will_suspend: 1 }]
        }
      }),
      after: legacyConversionAfter({
        affected: {
          complete: true,
          chats: ['not-an-object'],
          rules: [{ machine_id: PRIVATE_MACHINE }],
          schedules: [{ schedule_id: PRIVATE_SCHEDULE, enabled: 'yes', will_suspend: 1 }]
        },
        not_performed: ['unknown-action', PRIVATE_UNKNOWN],
        unchanged: { conversations: 'yes', routes: true, queued_work: true, authorizations: null },
        carry_over: { free_blocks: { total: '1' } }
      })
    });
    const malformedTexts = malformed.lines.map((line) => line.text);
    expect(malformedTexts).toContain('Один из затронутых чатов не распознан');
    expect(malformedTexts).toContain(
      'Затронутые расписания: всего 1; включённых — неизвестно; будут приостановлены — неизвестно'
    );
    expect(malformedTexts).toContain('В списке невыполняемых действий есть нераспознанные пункты');
    expect(malformedTexts).toContain('Изменение прав доступа не указано в предложении');
    expect(malformedTexts).toContain('Перенос бесплатных запретов не указан в предложении');
    expect(malformedTexts.join('\n')).not.toContain('not-an-object');
    expect(malformedTexts.join('\n')).not.toContain('yes');
    expectNoPrivate(malformed);
  });
});

describe('исходы карточки Go', () => {
  it('устаревший исход говорит о свежих данных и никогда не выглядит применённым', () => {
    const stale = settingsOutcome('setting_changed');
    expect(stale).toMatchObject({ word: 'настройка изменилась', tone: 'warning' });
    expect(stale.detail).toContain('свежие данные');
    expect(stale.detail).toContain('заново');

    const expired = settingsOutcome('expired');
    expect(expired.word).toBe('истекло');
    expect(expired.detail).toContain('свежие данные');

    for (const reason of [
      'declined',
      'setting_changed',
      'expired',
      'invalid_value',
      'invalid_payload',
      'job_failed',
      'conversation_trashed',
      'not_applied',
      'something_new',
      undefined
    ]) {
      expect(settingsOutcome(reason).tone, String(reason)).not.toBe('done');
      expect(settingsOutcome(reason).word, String(reason)).not.toBe('применено');
    }
    expect(settingsOutcome('allowed')).toMatchObject({ word: 'применено', tone: 'done' });
    expect(settingsOutcome('applied')).toMatchObject({ word: 'применено', tone: 'done' });
  });

  function mountCard(request: RequestItem) {
    const target = document.createElement('div');
    document.body.appendChild(target);
    const instance = mount(SettingsChangeCard, {
      target,
      props: { request, onDecision: async () => undefined }
    });
    flushSync();
    return { target, instance };
  }

  afterEach(() => {
    document.body.textContent = '';
  });

  it('карточка в терминальном состоянии показывает подробность устаревшего исхода и гасит кнопки', () => {
    const { target, instance } = mountCard({
      id: 'req-stale',
      conversationId: 'conv-1',
      kind: 'settings_change',
      state: 'closed',
      closedReason: 'setting_changed',
      payload: {
        setting: 'go_legacy_conversion',
        reason: 'перевести прежний вход',
        base_revision: 9,
        before: legacyConversionBefore(),
        after: legacyConversionAfter()
      }
    });
    const card = target.querySelector<HTMLElement>('[data-settings-change]')!;
    expect(card.dataset.setting).toBe('go_legacy_conversion');
    expect(card.textContent).toContain('Перевод прежнего входа Go');
    expect(card.textContent).toContain('настройка изменилась');
    const detail = card.querySelector<HTMLElement>('[data-outcome-detail]')!;
    expect(detail.textContent).toContain('свежие данные');
    expect(card.querySelector<HTMLButtonElement>('[data-action="allow"]')!.disabled).toBe(true);
    expect(card.querySelector<HTMLButtonElement>('[data-action="deny"]')!.disabled).toBe(true);
    expect(card.querySelectorAll('[data-settings-change]')).toHaveLength(0);
    void unmount(instance);
  });

  it('успешная карточка показывает применённый исход и остаётся одной', () => {
    const { target, instance } = mountCard({
      id: 'req-done',
      conversationId: 'conv-1',
      kind: 'settings_change',
      state: 'applied',
      closedReason: 'allowed',
      payload: {
        setting: 'go_native_pair',
        reason: 'подтвердить пару',
        base_revision: 12,
        before: pairBefore(),
        after: pairAfter()
      }
    });
    const card = target.querySelector<HTMLElement>('[data-settings-change]')!;
    expect(card.dataset.setting).toBe('go_native_pair');
    expect(card.querySelector('[data-outcome]')!.textContent).toBe('применено');
    expect(card.querySelector('[data-outcome-detail]')).toBeNull();
    expect(card.querySelector<HTMLButtonElement>('[data-action="allow"]')!.disabled).toBe(true);
    expect(card.textContent).toContain('Связка профиля Go');
    void unmount(instance);
  });
});
