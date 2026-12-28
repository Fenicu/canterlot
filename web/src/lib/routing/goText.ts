// Безопасное чтение публичных ответов Go: трасса маршрута, закреплённая пара,
// выбор в расписании и отказ запуска. Сырые detail/reason и служебные UUID
// наружу не показываются: только известные поля и русские подписи.
import { goRefusalText } from '#lib/go/text.js';
import type { GoChoice } from '#lib/go/types.js';
import { reasonText, verdictLabel } from './reasons.js';

type Obj = { [key: string]: unknown };

function record(value: unknown): Obj {
  return value && typeof value === 'object' && !Array.isArray(value) ? (value as Obj) : {};
}

function text(value: unknown): string {
  return typeof value === 'string' ? value.trim() : '';
}

function finite(value: unknown): number | null {
  return typeof value === 'number' && Number.isFinite(value) ? value : null;
}

function trimNumber(value: number): string {
  return Number.isInteger(value) ? String(value) : String(Math.round(value * 100) / 100).replace('.', ',');
}

export function goPricingText(value: unknown): string {
  if (value === 'free') return 'бесплатно';
  if (value === 'paid') return 'платно';
  return '';
}

export function goPriceFact(value: unknown): string {
  const known = goPricingText(value);
  if (known) return known;
  return value === undefined || value === null || value === '' ? '' : 'тариф неизвестен';
}

export function parseGoChoice(raw: unknown): { choice: GoChoice; raw?: unknown } {
  if (raw === null || raw === undefined) return { choice: { kind: 'absent' } };
  const item = record(raw);
  const keys = Object.keys(item);
  if (
    item.kind === 'explicit' &&
    typeof item.account === 'string' &&
    item.account.length > 0 &&
    keys.every((key) => key === 'kind' || key === 'account')
  ) {
    return { choice: { kind: 'explicit', account: item.account } };
  }
  if (item.kind === 'auto' && !('account' in item) && keys.every((key) => key === 'kind')) {
    return { choice: { kind: 'auto' } };
  }
  return { choice: { kind: 'absent' }, raw };
}

export function goChoiceText(value: unknown, absent = 'прежний путь'): string {
  if (value === undefined || value === null) return absent;
  if (typeof value === 'string') {
    if (value === 'absent') return absent;
    if (value === 'auto') return 'Авто';
    if (value === 'explicit') return 'явный выбор';
    if (value.startsWith('explicit:')) {
      const account = value.slice('explicit:'.length);
      return account ? `аккаунт ${account}` : 'явный выбор';
    }
    return 'сохранённый выбор не распознан';
  }
  const item = record(value);
  if (
    item.kind === 'explicit' &&
    typeof item.account === 'string' &&
    item.account.length > 0
  ) {
    return `аккаунт ${item.account}`;
  }
  if (item.kind === 'native_auto' && Object.keys(item).length === 1) return 'Авто · профили Go';
  if (item.kind === 'auto' && !('account' in item)) return 'Авто';
  return 'сохранённый выбор не распознан';
}

export function goAccountIntentText(value: unknown): string {
  if (typeof value === 'string') {
    if (value === 'absent') return 'прежний путь';
    if (value === 'auto') return 'Авто';
    if (value.startsWith('explicit:')) {
      const account = value.slice('explicit:'.length);
      return account ? `аккаунт ${account}` : 'явный выбор';
    }
  }
  return goChoiceText(value);
}

export function goBasisText(value: unknown): string {
  if (value === 'explicit' || value === 'Explicit') return 'явный выбор';
  if (value === 'auto_paid' || value === 'AutoPaid') return 'Авто, платная пара';
  if (value === 'auto_free' || value === 'AutoFree') return 'Авто, бесплатная пара';
  if (value === 'auto') return 'Авто';
  if (value && typeof value === 'object' && !Array.isArray(value)) {
    const item = value as Obj;
    if ('AutoPaid' in item) return 'Авто, платная пара';
    if ('AutoFree' in item) return 'Авто, бесплатная пара';
  }
  return '';
}

export interface GoScore {
  margin: number | null;
  k: number | null;
  activePaid: number | null;
  awaitingPaid: number | null;
  unobserved: number | null;
}

export function parseGoScore(raw: unknown): GoScore | null {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return null;
  const item = record(raw);
  const score: GoScore = {
    margin: finite(item.margin) ?? finite(item.M),
    k: finite(item.k) ?? finite(item.K),
    activePaid: finite(item.active_paid),
    awaitingPaid: finite(item.awaiting_reflection_paid),
    unobserved: finite(item.unobserved),
  };
  return score.margin === null &&
    score.k === null &&
    score.activePaid === null &&
    score.awaitingPaid === null &&
    score.unobserved === null
    ? null
    : score;
}

