import type { components } from '../../src/lib/api/generated/openapi.js';

type View = components['schemas']['LimitSourcesView'];
type Pair = components['schemas']['LimitSourcePairView'];
type Consumer = components['schemas']['LimitSourceConsumerView'];
type Rule = components['schemas']['LimitSourceRuleView'];
type Target = components['schemas']['LimitSourceTargetView'];
type Action = components['schemas']['LimitSourceAction'];
type Key = components['schemas']['LimitSourceKeyView'];
type Preview = components['schemas']['LimitSourcesPreviewView'];
type KeyState = components['schemas']['LimitSourcesKeyStateView'];
type Resolution = components['schemas']['LimitResolutionView'];
type Group = components['schemas']['ProviderGroupView'];
type Impact = components['schemas']['LimitWaitingImpactView'];

export class FakeLimitSourceError extends Error {
  constructor(
    readonly status: number,
    readonly code: string,
    message: string,
    readonly details?: Record<string, unknown>
  ) {
    super(message);
    this.name = 'FakeLimitSourceError';
  }
}

export interface FakeLimitSourceWait {
  keyId: string;
  conversationId: string;
  title: string;
  model: string;
  queuedInputs: number;
  wakesCancelled: number;
  waitingLine: string;
  waiting: boolean;
  reserve: boolean;
}

export interface LimitSourceHooks {
  waitsFor(keyId: string): FakeLimitSourceWait[];
  onApplied(keyId: string, action: Action): void;
}

export const FAKE_LIMIT_SOURCE_MACHINES = {
  workstation: '00000000-0000-4000-8000-000000000101',
  laptop: '00000000-0000-4000-8000-000000000102',
  studio: '00000000-0000-4000-8000-000000000103',
  openpc: '00000000-0000-4000-8000-000000000104'
} as const;

const MACHINES = [
  { id: FAKE_LIMIT_SOURCE_MACHINES.workstation, name: 'workstation' },
  { id: FAKE_LIMIT_SOURCE_MACHINES.laptop, name: 'laptop' },
  { id: FAKE_LIMIT_SOURCE_MACHINES.studio, name: 'studio' },
  { id: FAKE_LIMIT_SOURCE_MACHINES.openpc, name: 'openpc' }
] as const;

const SUBSCRIPTIONS: Record<string, { label: string; short: string; order: number }> = {
  claude: { label: 'Claude Max', short: 'Claude', order: 0 },
  codex: { label: 'ChatGPT', short: 'Codex', order: 1 },
  opencode: { label: 'OpenCode Go', short: 'OpenCode', order: 2 },
  kimi: { label: 'Kimi', short: 'Kimi', order: 3 }
};

const OWNER_NOTICE =
  'Настройка описывает расход уже подключённого источника и не меняет способ оплаты, входа, модель, соединение, ключи, аккаунты CLI или числовые пороги. Она не разрешает запуск платной модели и не гарантирует остановку идущего запроса или остаток при параллельной работе.';

function groupId(group: Group): string {
  return group.kind === 'native' ? 'native' : `prefix:${group.prefix}`;
}

export function limitSourceKeyId(key: Pick<Key, 'machine_id' | 'harness' | 'group'>): string {
  return `${key.machine_id}|${key.harness}|${groupId(key.group)}`;
}

function keyId(key: Pick<Key, 'machine_id' | 'harness' | 'group'>): string {
  return limitSourceKeyId(key);
}

function hashHex(value: string): string {
  const seeds = [0x811c9dc5, 0x9e3779b9, 0x85ebca6b, 0xc2b2ae35];
  return seeds.map((seed, index) => {
    let h = seed >>> 0;
    for (let i = 0; i < value.length; i += 1) {
      h ^= value.charCodeAt(i) + index * 31;
      h = Math.imul(h, 0x01000193) >>> 0;
      h = (h << 7) | (h >>> 25);
    }
    return (h >>> 0).toString(16).padStart(8, '0');
  }).join('');
}

function providerOf(harness: string): string | null {
  if (harness === 'claude_code' || harness === 'claude') return 'claude';
  if (harness === 'codex' || harness === 'synthetic-codex') return 'codex';
  if (harness === 'opencode' || harness === 'synthetic-opencode') return 'opencode';
  if (harness === 'pi' || harness === 'synthetic-pi') return 'pi';
  return null;
}

