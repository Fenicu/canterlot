import type { components } from '#lib/api/generated/openapi.js';
import { fmt } from '#lib/format/ru.js';
import { harnessTitle } from '#lib/format/labels.js';
import { resetPhrase } from '#lib/format/countdown.js';
import {
  accountOf,
  limitView,
  type LimitThresholds,
  type MeterTone,
  type ProviderLimits
} from '#lib/stores/limits.js';

export type LimitSourcesView = components['schemas']['LimitSourcesView'];
export type LimitSourceConsumerView = components['schemas']['LimitSourceConsumerView'];
export type LimitSourceModelView = components['schemas']['LimitSourceModelView'];
export type LimitSourcePairView = components['schemas']['LimitSourcePairView'];
export type LimitSourceRuleView = components['schemas']['LimitSourceRuleView'];
export type LimitSourceTargetView = components['schemas']['LimitSourceTargetView'];
export type LimitSourceAction = components['schemas']['LimitSourceAction'];
export type LimitSourceKeyView = components['schemas']['LimitSourceKeyView'];
export type LimitSourceRuleBriefView = components['schemas']['LimitSourceRuleBriefView'];
export type LimitSourcesKeyStateView = components['schemas']['LimitSourcesKeyStateView'];
export type LimitSourcesPreviewView = components['schemas']['LimitSourcesPreviewView'];
export type LimitWaitingImpactView = components['schemas']['LimitWaitingImpactView'];
export type ProviderGroupView = components['schemas']['ProviderGroupView'];
export type LimitResolutionView = components['schemas']['LimitResolutionView'];

export type SourceActionChoice = {
  id: string;
  action: LimitSourceAction;
  label: string;
  description: string;
  disabled: boolean;
  disabledReason?: string;
};

export type SourceWindowLine = {
  key: 'five' | 'week' | 'fable' | 'month';
  label: string;
  value: string;
  reset: string;
  tone: MeterTone;
  stale: boolean;
};

export type SourceLimitSummary = {
  windows: SourceWindowLine[];
  reserve: string | null;
  stale: boolean;
};

export const SOURCE_GROUP_NATIVE = 'Штатные модели';

export function groupLabel(group: ProviderGroupView): string {
  return group.kind === 'native' ? SOURCE_GROUP_NATIVE : `${group.prefix}/*`;
}

export function harnessName(harness: string): string {
  return harnessTitle(harness);
}

export function pairLabel(target: { subscription_label: string; account: string }): string {
  return `${target.subscription_label} · ${target.account}`;
}

export function targetLabel(target: LimitSourceTargetView): string {
  return target.kind === 'pair'
    ? pairLabel(target)
    : 'Вне подписки';
}

export function targetKey(target: LimitSourceTargetView): string {
  return target.kind === 'pair'
    ? `pair:${target.subscription}:${target.account}`
    : 'outside';
}

export function actionKey(action: LimitSourceAction): string {
  if (action.kind === 'auto') return 'auto';
  if (action.kind === 'outside') return 'outside';
  return `pair:${action.subscription}:${action.account}`;
}

export function actionLabel(action: LimitSourceAction): string {
  if (action.kind === 'auto') return 'Сбросить к авто';
  if (action.kind === 'outside') return 'Вне подписки';
  return `Привязать к ${action.subscription} · ${action.account}`;
}

export function targetLabelFromAction(action: LimitSourceAction): string {
  if (action.kind === 'auto') return 'Авто';
  if (action.kind === 'outside') return 'Вне подписки';
  return `${action.subscription} · ${action.account}`;
}

export function keyId(key: Pick<LimitSourceKeyView, 'machine_id' | 'harness' | 'group'>): string {
  return [
    key.machine_id,
    key.harness,
    key.group.kind === 'native' ? 'native' : `prefix:${key.group.prefix}`
  ].join('|');
}

export function consumerKey(consumer: Pick<LimitSourceConsumerView, 'machine_id' | 'harness' | 'group'>): string {
  return keyId(consumer);
}