function goScoreText(raw: unknown, historicalLoad: string): string {
  const score = parseGoScore(raw);
  if (!score) return '';
  const parts: string[] = [];
  if (score.margin !== null) parts.push(`M=${trimNumber(score.margin)} п.п.`);
  if (score.k !== null) parts.push(`K=${trimNumber(score.k)}`);
  if (score.activePaid !== null) parts.push(`активных=${trimNumber(score.activePaid)}`);
  if (score.awaitingPaid !== null) parts.push(`ждут отражения=${trimNumber(score.awaitingPaid)}`);
  if (score.unobserved !== null) {
    parts.push(historicalLoad || `вне снимка=${trimNumber(score.unobserved)}`);
  }
  return parts.join(' · ');
}

function goHistoricalLoadText(account: Obj, intent: unknown): string {
  if (intent !== 'auto' || account.effective_price !== 'paid') return '';
  const refusal = record(account.refusal).code;
  const scored =
    (account.outcome === 'selected' && account.basis === 'auto_paid') ||
    (account.outcome === 'refused' && account.basis == null &&
      (refusal === 'score_not_positive' || refusal === 'outranked' || refusal === 'mixed_billing'));
  if (!scored) return '';

  const score = record(account.score);
  const historical = finite(score.historical_paid);
  const total = finite(score.unobserved);
  if (
    historical === null || total === null ||
    !Number.isSafeInteger(historical) || !Number.isSafeInteger(total) ||
    historical <= 0 || historical > total
  ) return '';

  return `вне снимка=${total} (из них до ${historical} — с других подписок)`;
}

export function goAutoScoreText(raw: unknown, intent: unknown): string {
  const account = record(raw);
  if (!account.score) return '';
  const score = record(account.score);
  const margin = finite(score.M) ?? finite(score.margin) ?? '—';
  const cost = finite(score.K) ?? finite(score.k) ?? '—';
  const result = finite(score.score) ?? '—';
  const historicalLoad = goHistoricalLoadText(account, intent);
  return `запас ${margin}, K ${cost}, оценка ${result}${historicalLoad ? ` · ${historicalLoad}` : ''}`;
}

export interface GoAccountTrace {
  account: string;
  harness: string;
  model: string;
  outcome: 'selected' | 'refused' | 'unknown';
  basis: string;
  pricing: string;
  refusalCode: string;
  reason: string;
  score: string;
}

export interface GoCandidateTrace {
  harness: string;
  model: string;
  resolvedModel: string;
  accountIntent: string;
  verdict: string;
  reason: string;
  selectedAccount: string;
  accounts: GoAccountTrace[];
}

export interface GoSelectionTrace {
  account: string;
  harness: string;
  model: string;
  pricing: string;
  basis: string;
  intent: string;
}

export interface GoTracePreview {
  policyRevision: number | null;
  turnCost: number | null;
  selected: GoSelectionTrace | null;
  approvalRequired: GoSelectionTrace | null;
  candidates: GoCandidateTrace[];
}

function selectionOf(raw: unknown): GoSelectionTrace | null {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return null;
  const item = record(raw);
  const account = text(item.account);
  if (!account) return null;
  return {
    account,
    harness: text(item.harness),
    model: text(item.model),
    pricing: goPricingText(item.pricing),
    basis: goBasisText(item.basis),
    intent: goChoiceText(item.intent, ''),
  };
}

export function parseGoTrace(raw: unknown): GoTracePreview | null {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return null;
  const top = record(raw);
  const candidatesRaw = Array.isArray(top.candidates) ? top.candidates : [];
  const candidates: GoCandidateTrace[] = [];
  for (const entry of candidatesRaw.slice(0, 50)) {
    if (!entry || typeof entry !== 'object' || Array.isArray(entry)) continue;
    const item = record(entry);
    const harness = text(item.harness);
    const model = text(item.model);
    if (!harness && !model) continue;
    const accounts: GoAccountTrace[] = [];
    const accountsRaw = Array.isArray(item.accounts) ? item.accounts : [];
    for (const accountRaw of accountsRaw.slice(0, 50)) {
      if (!accountRaw || typeof accountRaw !== 'object' || Array.isArray(accountRaw)) continue;
      const accountItem = record(accountRaw);
      const account = text(accountItem.account);
      if (!account) continue;
      const outcomeRaw = text(accountItem.outcome);
      const outcome: GoAccountTrace['outcome'] =
        outcomeRaw === 'selected' ? 'selected' : outcomeRaw === 'refused' ? 'refused' : 'unknown';
      const refusal = record(accountItem.refusal);
      accounts.push({
        account,
        harness: text(accountItem.harness),
        model: text(accountItem.model),
        outcome,
        basis: goBasisText(accountItem.basis),
        pricing: goPricingText(accountItem.effective_price),
        refusalCode: text(refusal.code),
        reason: text(accountItem.reason),
        score: goScoreText(accountItem.score, goHistoricalLoadText(accountItem, item.account_intent)),
      });
    }
    candidates.push({
      harness,
      model,
      resolvedModel: text(item.resolved_model),
      accountIntent: goAccountIntentText(item.account_intent),
      verdict: text(item.verdict),
      reason: text(item.reason),
      selectedAccount: text(item.selected_account),
      accounts,
    });
  }
  const selected = selectionOf(top.selected);
  const approvalRequired = selectionOf(top.approval_required);
  const policyRevision = finite(top.policy_revision);
  const turnCost = finite(top.turn_cost);
  if (
    !selected &&
    !approvalRequired &&
    candidates.length === 0 &&
    policyRevision === null &&
    turnCost === null
  ) {
    return null;
  }
  return { policyRevision, turnCost, selected, approvalRequired, candidates };
}