function nativeDirect(harness: string, group: Group): string | null {
  const provider = providerOf(harness);
  if (!provider) return null;
  if (provider === 'claude' && group.kind === 'native') return 'claude';
  if (provider === 'codex' && group.kind === 'native') return 'codex';
  if (provider === 'opencode' && group.kind === 'prefix' && group.prefix === 'opencode-go') return 'opencode';
  if (provider === 'pi' && group.kind === 'prefix' && group.prefix === 'kimi-coding') return 'kimi';
  return null;
}

interface SourceSpec {
  subscription: string;
  account: string;
  machines: string[];
  readings: 'observed' | 'missing';
}

interface ConsumerSpec {
  machine_id: string;
  harness: string;
  group: Group;
  physicalProvider: string;
  physicalAccount: string;
  models: string[];
  conflict?: { code: components['schemas']['LimitConflictCode']; text: string; accounts?: string[] };
}

const SOURCE_SPECS: SourceSpec[] = [
  { subscription: 'claude', account: 'owner', machines: [FAKE_LIMIT_SOURCE_MACHINES.workstation], readings: 'observed' },
  { subscription: 'codex', account: 'work', machines: [FAKE_LIMIT_SOURCE_MACHINES.workstation, FAKE_LIMIT_SOURCE_MACHINES.studio], readings: 'observed' },
  { subscription: 'opencode', account: 'work', machines: [FAKE_LIMIT_SOURCE_MACHINES.workstation], readings: 'observed' },
  { subscription: 'opencode', account: 'personal', machines: [FAKE_LIMIT_SOURCE_MACHINES.openpc], readings: 'missing' },
  { subscription: 'kimi', account: 'work', machines: [FAKE_LIMIT_SOURCE_MACHINES.workstation], readings: 'observed' }
];

const CONSUMER_SPECS: ConsumerSpec[] = [
  {
    machine_id: FAKE_LIMIT_SOURCE_MACHINES.workstation,
    harness: 'claude_code',
    group: { kind: 'native' },
    physicalProvider: 'claude',
    physicalAccount: 'owner',
    models: ['opus']
  },
  {
    machine_id: FAKE_LIMIT_SOURCE_MACHINES.workstation,
    harness: 'codex',
    group: { kind: 'native' },
    physicalProvider: 'codex',
    physicalAccount: 'work',
    models: ['gpt-6.1-sol']
  },
  {
    machine_id: FAKE_LIMIT_SOURCE_MACHINES.workstation,
    harness: 'pi',
    group: { kind: 'prefix', prefix: 'openai-codex' },
    physicalProvider: 'pi',
    physicalAccount: 'work',
    models: ['openai-codex/gpt-6.1-sol']
  },
  {
    machine_id: FAKE_LIMIT_SOURCE_MACHINES.workstation,
    harness: 'pi',
    group: { kind: 'prefix', prefix: 'openai' },
    physicalProvider: 'pi',
    physicalAccount: 'work',
    models: ['openai/gpt-6.1-sol']
  },
  {
    machine_id: FAKE_LIMIT_SOURCE_MACHINES.workstation,
    harness: 'pi',
    group: { kind: 'prefix', prefix: 'kimi-coding' },
    physicalProvider: 'pi',
    physicalAccount: 'work',
    models: ['kimi-coding/k3']
  },
  {
    machine_id: FAKE_LIMIT_SOURCE_MACHINES.workstation,
    harness: 'pi',
    group: { kind: 'prefix', prefix: 'opencode-go' },
    physicalProvider: 'pi',
    physicalAccount: 'work',
    models: ['opencode-go/glm']
  },
  {
    machine_id: FAKE_LIMIT_SOURCE_MACHINES.workstation,
    harness: 'opencode',
    group: { kind: 'prefix', prefix: 'opencode-go' },
    physicalProvider: 'opencode',
    physicalAccount: 'work',
    models: ['opencode-go/glm']
  },
  {
    machine_id: FAKE_LIMIT_SOURCE_MACHINES.workstation,
    harness: 'opencode',
    group: { kind: 'prefix', prefix: 'anthropic' },
    physicalProvider: 'opencode',
    physicalAccount: 'work',
    models: ['anthropic/claude-opus']
  },
  {
    machine_id: FAKE_LIMIT_SOURCE_MACHINES.workstation,
    harness: 'opencode',
    group: { kind: 'prefix', prefix: 'opencode' },
    physicalProvider: 'opencode',
    physicalAccount: 'work',
    models: ['opencode/glm']
  },
  {
    machine_id: FAKE_LIMIT_SOURCE_MACHINES.laptop,
    harness: 'pi',
    group: { kind: 'prefix', prefix: 'openai-codex' },
    physicalProvider: 'pi',
    physicalAccount: 'work',
    models: ['openai-codex/gpt-6.1-sol']
  },
  {
    machine_id: FAKE_LIMIT_SOURCE_MACHINES.laptop,
    harness: 'pi',
    group: { kind: 'prefix', prefix: 'opencode-go' },
    physicalProvider: 'pi',
    physicalAccount: 'work',
    models: ['opencode-go/glm']
  },
  {
    machine_id: FAKE_LIMIT_SOURCE_MACHINES.studio,
    harness: 'codex',
    group: { kind: 'native' },
    physicalProvider: 'codex',
    physicalAccount: 'work',
    models: ['gpt-6.1-sol']
  },
  {
    machine_id: FAKE_LIMIT_SOURCE_MACHINES.studio,
    harness: 'pi',
    group: { kind: 'prefix', prefix: 'openai-codex' },
    physicalProvider: 'pi',
    physicalAccount: 'owner',
    models: ['openai-codex/gpt-6.1-sol'],
    conflict: {
      code: 'local_source_label_mismatch',
      text: 'Локальный источник сообщает другую метку (work); авто правило выбрало бы owner; нужна явная привязка',
      accounts: ['work']
    }
  },
  {
    machine_id: FAKE_LIMIT_SOURCE_MACHINES.openpc,
    harness: 'opencode',
    group: { kind: 'prefix', prefix: 'opencode-go' },
    physicalProvider: 'opencode',
    physicalAccount: 'personal',
    models: ['opencode-go/glm']
  }
];