export function ruleKey(rule: Pick<LimitSourceRuleView, 'machine_id' | 'harness' | 'group'>): string {
  return keyId(rule);
}

export function ruleKeyView(key: Pick<LimitSourceKeyView, 'machine_id' | 'harness' | 'group'>): LimitSourceKeyView {
  return {
    machine_id: key.machine_id,
    harness: key.harness,
    group: key.group.kind === 'native'
      ? { kind: 'native' }
      : { kind: 'prefix', prefix: key.group.prefix }
  };
}

/** Действие, которое даёт цель ручного правила; `null` у несохранённого правила. */
export function actionForTarget(target: LimitSourceTargetView): LimitSourceAction {
  return target.kind === 'pair'
    ? { kind: 'pair', subscription: target.subscription, account: target.account }
    : { kind: 'outside' };
}

export function sameTarget(a: LimitSourceTargetView, b: LimitSourceTargetView): boolean {
  if (a.kind !== b.kind) return false;
  return a.kind === 'outside' || (
    b.kind === 'pair' &&
    a.subscription === b.subscription &&
    a.account === b.account
  );
}

/** Совпадает ли выбранное действие с уже сохранённой ручной целью этого ключа. */
export function isSameManualTarget(
  rule: Pick<LimitSourceRuleView, 'target'> | Pick<LimitSourceRuleBriefView, 'target'> | null | undefined,
  action: LimitSourceAction
): boolean {
  if (!rule || action.kind === 'auto') return false;
  const target: LimitSourceTargetView = action.kind === 'outside'
    ? { kind: 'outside' }
    : {
        kind: 'pair',
        subscription: action.subscription,
        subscription_label: action.subscription,
        short_label: action.subscription,
        account: action.account
      };
  return sameTarget(rule.target, target);
}

export function consumerRule(
  view: LimitSourcesView,
  consumer: Pick<LimitSourceConsumerView, 'machine_id' | 'harness' | 'group'>
): LimitSourceRuleView | null {
  const id = consumerKey(consumer);
  return view.rules.find((rule) => ruleKey(rule) === id) ?? null;
}

export function ruleForKey(
  view: LimitSourcesView,
  key: Pick<LimitSourceKeyView, 'machine_id' | 'harness' | 'group'>
): LimitSourceRuleView | null {
  const id = keyId(key);
  return view.rules.find((rule) => ruleKey(rule) === id) ?? null;
}

export function consumerForRule(
  view: LimitSourcesView,
  rule: Pick<LimitSourceRuleView, 'machine_id' | 'harness' | 'group'>
): LimitSourceConsumerView | null {
  const id = ruleKey(rule);
  return view.consumers.find((consumer) => consumerKey(consumer) === id) ?? null;
}

export function consumerIsEditable(
  view: LimitSourcesView,
  consumer: LimitSourceConsumerView
): boolean {
  return Boolean(consumerRule(view, consumer))
    || consumer.options.length > 0
    || consumer.allows_outside
    || consumer.rule_revision != null;
}

/** Варианты, которые сервер разрешил для этого ключа; одинаковые цели не дублируются. */
export function sourceActionChoices(
  view: LimitSourcesView,
  consumer: LimitSourceConsumerView | null,
  rule: LimitSourceRuleView | null
): SourceActionChoice[] {
  const choices: SourceActionChoice[] = [];
  if (rule) {
    choices.push({
      id: 'auto',
      action: { kind: 'auto' },
      label: 'Сбросить к авто',
      description: rule.orphaned
        ? 'Удалить сохранённое правило; ключа нет в каталоге или цель больше не предлагается.'
        : 'Вернуть автоматическое определение проверок лимитов по харнессу и модели.',
      disabled: false
    });
  }
  if (!consumer) return choices;
  const seen = new Set<string>();
  const outsideAllowed = consumer.allows_outside
    || consumer.options.some((option) => option.kind === 'outside');
  for (const option of consumer.options) {
    if (option.kind === 'outside') continue;
    const key = targetKey(option);
    if (seen.has(key)) continue;
    seen.add(key);
    const action: LimitSourceAction = {
      kind: 'pair',
      subscription: option.subscription,
      account: option.account
    };
    const noop = isSameManualTarget(rule, action);
    choices.push({
      id: `pair:${option.subscription}:${option.account}`,
      action,
      label: pairLabel(option),
      description: `Учитывать проверки лимитов группы как ${option.subscription_label} · ${option.account}.`,
      disabled: noop,
      ...(noop ? { disabledReason: 'Эта пара уже выбрана вручную' } : {})
    });
  }
  if (outsideAllowed) {
    const action: LimitSourceAction = { kind: 'outside' };
    const noop = isSameManualTarget(rule, action);
    choices.push({
      id: 'outside',
      action,
      label: 'Вне подписки',
      description: 'Не привязывать проверки лимитов группы к подписке; оплата, вход и подключение не меняются.',
      disabled: noop,
      ...(noop ? { disabledReason: '«Вне подписки» уже выбрано вручную' } : {})
    });
  }
  return choices;
}