const GO_VERDICTS: Record<string, string> = {
  chosen: 'выбран',
  skipped: 'пропущен',
  account_refused: 'аккаунт не подошёл',
  policy_refused: 'запрещено правами',
  limits_over: 'выше порога',
  projected_over_threshold: 'превысит порог',
  limits_unknown: 'лимиты неизвестны',
  quota_paused: 'квота на паузе',
  quota_conflict: 'конфликт привязки',
  binding_conflict: 'конфликт привязки',
  parallel_busy: 'занят',
  excluded_workdir: 'исключён для каталога',
  provider_outage: 'сбой провайдера',
  not_evaluated: 'не проверялся',
  model_exhausted: 'модель исчерпана',
  not_in_catalog: 'нет в каталоге',
  level: 'не тот уровень',
};

export function goCandidateVerdictText(verdict: string): string {
  return Object.hasOwn(GO_VERDICTS, verdict) ? GO_VERDICTS[verdict]! : 'состояние неизвестно';
}

const GO_SELECTION_REFUSAL = 'account selection refused:';
const GO_SELECTION_REASONS = new Map([
  ['NoEligibleAccount', 'Нет подходящей подписки Go'],
  ['ExplicitAccountNotFound', 'Указанная подписка Go не найдена'],
  ['AmbiguousIdentity', 'Не удалось однозначно определить подписку Go'],
  ['MixedBilling', 'В автовыборе нельзя смешивать платные и бесплатные подписки Go'],
  ['NoPositiveAutoScore', 'Для автовыбора не хватает запаса лимита'],
]);

/** В общем списке кандидатов отказ Go может иметь и обычный вердикт о лимите. */
export function autoRouteCandidateText(verdict: string, reason: string) {
  const raw = reason?.trim() ?? '';
  const selectionRefused = raw.startsWith(GO_SELECTION_REFUSAL);
  if (!selectionRefused && verdict !== 'account_refused' && verdict !== 'policy_refused') {
    return { verdict: verdictLabel(verdict), reason: reasonText(reason) };
  }
  const code = selectionRefused ? raw.slice(GO_SELECTION_REFUSAL.length).trim() : '';
  return {
    verdict: goCandidateVerdictText(verdict),
    reason: GO_SELECTION_REASONS.get(code) ?? 'Не удалось выбрать подписку Go',
  };
}

const GO_CANDIDATE_REASONS: Record<string, string> = {
  'account selected': '',
  'chosen: explicit': '',
  'selected account has no launch': 'у выбранного аккаунта нет допуска к запуску',
  'selected launch model differs': 'модель запуска не совпадает',
  'legacy account intent selected': 'выбран прежний путь вместо именованного аккаунта',
  'not available on this machine': 'нет на этой машине',
  "not in the owner's list": 'не в белом списке владельца',
  'skipped': '',
};

export function goCandidateReasonText(reason: string): string {
  const clean = reason.trim().replace(/\.$/, '');
  if (!clean) return '';
  if (clean in GO_CANDIDATE_REASONS) return GO_CANDIDATE_REASONS[clean]!;
  const translated = reasonText(clean);
  if (translated !== clean) return translated;
  return '';
}

export function goAccountOutcomeText(outcome: GoAccountTrace['outcome']): string {
  if (outcome === 'selected') return 'выбран';
  if (outcome === 'refused') return 'отклонён';
  return 'состояние неизвестно';
}

export function goAccountRefusalText(code: string): string {
  return code ? goRefusalText(code) : '';
}

export interface PinnedGoView {
  account: string;
  harness: string;
  model: string;
  machineId: string;
  pricing: string;
  priceFact: string;
  basis: string;
  effort: string;
  turnCost: number | null;
  needsExplicitApproval: boolean;
  hasExplicitApproval: boolean;
}