interface Override {
  key: Key;
  target: Target;
  revision: number;
}

export interface PutResult {
  view: View;
  applied: boolean;
  keyId: string;
  action: Action;
}

export class FakeLimitSources {
  revision = 0;
  readonly overrides = new Map<string, Override>();
  readonly putKeys = new Map<string, { hash: string; view: View }>();
  readonly calls: { kind: 'get' | 'preview' | 'put'; key?: string; body?: unknown }[] = [];
  saveApplied = 0;

  constructor(private hooks: LimitSourceHooks) {
    const anthropicKey: Key = {
      machine_id: FAKE_LIMIT_SOURCE_MACHINES.workstation,
      harness: 'opencode',
      group: { kind: 'prefix', prefix: 'anthropic' }
    };
    const orphanKey: Key = {
      machine_id: FAKE_LIMIT_SOURCE_MACHINES.workstation,
      harness: 'pi',
      group: { kind: 'prefix', prefix: 'legacy-provider' }
    };
    this.overrides.set(keyId(anthropicKey), {
      key: anthropicKey,
      target: this.pairTarget('opencode', 'old'),
      revision: 5
    });
    this.overrides.set(keyId(orphanKey), {
      key: orphanKey,
      target: this.pairTarget('kimi', 'work'),
      revision: 4
    });
  }

  private pairTarget(subscription: string, account: string): Target {
    const item = SUBSCRIPTIONS[subscription];
    return {
      kind: 'pair',
      subscription,
      subscription_label: item?.label ?? subscription,
      short_label: item?.short ?? subscription,
      account
    };
  }

  private targetOf(action: Action): Target {
    if (action.kind === 'outside') return { kind: 'outside' };
    if (action.kind === 'pair') return this.pairTarget(action.subscription, action.account);
    throw new Error('auto action has no target');
  }

  private sourceByPair(subscription: string, account: string): SourceSpec | undefined {
    return SOURCE_SPECS.find((item) => item.subscription === subscription && item.account === account);
  }

  private specByKey(key: Key): ConsumerSpec | undefined {
    const id = keyId(key);
    return CONSUMER_SPECS.find((spec) => keyId({ machine_id: spec.machine_id, harness: spec.harness, group: spec.group }) === id);
  }