export interface SourceConsumerGroup {
  key: string;
  subscription: string;
  account: string;
  subscription_label: string;
  short_label: string;
  readings: LimitSourcePairView['readings'];
  machines: LimitSourcePairView['machines'];
  synthetic: boolean;
  consumers: LimitSourceConsumerView[];
}

export interface SourceBuckets {
  sources: SourceConsumerGroup[];
  outside: LimitSourceConsumerView[];
  attention: LimitSourceConsumerView[];
  orphanRules: LimitSourceRuleView[];
}

function subscriptionPairKey(subscription: string, account: string): string {
  return `${subscription}\u0000${account}`;
}

function consumerPair(consumer: LimitSourceConsumerView): { subscription: string; account: string; label: string } | null {
  const resolutions = consumer.models.map((item) => item.resolution);
  if (resolutions.length === 0) return null;
  if (resolutions.some((item) => item.kind !== 'subscription')) return null;
  const first = resolutions[0];
  if (!first || first.kind !== 'subscription') return null;
  const same = resolutions.every((item) => item.kind === 'subscription'
    && item.subscription === first.subscription
    && item.account === first.account);
  return same
    ? { subscription: first.subscription, account: first.account, label: first.subscription_label }
    : null;
}

function isPureOutside(consumer: LimitSourceConsumerView): boolean {
  return consumer.models.length > 0 && consumer.models.every((item) => item.resolution.kind === 'outside');
}

/** Раскладывает потребителей по точным источникам, Outside и требующим внимания. */
export function sourceBuckets(view: LimitSourcesView): SourceBuckets {
  const groups = new Map<string, SourceConsumerGroup>();
  const order: string[] = [];
  for (const source of view.sources) {
    const key = subscriptionPairKey(source.subscription, source.account);
    const group: SourceConsumerGroup = {
      key,
      subscription: source.subscription,
      account: source.account,
      subscription_label: source.subscription_label,
      short_label: source.short_label,
      readings: source.readings,
      machines: source.machines,
      synthetic: false,
      consumers: []
    };
    groups.set(key, group);
    order.push(key);
  }
  const outside: LimitSourceConsumerView[] = [];
  const attention: LimitSourceConsumerView[] = [];
  for (const item of view.consumers) {
    const pair = consumerPair(item);
    if (pair) {
      const key = subscriptionPairKey(pair.subscription, pair.account);
      let group = groups.get(key);
      if (!group) {
        group = {
          key,
          subscription: pair.subscription,
          account: pair.account,
          subscription_label: pair.label,
          short_label: pair.subscription,
          readings: 'missing',
          machines: [],
          synthetic: true,
          consumers: []
        };
        groups.set(key, group);
        order.push(key);
      }
      group.consumers.push(item);
      continue;
    }
    if (isPureOutside(item)) {
      outside.push(item);
      continue;
    }
    attention.push(item);
  }
  const orphanRules = view.rules.filter((item) => consumerForRule(view, item) === null);
  return {
    sources: order.map((key) => groups.get(key)!),
    outside,
    attention,
    orphanRules
  };
}