export function parsePinnedGo(raw: unknown): PinnedGoView | null {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return null;
  const item = record(raw);
  if (!item.choice || typeof item.choice !== 'object' || Array.isArray(item.choice)) return null;
  const choice = record(item.choice);
  const account = text(choice.account);
  if (!account) return null;
  // Право без явной булевой границы и без согласованной строки согласия не
  // подтверждено: не выдаём его за постоянное.
  if (typeof item.needs_explicit_approval !== 'boolean') return null;
  const approvalRaw = item.explicit_approval;
  if (
    approvalRaw !== undefined &&
    approvalRaw !== null &&
    (typeof approvalRaw !== 'object' || Array.isArray(approvalRaw))
  ) {
    return null;
  }
  if (item.needs_explicit_approval === false && approvalRaw !== undefined) {
    return null;
  }
  const approval = record(approvalRaw);
  return {
    account,
    harness: text(choice.harness),
    model: text(choice.model),
    machineId: text(choice.machine_id) || text(item.machine_id),
    pricing: goPricingText(choice.pricing),
    priceFact: goPriceFact(choice.pricing),
    basis: goBasisText(item.basis),
    effort: text(item.effort),
    turnCost: finite(item.turn_cost),
    needsExplicitApproval: item.needs_explicit_approval,
    hasExplicitApproval: Object.keys(approval).length > 0,
  };
}

export function pinnedGoScopeText(go: PinnedGoView): string {
  if (go.needsExplicitApproval === true) {
    return 'Разовое согласие: только на этот запуск; продолжения и будущие запуски не получают это право.';
  }
  if (go.needsExplicitApproval === false && !go.hasExplicitApproval) {
    return 'Постоянное право на подписку Go уже действует; эта карточка его не расширяет.';
  }
  return 'Право на подписку Go в заявке не подтверждено: запросите новый запуск.';
}

export function queueGoLine(item: { go_account?: unknown }): string {
  const account = text(item.go_account);
  return account ? `Подписка Go: ${account}` : '';
}

export function scheduleGoDisplay(schedule: { go_intent?: unknown; go_account?: unknown }): string | null {
  if (schedule.go_intent === undefined || schedule.go_intent === null) {
    const account = text(schedule.go_account);
    return account ? `аккаунт ${account}` : null;
  }
  return goChoiceText(schedule.go_intent);
}

export function runGoSummary(raw: unknown): string {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return '';
  const detail = record(raw);
  const go = record(detail.go);
  const account = text(go.account);
  if (!account) return '';
  const pricing = goPricingText(go.pricing);
  return [`Подписка Go: ${account}`, pricing].filter(Boolean).join(' · ');
}

export function goToolErrorText(message: string): string | null {
  const clean = message.trim();
  if (!clean) return null;
  if (/^approval (conflict|not found)\b/.test(clean)) {
    return 'Разовое согласие не подходит этому запуску: запросите новый запуск';
  }
  if (/^(policy refused|invalid policy input)\b/.test(clean)) {
    return 'Настройки подписки OpenCode Go не разрешают это действие: проверьте права делегатов и пары';
  }
  if (/^pricing (is unavailable|mismatch)\b|^price\b/.test(clean)) {
    return 'Не удалось подтвердить тариф модели OpenCode Go';
  }
  if (/^model is not declared\b/.test(clean)) {
    return 'Эта модель недоступна в закреплённом профиле OpenCode Go';
  }
  if (/^declaration (changed|missing)\b/.test(clean)) {
    return 'Профиль OpenCode Go изменился или не объявлен на машине: обновите список подписок и запросите запуск заново';
  }
  if (/^pair is not named\b|^named pair conflict\b/.test(clean)) {
    return 'Пара OpenCode Go не готова или конфликтует: проверьте объявления и настройки подписки';
  }
  if (/^free tier is blocked\b/.test(clean)) {
    return 'Бесплатная модель временно заблокирована лимитом';
  }
  if (/^(quota unavailable|rotation blocked)\b/.test(clean)) {
    return 'Запуск подписки OpenCode Go сейчас ограничен: проверьте лимиты и настройки';
  }
  if (/^(conversation binding mismatch|immutable conflict)\b/.test(clean)) {
    return 'Привязка чата не совпадает с выбранной подпиской OpenCode Go';
  }
  if (/^(invalid named go request|named go delivery is not implemented)\b/.test(clean)) {
    return 'Именованный запуск OpenCode Go недоступен на этом хабе или воркере';
  }
  if (/^named chat required\b/.test(clean)) {
    return 'Чат ещё не закреплён за именованным профилем OpenCode Go';
  }
  return null;
}