  private determineResolution(spec: ConsumerSpec, model: string, override: Override | undefined, readingsOverrides: Map<string, 'observed' | 'missing'>): Resolution {
    if (override) {
      if (override.target.kind === 'outside') {
        return {
          kind: 'outside',
          origin: { kind: 'manual', revision: override.revision },
          evidence: 'confirmed',
          summary: `Вне подписки (вручную, ревизия ${override.revision})`
        };
      }
      const pair = override.target;
      const source = this.sourceByPair(pair.subscription, pair.account);
      if (!source) {
        const text = `Выбранная пара ${pair.subscription_label}@${pair.account} больше не предлагается машинами владельца`;
        return {
          kind: 'conflict',
          reason: {
            code: 'manual_target_unavailable',
            text,
            target: pair
          },
          evidence: 'confirmed',
          summary: `Конфликт привязки: ${text}`
        };
      }
      const readings = readingsOverrides.get(`${pair.subscription}@${pair.account}`) ?? source.readings;
      let summary = `Расход подписки: ${pair.subscription_label}@${pair.account} (вручную, ревизия ${override.revision})`;
      if (readings === 'missing') summary += '; показаний пока нет';
      return {
        kind: 'subscription',
        subscription: pair.subscription,
        subscription_label: pair.subscription_label,
        account: pair.account,
        origin: { kind: 'manual', revision: override.revision },
        readings,
        evidence: 'confirmed',
        summary
      };
    }
    if (spec.conflict) {
      return {
        kind: 'conflict',
        reason: {
          code: spec.conflict.code,
          text: spec.conflict.text,
          ...(spec.conflict.accounts ? { accounts: spec.conflict.accounts } : {})
        },
        evidence: 'confirmed',
        summary: `Конфликт привязки: ${spec.conflict.text}`
      };
    }
    const provider = providerOf(spec.harness);
    const auto = this.autoSubscription(provider, model);
    if (auto.kind === 'outside') {
      return {
        kind: 'outside',
        origin: { kind: 'auto' },
        evidence: 'confirmed',
        summary: 'Вне подписки (авто)'
      };
    }
    if (auto.kind === 'legacy') {
      return {
        kind: 'legacy',
        reason: { code: 'legacy_model_id', text: 'Идентификатор модели без провайдера не доказывает подписку или освобождение' },
        summary: 'Неопределённость: Идентификатор модели без провайдера не доказывает подписку или освобождение'
      };
    }
    const label = SUBSCRIPTIONS[auto.subscription]?.label ?? auto.subscription;
    const source = this.sourceByPair(auto.subscription, spec.physicalAccount);
    const readings = readingsOverrides.get(`${auto.subscription}@${spec.physicalAccount}`) ?? source?.readings ?? 'missing';
    let summary = `Расход подписки: ${label}@${spec.physicalAccount} (авто)`;
    if (readings === 'missing') summary += '; показаний пока нет';
    return {
      kind: 'subscription',
      subscription: auto.subscription,
      subscription_label: label,
      account: spec.physicalAccount,
      origin: { kind: 'auto' },
      readings,
      evidence: 'confirmed',
      summary
    };
  }

  private autoSubscription(provider: string | null, model: string): { kind: 'subscription'; subscription: string } | { kind: 'outside' } | { kind: 'legacy' } {
    if (provider === 'claude') return { kind: 'subscription', subscription: 'claude' };
    if (provider === 'codex') return { kind: 'subscription', subscription: 'codex' };
    const prefix = model.includes('/') ? model.slice(0, model.indexOf('/')) : '';
    if (provider === 'opencode') {
      if (prefix === 'opencode-go') return { kind: 'subscription', subscription: 'opencode' };
      return prefix ? { kind: 'outside' } : { kind: 'legacy' };
    }
    if (provider === 'pi') {
      if (prefix === 'kimi-coding') return { kind: 'subscription', subscription: 'kimi' };
      if (prefix === 'openai-codex') return { kind: 'subscription', subscription: 'codex' };
      if (prefix === 'opencode-go') return { kind: 'subscription', subscription: 'opencode' };
      return prefix ? { kind: 'outside' } : { kind: 'legacy' };
    }
    return { kind: 'legacy' };
  }

  private optionsFor(spec: ConsumerSpec): Target[] {
    const offered = SOURCE_SPECS
      .map((source) => this.pairTarget(source.subscription, source.account))
      .sort((a, b) => {
        if (a.kind !== 'pair' || b.kind !== 'pair') return 0;
        return (SUBSCRIPTIONS[a.subscription]?.order ?? 99) - (SUBSCRIPTIONS[b.subscription]?.order ?? 99)
          || a.subscription.localeCompare(b.subscription)
          || a.account.localeCompare(b.account);
      });
    const direct = nativeDirect(spec.harness, spec.group);
    if (direct) {
      return offered.filter((option) =>
        option.kind === 'pair' && option.subscription === direct && option.account === spec.physicalAccount
      );
    }
    return [...offered, { kind: 'outside' }];
  }