/** Короткая цель состояния ключа для строки «Сейчас → Станет». */
export function keyStateBrief(
  state: Pick<LimitSourcesKeyStateView, 'rule' | 'models' | 'summary'>,
  proposed = false
): string {
  if (state.rule) {
    void proposed;
    return `Вручную: ${targetLabel(state.rule.target)}`;
  }
  if (state.models.length === 0) return state.summary || 'Нет моделей';
  const targets = new Set<string>();
  for (const item of state.models) {
    const resolution = item.resolution;
    if (resolution.kind === 'subscription') {
      targets.add(`${resolution.subscription_label} · ${resolution.account}`);
    } else if (resolution.kind === 'outside') {
      targets.add('Вне подписки');
    } else if (resolution.kind === 'conflict') {
      targets.add('Конфликт привязки');
    } else {
      targets.add('Не определено');
    }
  }
  return `Авто: ${[...targets].join(', ')}`;
}

export function actionEffectText(action: LimitSourceAction, preview?: LimitSourcesPreviewView | null): string {
  if (action.kind === 'auto') {
    return 'Вернуть проверки лимитов по правилам харнесса и модели. Оплата, вход, модель и доступ не меняются.';
  }
  if (action.kind === 'outside') {
    return 'Не привязывать к подписке при проверке лимитов. Оплата, вход, модель и доступ не меняются.';
  }
  const resolution = preview?.proposed.models
    .map((item) => item.resolution)
    .find((item) => item.kind === 'subscription' && item.subscription === action.subscription && item.account === action.account);
  const label = resolution?.kind === 'subscription'
    ? `${resolution.subscription_label} · ${resolution.account}`
    : `${action.subscription} · ${action.account}`;
  return `Учитывать при проверке лимитов как ${label}. Оплата, вход, модель и доступ не меняются.`;
}

export interface ImpactSummary {
  count: number;
  queued: number;
  lines: string[];
  warnings: string[];
}

export function impactSummary(impacts: readonly LimitWaitingImpactView[]): ImpactSummary {
  if (impacts.length === 0) {
    return {
      count: 0,
      queued: 0,
      lines: ['Ожидающие ходы не затрагиваются.'],
      warnings: []
    };
  }
  const queued = impacts.reduce((sum, item) => sum + item.queued_inputs, 0);
  const effects = impacts.map((item) => item.effect);
  const countOf = (effect: LimitWaitingImpactView['effect']) => effects.filter((item) => item === effect).length;
  const parts: string[] = [];
  if (countOf('holds_removed') > 0) parts.push('снимутся удержания');
  if (countOf('hold_added') > 0) parts.push('появятся новые удержания');
  if (countOf('target_changed') > 0) parts.push('изменится цель проверки');
  if (countOf('conflict') > 0) parts.push('остановится автоматический запуск из-за конфликта');
  if (countOf('authorization_reset') > 0) parts.push('сбросятся разрешения и пробуждения');
  const lines = [`Затронуто ожидающих сессий: ${impacts.length}${parts.length > 0 ? `; ${parts.join(', ')}` : ''}.`];
  const warnings: string[] = [];
  if (impacts.some((item) => item.reserve_revoked)) {
    warnings.push('Разрешение тратить резерв будет отозвано; подтверждение потребуется заново.');
  }
  const wakes = impacts.reduce((sum, item) => sum + item.wakes_cancelled, 0);
  if (wakes > 0) {
    warnings.push(`Текущие запланированные пробуждения будут отменены: ${wakes}; новые условия могут создать новые.`);
  }
  return { count: impacts.length, queued, lines, warnings };
}

export function consumerOriginLabel(
  consumer: Pick<LimitSourceConsumerView, 'models'>,
  rule: Pick<LimitSourceRuleView, 'revision'> | null | undefined
): string {
  if (rule) return 'вручную';
  const origins = new Set(consumer.models.map((item) => {
    const resolution = item.resolution;
    return resolution.kind === 'subscription' || resolution.kind === 'outside'
      ? resolution.origin.kind
      : 'auto';
  }));
  if (origins.size === 1) return origins.has('manual') ? 'вручную' : 'авто';
  return 'смешанная';
}