  private consumersFor(overrides: Map<string, Override>, readingsOverrides: Map<string, 'observed' | 'missing'> = new Map()): Consumer[] {
    return CONSUMER_SPECS.map((spec) => {
      const key: Key = { machine_id: spec.machine_id, harness: spec.harness, group: spec.group };
      const override = overrides.get(keyId(key));
      const machine = MACHINES.find((item) => item.id === spec.machine_id);
      const options = this.optionsFor(spec);
      return {
        machine_id: spec.machine_id,
        machine_name: machine?.name ?? spec.machine_id,
        harness: spec.harness,
        group: spec.group,
        physical: { provider: spec.physicalProvider, account: spec.physicalAccount },
        models: spec.models.map((model) => ({
          model,
          resolution: this.determineResolution(spec, model, override, readingsOverrides)
        })),
        options,
        allows_outside: options.some((option) => option.kind === 'outside'),
        rule_revision: override?.revision ?? null
      };
    }).sort((a, b) =>
      a.machine_name.localeCompare(b.machine_name, 'ru') ||
      a.machine_id.localeCompare(b.machine_id) ||
      a.harness.localeCompare(b.harness)
    );
  }

  private rulesFor(overrides: Map<string, Override>): Rule[] {
    const rules: Rule[] = [];
    for (const override of overrides.values()) {
      const spec = this.specByKey(override.key);
      const machine = MACHINES.find((item) => item.id === override.key.machine_id);
      let availability: Rule['availability'] = 'available';
      if (!spec) availability = 'orphaned_key';
      else {
        const direct = nativeDirect(override.key.harness, override.key.group);
        if (direct) {
          const own = override.target.kind === 'pair'
            && override.target.subscription === direct
            && override.target.account === spec.physicalAccount;
          if (!own) availability = 'invalid_native_target';
          else if (!this.sourceByPair(override.target.kind === 'pair' ? override.target.subscription : '', override.target.kind === 'pair' ? override.target.account : '')) {
            availability = 'orphaned_target';
          }
        } else if (override.target.kind === 'pair' && !this.sourceByPair(override.target.subscription, override.target.account)) {
          availability = 'orphaned_target';
        }
      }
      const summary = availability === 'orphaned_key'
        ? 'Ключ больше нет в каталоге машины: правило сохранено и может быть сброшено'
        : availability === 'orphaned_target'
          ? 'Цель правила больше не предлагается: правило сохранено и может быть сброшено'
          : availability === 'invalid_native_target'
            ? 'Правило пытается отвязать или перенаправить нативный источник; сбросьте его'
            : override.target.kind === 'pair'
              ? `Ручная привязка ведёт на ${override.target.subscription_label}@${override.target.account} (ревизия ${override.revision})`
              : `Ручная привязка выводит вне подписки (ревизия ${override.revision})`;
      rules.push({
        machine_id: override.key.machine_id,
        machine_name: machine?.name ?? null,
        harness: override.key.harness,
        group: override.key.group,
        target: override.target,
        revision: override.revision,
        availability,
        orphaned: availability !== 'available',
        reset_allowed: true,
        summary
      });
    }
    return rules.sort((a, b) =>
      (a.machine_name ?? '').localeCompare(b.machine_name ?? '', 'ru') ||
      a.machine_id.localeCompare(b.machine_id) ||
      a.harness.localeCompare(b.harness)
    );
  }

  private sourcesFor(readingsOverrides: Map<string, 'observed' | 'missing'> = new Map()): Pair[] {
    return SOURCE_SPECS.map((source) => {
      const label = SUBSCRIPTIONS[source.subscription]?.label ?? source.subscription;
      const short = SUBSCRIPTIONS[source.subscription]?.short ?? source.subscription;
      const readings = readingsOverrides.get(`${source.subscription}@${source.account}`) ?? source.readings;
      return {
        subscription: source.subscription,
        subscription_label: label,
        short_label: short,
        account: source.account,
        machines: source.machines.map((id) => ({
          id,
          name: MACHINES.find((machine) => machine.id === id)?.name ?? id
        })),
        readings,
        summary: readings === 'observed'
          ? `${label}@${source.account}: показания есть`
          : `${label}@${source.account}: показаний пока нет`
      };
    }).sort((a, b) =>
      (SUBSCRIPTIONS[a.subscription]?.order ?? 99) - (SUBSCRIPTIONS[b.subscription]?.order ?? 99) ||
      a.subscription.localeCompare(b.subscription) ||
      a.account.localeCompare(b.account)
    );
  }