export function resolutionSummary(resolution: LimitResolutionView): string {
  return resolution.summary;
}

export function resolutionTone(resolution: LimitResolutionView): 'ok' | 'warn' | 'danger' | 'muted' {
  if (resolution.kind === 'conflict') return 'danger';
  if (resolution.kind === 'legacy') return 'warn';
  if (resolution.kind === 'subscription' && resolution.readings === 'missing') return 'warn';
  return 'muted';
}

export function resolutionBadge(resolution: LimitResolutionView): string {
  if (resolution.kind === 'subscription') {
    const origin = resolution.origin.kind === 'manual' ? 'вручную' : 'авто';
    return resolution.readings === 'missing'
      ? `${origin}, показаний нет`
      : origin;
  }
  if (resolution.kind === 'outside') {
    return resolution.origin.kind === 'manual' ? 'вне подписки, вручную' : 'вне подписки, авто';
  }
  if (resolution.kind === 'conflict') return 'конфликт привязки';
  return 'не определено';
}

export function uniqueResolutionSummaries(models: LimitSourceModelView[]): {
  summary: string;
  badge: string;
  tone: 'ok' | 'warn' | 'danger' | 'muted';
  count: number;
}[] {
  const found = new Map<string, { summary: string; badge: string; tone: 'ok' | 'warn' | 'danger' | 'muted'; count: number }>();
  for (const model of models) {
    const summary = resolutionSummary(model.resolution);
    const key = `${model.resolution.kind}|${summary}|${resolutionBadge(model.resolution)}`;
    const existing = found.get(key);
    if (existing) existing.count += 1;
    else found.set(key, {
      summary,
      badge: resolutionBadge(model.resolution),
      tone: resolutionTone(model.resolution),
      count: 1
    });
  }
  return [...found.values()];
}

export function keyStateLabel(
  state: Pick<LimitSourcesKeyStateView, 'rule'>,
  proposed = false
): string {
  if (!state.rule) return 'Авто';
  if (proposed && !state.rule.saved) return 'Ручная привязка';
  return `Вручную: ${targetLabel(state.rule.target)}`;
}

export function keyStateModels(state: Pick<LimitSourcesKeyStateView, 'models'>): {
  summary: string;
  badge: string;
  tone: 'ok' | 'warn' | 'danger' | 'muted';
  count: number;
}[] {
  return uniqueResolutionSummaries(state.models);
}

/** Текущие окна только из уже загруженных данных лимитов, по точной паре подписка + метка. */
export function sourceLimitSummary(
  source: Pick<LimitSourcePairView, 'subscription' | 'account'>,
  limits: readonly ProviderLimits[],
  now: number,
  thresholds: LimitThresholds
): SourceLimitSummary | null {
  const row = limits.find((item) =>
    item.provider === source.subscription && accountOf(item) === source.account
  );
  if (!row || row.pairReload) return null;
  const view = limitView(row, now, thresholds);
  const windows: SourceWindowLine[] = [];
  const add = (
    key: SourceWindowLine['key'],
    label: string,
    meter: typeof view.five | null
  ) => {
    if (!meter || !meter.known || meter.absent) return;
    windows.push({
      key,
      label,
      value: meter.stale ? 'устарело' : `осталось ${meter.text}`,
      reset: meter.stale ? '' : resetPhrase(meter.reset),
      tone: meter.tone,
      stale: meter.stale
    });
  };
  add('five', '5 часов', view.five);
  add('week', 'неделя', view.week);
  add('fable', 'неделя Fable', view.fable);
  add('month', 'месяц', view.month);
  const hasWeekly = Boolean(row.weekly || row.weekly_reserve_active);
  const reserve = hasWeekly && thresholds.reserve_remaining_pct > 0
    ? row.weekly_reserve_active
      ? `Резерв владельца действует: оставить ${thresholds.reserve_remaining_pct}% недели`
      : `Резерв владельца: держать ${thresholds.reserve_remaining_pct}% недели`
    : null;
  return {
    windows,
    reserve,
    stale: windows.length > 0 && windows.every((line) => line.stale)
  };
}