  view(overrides: Map<string, Override> = this.overrides, readingsOverrides = new Map<string, 'observed' | 'missing'>()): View {
    return {
      revision: this.revision,
      machines: MACHINES.map((machine) => ({ ...machine })),
      sources: this.sourcesFor(readingsOverrides),
      consumers: this.consumersFor(overrides, readingsOverrides),
      legacy: [{
        machine_id: FAKE_LIMIT_SOURCE_MACHINES.laptop,
        machine_name: 'laptop',
        harness: 'pi',
        model: 'bare-model',
        resolution: {
          kind: 'legacy',
          reason: { code: 'legacy_model_id', text: 'Идентификатор модели без провайдера не доказывает подписку или освобождение' },
          summary: 'Неопределённость: Идентификатор модели без провайдера не доказывает подписку или освобождение'
        }
      }],
      rules: this.rulesFor(overrides),
      notice: OWNER_NOTICE
    };
  }

  private keyPresent(key: Key): boolean {
    return Boolean(this.specByKey(key));
  }

  private validateKey(key: Key): void {
    const machine = MACHINES.find((item) => item.id === key.machine_id);
    if (!machine) throw new FakeLimitSourceError(422, 'limit_sources_invalid', 'Некорректная привязка источников лимитов', { detail: 'foreign_machine' });
    const spec = this.specByKey(key);
    if (!spec) {
      const harness = CONSUMER_SPECS.find((item) => item.machine_id === key.machine_id && item.harness === key.harness);
      if (!harness) throw new FakeLimitSourceError(422, 'limit_sources_invalid', 'Некорректная привязка источников лимитов', { detail: 'key_unavailable' });
      throw new FakeLimitSourceError(422, 'limit_sources_invalid', 'Некорректная привязка источников лимитов', { detail: 'group_unavailable' });
    }
  }

  private validateTarget(key: Key, action: Action): void {
    const spec = this.specByKey(key);
    if (!spec) throw new FakeLimitSourceError(422, 'limit_sources_invalid', 'Некорректная привязка источников лимитов', { detail: 'key_unavailable' });
    if (action.kind === 'auto') return;
    const target = this.targetOf(action);
    const direct = nativeDirect(key.harness, key.group);
    if (direct) {
      const own = target.kind === 'pair'
        && target.subscription === direct
        && target.account === spec.physicalAccount;
      if (!own) throw new FakeLimitSourceError(422, 'limit_sources_invalid', 'Некорректная привязка источников лимитов', { detail: 'native_detachment' });
    }
    if (target.kind === 'pair' && !this.sourceByPair(target.subscription, target.account)) {
      throw new FakeLimitSourceError(422, 'limit_sources_invalid', 'Некорректная привязка источников лимитов', { detail: 'target_not_offered' });
    }
  }

  private keyState(overrides: Map<string, Override>, key: Key, proposedRule: boolean): KeyState {
    const override = overrides.get(keyId(key));
    const rule = override
      ? {
          target: override.target,
          revision: proposedRule ? null : override.revision,
          saved: !proposedRule
        }
      : null;
    const spec = this.specByKey(key);
    const models = spec ? spec.models.map((model) => ({
      model,
      resolution: this.determineResolution(spec, model, override, new Map())
    })) : [];
    let summary = '';
    if (models.length === 0) {
      if (!this.keyPresent(key)) {
        summary = rule
          ? 'Ключ отсутствует в каталоге машины; сохранённое правило видно и может быть сброшено.'
          : 'Ключ отсутствует в каталоге машины.';
      } else {
        summary = 'В группе нет моделей в каталоге машины.';
      }
    } else {
      const unique = [...new Set(models.map((item) => item.resolution.summary))].sort();
      summary = unique.join('; ');
    }
    return { rule, models, summary };
  }

  private previewId(key: Key, action: Action): string {
    const snapshot = {
      revision: this.revision,
      machines: MACHINES,
      sources: SOURCE_SPECS,
      overrides: [...this.overrides.entries()].map(([id, item]) => [id, item.target, item.revision]),
      key,
      action
    };
    return hashHex(JSON.stringify(snapshot));
  }

  private impactsFor(key: Key, current: KeyState, proposed: KeyState): Impact[] {
    const id = keyId(key);
    const currentRes = current.models[0]?.resolution;
    const proposedRes = proposed.models[0]?.resolution;
    const currentTarget = currentRes?.summary ?? current.summary;
    const proposedTarget = proposedRes?.summary ?? proposed.summary;
    const effects = new Map<string, Impact['effect']>();
    const impacts: Impact[] = [];
    for (const wait of this.hooks.waitsFor(id)) {
      const proposedPair = proposedRes?.kind === 'subscription'
        ? `${proposedRes.subscription_label}@${proposedRes.account}`
        : null;
      const waitLineMatches = wait.waitingLine.includes(proposedPair ?? '__never__');
      const currentWaiting = wait.waiting && wait.waitingLine ? [wait.waitingLine] : [];
      const proposedWaiting = wait.waiting && waitLineMatches ? [wait.waitingLine] : [];
      const removed = currentWaiting.filter((line) => !proposedWaiting.includes(line));
      const added = proposedWaiting.filter((line) => !currentWaiting.includes(line));
      const reserveRevoked = Boolean(removed.some((line) => line.includes('резерв')) || (wait.reserve && !waitLineMatches));
      const conflictNext = proposedRes?.kind === 'conflict';
      const effect: Impact['effect'] = conflictNext && currentRes?.kind !== 'conflict'
        ? 'conflict'
        : removed.length > 0
          ? 'holds_removed'
          : added.length > 0
            ? 'hold_added'
            : currentTarget !== proposedTarget
              ? 'target_changed'
              : reserveRevoked || (wait.wakesCancelled > 0 && wait.waiting)
                ? 'authorization_reset'
                : 'unchanged';
      if (effects.has(wait.conversationId)) continue;
      effects.set(wait.conversationId, effect);
      const parts: string[] = [];
      if (currentTarget === proposedTarget) parts.push(`Цель не изменится: ${proposedTarget}.`);
      else parts.push(`Цель изменится: ${currentTarget} → ${proposedTarget}.`);
      if (removed.length > 0) parts.push(`Снимутся ожидания: ${removed.join('; ')}.`);
      if (added.length > 0) parts.push(`Появятся ожидания: ${added.join('; ')}.`);
      if (reserveRevoked) parts.push('Разрешение тратить резерв будет отозвано; подтверждение резерва потребуется заново.');
      if (wait.wakesCancelled > 0 && wait.waiting) parts.push(`Запланированные пробуждения будут отменены: ${wait.wakesCancelled}.`);
      if (conflictNext && proposedRes.kind === 'conflict') {
        parts.push(`Автоматический запуск остановится из-за конфликта: ${proposedRes.reason.text}.`);
      }
      if (wait.queuedInputs > 0) parts.push(`В очереди ждёт сообщений: ${wait.queuedInputs}.`);
      impacts.push({
        conversation_id: wait.conversationId,
        title: wait.title,
        queued_inputs: wait.queuedInputs,
        current: { target: currentTarget, waiting: currentWaiting, other_waiting: false },
        proposed: { target: proposedTarget, waiting: proposedWaiting, other_waiting: false },
        effect,
        reserve_revoked: reserveRevoked,
        wakes_cancelled: wait.waiting ? wait.wakesCancelled : 0,
        reason: parts.join(' ')
      });
    }
    return impacts;
  }