export function sourceReadingsLabel(readings: LimitSourcePairView['readings']): string {
  return readings === 'observed' ? 'Показания есть' : 'Показаний пока нет';
}

export function ruleAvailabilityNotice(rule: LimitSourceRuleView): string {
  if (rule.availability === 'available') return 'Правило действует.';
  if (!rule.reset_allowed) return 'Правило недоступно и не может быть сброшено с этого экрана.';
  if (rule.availability === 'invalid_native_target') {
    return 'Правило пытается отвязать или перенаправить нативный источник. Сбросьте его к авто.';
  }
  if (rule.availability === 'orphaned_key') {
    return 'Ключа больше нет в каталоге машины: правило сохранено и может быть сброшено к авто.';
  }
  return 'Цель правила больше не предлагается: правило сохранено и может быть сброшено к авто.';
}

export function impactEffectLabel(effect: LimitWaitingImpactView['effect']): string {
  switch (effect) {
    case 'holds_removed': return 'Ожидания снимутся';
    case 'hold_added': return 'Появятся новые ожидания';
    case 'conflict': return 'Автоматический запуск остановится из-за конфликта';
    case 'target_changed': return 'Цель изменится';
    case 'authorization_reset': return 'Сбросятся разрешения и пробуждения';
    default: return 'Ожидания не изменятся';
  }
}

export const WAKE_TRUTH_NOTE =
  'Отмена касается текущих пробуждений; новые условия могут создать новые.';

export function impactWakeNote(impact: Pick<LimitWaitingImpactView, 'wakes_cancelled'>): string | null {
  return impact.wakes_cancelled > 0 ? WAKE_TRUTH_NOTE : null;
}

const DETAIL_TEXT: Record<string, string> = {
  invalid_key: 'Не удалось разобрать ключ привязки. Обновите данные и выберите ключ заново.',
  foreign_machine: 'Машина не принадлежит владельцу.',
  key_unavailable: 'Машины или харнесса больше нет в каталоге. Обновите данные.',
  group_unavailable: 'Группы моделей больше нет в каталоге машины. Обновите данные.',
  invalid_target: 'Выберите пару из списка или «Вне подписки».',
  target_not_offered: 'Эта пара больше не предлагается машинами владельца. Обновите данные и выберите доступный вариант.',
  native_detachment: 'Нативный источник своей подписки нельзя отвязать или перенаправить. Выберите пару подписки или сбросьте к авто.',
  no_manual_rule: 'Ручного правила уже нет. Обновите данные.'
};

export function invalidBindingText(detail: unknown, fallback: string): string {
  if (typeof detail === 'string' && DETAIL_TEXT[detail]) return DETAIL_TEXT[detail];
  return fallback || 'Привязка не принята сервером. Обновите данные и выберите доступный вариант.';
}

export function staleConflictNotice(
  action: 'preview' | 'save'
): string {
  return action === 'save'
    ? 'Сохранение не выполнено: источники лимитов уже изменились. Данные обновлены. Постройте новый предпросмотр и подтвердите сохранение заново.'
    : 'Данные для предпросмотра уже изменились. Экран обновлён. Постройте предпросмотр заново.';
}

export function previewExpiredNotice(): string {
  return 'Данные изменились после предпросмотра. Постройте предпросмотр заново, прежде чем сохранять.';
}

export function revisionLabel(revision: number): string {
  return `ревизия ${revision}`;
}

/** Короткая подпись воздействия на цель ожидания: цель до → после. */
export function impactTargetChange(impact: LimitWaitingImpactView): string {
  if (impact.current.target === impact.proposed.target) {
    return `Цель не изменится: ${impact.proposed.target}`;
  }
  return `${impact.current.target} → ${impact.proposed.target}`;
}

/** Время показания для сохранённой подписи без ложной точности. */
export function observedAtText(iso: string | null | undefined, now: number): string {
  if (!iso) return '';
  const at = Date.parse(iso);
  return Number.isFinite(at) ? fmt.whenTime(at, now) : '';
}