  preview(body: { revision: number; key: Key; action: Action }): Preview {
    if (!Number.isInteger(body.revision) || !body.key || !body.action) {
      throw new FakeLimitSourceError(400, 'invalid_request', 'Некорректный запрос');
    }
    if (body.revision !== this.revision) {
      throw new FakeLimitSourceError(409, 'limit_sources_conflict', 'Источники лимитов изменились', { current_revision: this.revision });
    }
    const key = body.key;
    const action = body.action;
    if (action.kind === 'auto') {
      const override = this.overrides.get(keyId(key));
      if (!override) throw new FakeLimitSourceError(422, 'limit_sources_invalid', 'Некорректная привязка источников лимитов', { detail: 'no_manual_rule' });
    } else {
      this.validateKey(key);
      this.validateTarget(key, action);
    }
    const current = this.keyState(this.overrides, key, false);
    const proposedOverrides = new Map(this.overrides);
    if (action.kind === 'auto') {
      proposedOverrides.delete(keyId(key));
    } else {
      proposedOverrides.set(keyId(key), {
        key,
        target: this.targetOf(action),
        revision: this.revision + 1
      });
    }
    const proposed = this.keyState(proposedOverrides, key, true);
    const impacts = this.impactsFor(key, current, proposed);
    const changed = JSON.stringify(current.rule) !== JSON.stringify(proposed.rule)
      || current.summary !== proposed.summary
      || current.models.length !== proposed.models.length
      || current.models.some((item, index) => {
        const other = proposed.models[index];
        return !other || item.model !== other.model || item.resolution.summary !== other.resolution.summary;
      })
      || impacts.length > 0;
    const machine = MACHINES.find((item) => item.id === key.machine_id);
    const orphan = !this.keyPresent(key);
    const reason = action.kind === 'auto'
      ? orphan
        ? 'Сброс к авто: осиротевшее правило будет удалено, ключ отсутствует в каталоге машины.'
        : 'Сброс к авто: ключ снова будет определяться по правилам харнесса и модели.'
      : action.kind === 'outside'
        ? 'Явное «Вне подписки»: проверки лимитов группы не привязывать к подписке. Оплата, вход, модель и доступ не меняются.'
        : `Ручная привязка к ${this.targetLabel(action)}: учитывать проверки лимитов группы как ${this.targetLabel(action)}. Оплата, вход, модель и доступ не меняются.`;
    return {
      preview_id: this.previewId(key, action),
      revision: this.revision,
      machine_id: key.machine_id,
      machine_name: machine?.name ?? null,
      harness: key.harness,
      group: key.group,
      action,
      changed,
      current,
      proposed,
      reason,
      notice: OWNER_NOTICE,
      impacts
    };
  }

  private targetLabel(action: Action): string {
    if (action.kind !== 'pair') return 'Вне подписки';
    const label = SUBSCRIPTIONS[action.subscription]?.label ?? action.subscription;
    return `${label}@${action.account}`;
  }

  put(body: { revision: number; preview_id: string; key: Key; action: Action }, idempotencyKey: string): PutResult {
    if (!idempotencyKey) throw new FakeLimitSourceError(400, 'invalid_request', 'Нужен Idempotency-Key');
    if (
      typeof body !== 'object' || body === null || Array.isArray(body) ||
      !Number.isInteger(body.revision) || typeof body.preview_id !== 'string' ||
      !body.key || !body.action
    ) {
      throw new FakeLimitSourceError(400, 'invalid_request', 'Некорректный запрос');
    }
    const hash = JSON.stringify({ revision: body.revision, preview_id: body.preview_id, key: body.key, action: body.action });
    const stored = this.putKeys.get(idempotencyKey);
    if (stored) {
      if (stored.hash !== hash) {
        throw new FakeLimitSourceError(409, 'idempotency_conflict', 'Ключ идемпотентности уже использован с другим запросом');
      }
      return {
        view: structuredClone(stored.view),
        applied: false,
        keyId: keyId(body.key),
        action: body.action
      };
    }
    if (body.revision !== this.revision) {
      throw new FakeLimitSourceError(409, 'limit_sources_conflict', 'Источники лимитов изменились', { current_revision: this.revision });
    }
    const expectedId = this.previewId(body.key, body.action);
    if (body.preview_id !== expectedId) {
      throw new FakeLimitSourceError(409, 'limit_sources_conflict', 'Источники лимитов изменились', { current_revision: this.revision });
    }
    // Same validation as preview after revision and preview identity checks.
    if (body.action.kind === 'auto') {
      if (!this.overrides.has(keyId(body.key))) {
        throw new FakeLimitSourceError(422, 'limit_sources_invalid', 'Некорректная привязка источников лимитов', { detail: 'no_manual_rule' });
      }
    } else {
      this.validateKey(body.key);
      this.validateTarget(body.key, body.action);
    }
    const id = keyId(body.key);
    if (body.action.kind === 'auto') this.overrides.delete(id);
    else {
      this.overrides.set(id, {
        key: body.key,
        target: this.targetOf(body.action),
        revision: this.revision + 1
      });
    }
    this.revision += 1;
    const nextView = this.view();
    this.saveApplied += 1;
    this.putKeys.set(idempotencyKey, { hash, view: structuredClone(nextView) });
    this.hooks.onApplied(id, body.action);
    return { view: structuredClone(nextView), applied: true, keyId: id, action: body.action };
  }
}
