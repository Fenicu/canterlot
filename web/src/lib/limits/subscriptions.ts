// Одна модель лимитов для всех видов главного экрана и листа подробностей.
import {
  accountCreditEntries,
  accountCreditLines,
  accountCredentialLines,
  accountOf,
  accountRank,
  dayClock,
  limitKey,
  limitView,
  multiAccountProviders,
  statusBadge,
  consoleBadge,
  type ConsoleBadge,
  type CreditEntry,
  type CredentialLine,
  type LimitThresholds,
  type MeterTone,
  type MeterView,
  type ProviderLimits,
  type StatusBadge
} from '#lib/stores/limits.js';
import { paymentDate, paymentMarker, type ProviderBillingView } from '#lib/screens/settings/providerBilling.js';
import { fmt } from '#lib/format/ru.js';
import type { GoAccountView } from '#lib/go/types.js';
import type { LimitDisplay, Subscription, WindowId } from './api.js';
import { orderedSubscriptions } from './display.js';
import { directPollStale, directPollView, type PairPoll } from './direct.js';
import { goSubscription, pendingPairText, type GoSubscriptionView } from './goSubscription.js';
import { displayName, subscriptionPlan } from './names.js';
import {
  catalogWarnings,
  consoleWarning,
  goMissingMachines,
  type GoCatalogWarning,
  type MachineCatalogSource,
  type WarningView
} from './warnings.js';

export type { WarningView } from './warnings.js';

const DAY_MS = 86_400_000;

export const WINDOW_IDS: readonly WindowId[] = ['five_hour', 'weekly', 'weekly_fable', 'monthly'];
const WINDOW_LABEL: Record<WindowId, string> = { five_hour: '5 часов', weekly: 'Неделя', weekly_fable: 'Fable, неделя', monthly: 'Месяц' };
const WINDOW_SHORT: Record<WindowId, string> = { five_hour: '5ч', weekly: 'нед', weekly_fable: 'Fable', monthly: 'мес' };
const METER: Record<WindowId, 'five' | 'week' | 'fable' | 'month'> = { five_hour: 'five', weekly: 'week', weekly_fable: 'fable', monthly: 'month' };

export type WindowState = 'live' | 'stale' | 'absent' | 'unknown';

export interface WindowView {
  id: WindowId;
  label: string;
  short: string;
  state: WindowState;
  meter: MeterView;
  tone: MeterTone;
}

export type NoteKind = 'forecast' | 'payment' | 'login' | 'credits';
const NOTE_RANK: Record<NoteKind, number> = { forecast: 0, payment: 1, login: 2, credits: 3 };

export interface Note {
  kind: NoteKind;
  subscription: string;
  /** Ключ пары, чьи подробности открывает нажатие. */
  key: string;
  /** С именем подписки: «Kimi: оплата через 2 дн.». */
  text: string;
  /** Без имени, внутри своей карточки. */
  brief: string;
  tone: MeterTone;
  /** Когда наступит событие: при равном виде срочнее то, что раньше. */
  at: number;
}

export interface Payment {
  /** «через 26 дн., 29 декабря». */
  text: string;
  tone: MeterTone;
}

export interface Pair {
  /** Ключ пары (подписка, учётная запись), как у строк лимитов. */
  key: string;
  id: string;
  account: string;
  /** Название для владельца (`displayName`), с учётной записью, когда их несколько. */
  name: string;
  vendor: string;
  hidden: boolean;
  trial?: boolean;
  windows: WindowView[];
  /** Есть хоть одно свежее окно. */
  hasData: boolean;
  /** Окна известны, но все устарели. */
  stale: boolean;
  /** Самое тесное свежее окно. */
  tight: WindowView | null;
  tone: MeterTone;
  reserve: boolean;
  estimated: boolean;
  status: StatusBadge | null;
  /** Отдельный сбой Console API, не смешанный с поколением Go. */
  consoleStatus: ConsoleBadge | null;
  /** Машины, где принятый каталог потерял все модели OpenCode Go. */
  catalogWarnings: GoCatalogWarning[];
  notes: Note[];
  credentials: CredentialLine[];
  credits: CreditEntry[];
  /** Оплата стоит у одной пары подписки. */
  payment: Payment | null;
  /** «обновлено 13:02»; пусто — показаний нет. */
  updated: string;
  updatedAt: number;
  /** Прямой опрос OpenCode Go; `null` у прежнего канала и без именованных профилей. */
  poll: PairPoll | null;
  subscription?: GoSubscriptionView | null;
  reloadMessage?: string;
}

export interface Summary {
  text: string;
  tone: MeterTone;
}

export interface Overview {
  /** Все пары в порядке владельца, включая скрытые: их показывает лист. */
  pairs: Pair[];
  /** Пары главного экрана. */
  main: Pair[];
  /** Самая срочная заметка нескрытых подписок. */
  note: Note | null;
  /** Заметки подписок, у которых на главном нет ни одной пары. */
  orphanNotes: Note[];
  /** Строка вида «Строка»; `null` — показывать нечего. */
  summary: Summary | null;
  /** Отдельные предупреждения Console API и потери OpenCode Go по машинам. */
  warnings: WarningView[];
  updated: string;
  updatedAt: number;
}

export interface OverviewInput {
  registry: Subscription[];
  limits: ProviderLimits[];
  trials?: GoAccountView[];
  billing: ProviderBillingView | null;
  thresholds: LimitThresholds;
  display: LimitDisplay;
  now: number;
  /** Снимок машин владельца для предупреждения о пропаже OpenCode Go. */
  machines?: Iterable<MachineCatalogSource>;
}

const urgency = (a: Note, b: Note) => NOTE_RANK[a.kind] - NOTE_RANK[b.kind] || a.at - b.at;

function windowViews(subscription: Subscription, row: ProviderLimits | null, now: number, cfg: LimitThresholds): WindowView[] {
  const view = row ? limitView(row, now, cfg) : null;
  return WINDOW_IDS.flatMap((id) => {
    if (row?.subscription && id === 'weekly_fable') return [];
    const listed = Boolean(row?.subscription) || subscription.windows.includes(id);
    const seen = view?.[METER[id]] ?? null;
    if (!listed && !seen?.known) return [];
    const meter: MeterView = seen ?? {
      absent: false, known: false, fill: 0, text: 'нет данных', tone: 'normal', stale: false, limited: false,
      reset: '', resetSpan: '', resetShort: '', resetLong: '', resetAt: Number.NaN, forecast: null, observedAt: Number.NaN
    };
    const state: WindowState = meter.absent ? 'absent' : !meter.known ? 'unknown' : meter.stale ? 'stale' : 'live';
    const tone: MeterTone = state !== 'live' ? 'normal' : meter.tone === 'normal' && meter.forecast?.before ? 'warning' : meter.tone;
    return [{ id, label: WINDOW_LABEL[id], short: WINDOW_SHORT[id], state, meter, tone }];
  });
}

/** Наименьший остаток; при равном — тот, чей сброс ближе. */
function tightest(windows: WindowView[]): WindowView | null {
  const reset = (item: WindowView) => (Number.isFinite(item.meter.resetAt) ? item.meter.resetAt : Number.POSITIVE_INFINITY);
  return windows
    .filter((item) => item.state === 'live')
    .toSorted((a, b) => a.meter.fill - b.meter.fill || reset(a) - reset(b))[0] ?? null;
}

function paymentOf(billing: ProviderBillingView | null, id: string) {
  const found = billing?.providers.find((item) => item.provider === id);
  if (!found || found.days_left == null || found.next_payment_on == null) return null;
  return { days: found.days_left, date: paymentDate(found.next_payment_on) };
}

function paymentText(days: number, date: string): string {
  if (days <= 0) return `сегодня, ${date}`;
  if (days === 1) return `завтра, ${date}`;
  return `через ${days} дн., ${date}`;
}

function logins(row: ProviderLimits): { machine?: string; at: number }[] {
  const machines = row.machine_credentials ?? [];
  const named = machines.length > 1;
  const list = machines.length
    ? machines.map((item) => ({ machine: named ? item.machine_name : undefined, expires: item.expires_at }))
    : [{ machine: undefined, expires: row.credential_expires_at }];
  return list.flatMap((item) => {
    const at = item.expires ? Date.parse(item.expires) : Number.NaN;
    return Number.isFinite(at) ? [{ machine: item.machine, at }] : [];
  });
}

function notesOf(pair: Pair, row: ProviderLimits | null, input: OverviewInput): Note[] {
  const { display, now } = input;
  const base = { subscription: pair.id, key: pair.key };
  const note = (kind: NoteKind, brief: string, tone: MeterTone, at: number): Note =>
    ({ ...base, kind, brief, text: `${pair.name}: ${brief}`, tone, at });
  const notes: Note[] = [];
  for (const item of pair.windows) {
    const forecast = item.meter.forecast;
    if (item.state !== 'live' || !forecast?.before) continue;
    const raw = row?.[item.id]?.forecast?.exhausts_at;
    notes.push(note('forecast', forecast.text, item.tone === 'danger' ? 'danger' : 'warning', raw ? Date.parse(raw) : now));
  }
  if (!row || pair.subscription || row.pairReload) return notes.sort(urgency);
  if (display.notes.login.enabled) {
    for (const login of logins(row)) {
      if (login.at - now > display.notes.login.days * DAY_MS) continue;
      const where = login.machine ? ` (${login.machine})` : '';
      const expired = login.at < now;
      const brief = expired ? `вход${where} закончился` : `вход${where} заканчивается ${fmt.shortDate(login.at)}`;
      notes.push(note('login', brief, expired ? 'danger' : 'warning', login.at));
    }
  }
  if (display.notes.credits.enabled) {
    for (const line of accountCreditLines(row, pair.name, now)) {
      // Двоеточие может быть и в своём названии: разделитель ищется после него.
      const brief = line.text.slice(line.text.indexOf(': ', pair.name.length) + 2);
      notes.push({ ...base, kind: 'credits', brief, text: line.text, tone: line.tone, at: now });
    }
  }
  return notes.sort(urgency);
}

function pairWarnings(pair: Pair, row: ProviderLimits | null, input: OverviewInput): WarningView[] {
  if (!row?.direct || !pair.poll) return [];
  const warnings: WarningView[] = [];
  const { poll } = pair;
  if (poll.failure) {
    const detail = [
      poll.failureTime ? `последняя ошибка ${poll.failureTime}` : '',
      poll.retryText
    ].filter(Boolean).join(' · ');
    warnings.push({
      key: `poll:${pair.key}`, subscription: pair.id, pairKey: pair.key, kind: 'poll',
      text: `${pair.name}: ошибка опроса — ${poll.failure}`, detail, tone: 'warning'
    });
  }
  if (directPollStale(poll, input.now, input.thresholds.stale_after_secs * 1000)) {
    warnings.push({
      key: `stale:${pair.key}`, subscription: pair.id, pairKey: pair.key, kind: 'stale',
      text: `${pair.name}: последний успешный запрос опроса устарел`,
      detail: poll.started ? `запрос начат ${poll.started}` : '', tone: 'warning'
    });
  }
  for (const item of pair.windows) {
    if (!item.meter.limited) continue;
    warnings.push({
      key: `window:${pair.key}:${item.id}`, subscription: pair.id, pairKey: pair.key, kind: 'window',
      text: `${pair.name}: ${item.label.toLocaleLowerCase('ru-RU')} ограничено провайдером`,
      detail: '', tone: 'danger'
    });
  }
  return warnings;
}

function summaryOf(main: Pair[], note: Note | null, partial: boolean): Summary | null {
  if (note) return { text: note.text, tone: note.tone };
  // Сначала тревожные, затем с меньшим остатком и близким сбросом.
  const closest = main.toSorted((a, b) =>
    Number(b.tone !== 'normal') - Number(a.tone !== 'normal')
    || a.tight!.meter.fill - b.tight!.meter.fill
    || a.tight!.meter.resetAt - b.tight!.meter.resetAt)[0];
  if (!closest) return null;
  const { meter } = closest.tight!;
  const reset = meter.resetShort;
  if (partial || closest.tone !== 'normal') {
    return { text: `${closest.name}: осталось ${meter.text}${reset ? ` · сброс через ${reset}` : ''}`, tone: closest.tone };
  }
  return { text: `Лимиты в норме · ближе всех ${closest.name}${reset ? `, сброс через ${reset}` : ''}`, tone: 'normal' };
}

// При смене режима первая же строка хаба вытесняет пробный замер той же пары целиком.
function trialRows(accounts: GoAccountView[], rows: ProviderLimits[]): ProviderLimits[] {
  const known = new Set(rows.filter(row => row.provider === 'opencode').map(accountOf));
  function window(value: NonNullable<GoAccountView['windows']>['monthly']) {
    return value ? { ...value, resets_at: value.resets_at ?? null } : null;
  }
  return accounts.flatMap(({ account, windows }) => {
    if (!windows || known.has(account)) return [];
    known.add(account);
    return [{
      provider: 'opencode', account, weekly_reserve_active: false,
      five_hour: window(windows.five_hour), weekly: window(windows.weekly), monthly: window(windows.monthly)
    }];
  });
}

export function buildOverview(input: OverviewInput): Overview {
  const { registry, limits, billing, thresholds, display, now } = input;
  const known = new Set(registry.map((item) => item.id));
  const rows = limits.filter((row) => known.has(row.provider));
  const trials = known.has('opencode') && input.trials?.length ? trialRows(input.trials, rows) : [];
  rows.push(...trials);
  const multi = multiAccountProviders(rows);
  const subscriptions = orderedSubscriptions(registry, display);
  const rowOf = new Map<string, ProviderLimits>();
  const machineList = input.machines ? [...input.machines] : [];
  const missingMachines = goMissingMachines(machineList);
  const catalog = catalogWarnings(machineList);
  const warnings: WarningView[] = [];
  const seenWarnings = new Set<string>();
  const addWarning = (warning: WarningView | null) => {
    if (!warning || seenWarnings.has(warning.key)) return;
    seenWarnings.add(warning.key);
    warnings.push(warning);
  };

  const pairs = subscriptions.flatMap((subscription) => {
    const payment = subscription.billing ? paymentOf(billing, subscription.id) : null;
    const statusLabel = displayName(subscription, display.names, subscriptionPlan(rows, subscription.id));
    const own: (ProviderLimits | null)[] = rows
      .filter((row) => row.provider === subscription.id)
      .toSorted((a, b) => accountRank(a).localeCompare(accountRank(b)));
    // Подписка без строки лимитов нужна листу и заметкам, только когда о ней есть что сказать.
    if (!own.length && payment) own.push(null);
    let catalogAttached = false;
    const built = own.map((row): Pair => {
      const key = limitKey(subscription.id, row?.account);
      const account = accountOf(row ?? {});
      const suffix = multi.has(subscription.id) ? ` · ${account}` : '';
      const reading = row ? goSubscription(row, now) : null;
      const hiddenReading = Boolean(reading || row?.pairReload);
      const trial = row !== null && trials.includes(row);
      const name = trial ? `Go · ${account} · пробный замер` : reading?.label ?? `${displayName(subscription, display.names, row?.plan)}${suffix}`;
      const windows = windowViews(subscription, row, now, thresholds);
      const tight = tightest(windows);
      const seen = windows.map((item) => item.meter.observedAt).filter((stamp) => Number.isFinite(stamp));
      const observedAt = reading?.observed ? Date.parse(row?.subscription?.observed_at ?? '') : 0;
      const updatedAt = observedAt || (seen.length ? Math.max(...seen) : 0);
      if (row) rowOf.set(key, row);
      const attachCatalog = subscription.id === 'opencode' && !reading && !catalogAttached;
      if (attachCatalog) catalogAttached = true;
      return {
        key,
        id: subscription.id,
        account,
        name,
        trial,
        vendor: subscription.vendor,
        hidden: display.hidden.includes(subscription.id),
        windows,
        hasData: tight !== null,
        stale: tight === null && windows.some((item) => item.state === 'stale'),
        tight,
        tone: tight?.tone ?? 'normal',
        reserve: !hiddenReading && (row?.weekly_reserve_active ?? false),
        estimated: !hiddenReading && row?.data_confidence === 'estimated',
        status: statusBadge(subscription.id, row?.status),
        consoleStatus: subscription.id === 'opencode' ? consoleBadge(row?.status) : null,
        catalogWarnings: attachCatalog ? missingMachines : [],
        notes: [],
        credentials: row && !hiddenReading ? accountCredentialLines(row, name, now) : [],
        credits: row && !hiddenReading ? accountCreditEntries(row) : [],
        payment: null,
        updated: updatedAt ? `обновлено ${dayClock(updatedAt, now)}` : '',
        updatedAt,
        poll: hiddenReading ? null : directPollView(row?.direct, now),
        subscription: reading,
        reloadMessage: row ? pendingPairText(row) : ''
      };
    });
    for (const pair of built) {
      const row = rowOf.get(pair.key) ?? null;
      pair.notes = notesOf(pair, row, input);
      for (const warning of pairWarnings(pair, row, input)) addWarning(warning);
      addWarning(consoleWarning(pair.id, statusLabel, row?.status));
      if ((pair.poll?.failure || pair.subscription?.failure || pair.reloadMessage || pair.stale
        || directPollStale(pair.poll, now, thresholds.stale_after_secs * 1000)) && pair.tone === 'normal') {
        pair.tone = 'warning';
      }
    }
    const payer = built.find((pair) => pair.hasData) ?? built[0];
    if (payer && payment) {
      payer.payment = { text: paymentText(payment.days, payment.date), tone: payment.days <= display.notes.payment.days ? 'warning' : 'normal' };
      if (display.notes.payment.enabled && payment.days <= display.notes.payment.days) {
        const brief = paymentMarker(payment.days);
        // Оплата одна на подписку: имя без учётной записи, тариф — у пары, которая её несёт.
        const name = displayName(subscription, display.names, rowOf.get(payer.key)?.plan);
        payer.notes = [...payer.notes, {
          kind: 'payment' as const, subscription: subscription.id, key: payer.key, brief, text: `${name}: ${brief}`,
          tone: 'warning' as const, at: now + payment.days * DAY_MS
        }].sort(urgency);
      }
    }
    return built;
  });
  for (const warning of catalog) addWarning(warning);

  const open = pairs.filter((pair) => !pair.hidden);
  // Старый общий счётчик остаётся в подробностях, если на главной есть раздельные замеры.
  const split = open.filter(pair => pair.trial && pair.hasData).length > 1;
  const main = open.filter(pair => {
    if (split && pair.key === 'opencode' && !pair.subscription && !pair.reloadMessage) return false;
    return pair.hasData || pair.subscription || pair.reloadMessage;
  });
  const legacy = main.filter((pair) => pair.hasData && !pair.subscription);
  const notes = open.flatMap((pair) => pair.notes).sort(urgency);
  const shown = new Set(main.map((pair) => pair.id));
  const note = notes.find((item) => !rowOf.get(item.key)?.subscription) ?? null;
  const updatedAt = Math.max(0, ...pairs.map((pair) => pair.updatedAt));
  return {
    pairs,
    main,
    note,
    orphanNotes: notes.filter((item) => !shown.has(item.subscription)),
    summary: summaryOf(legacy, note, legacy.length !== main.length),
    warnings,
    updated: updatedAt ? `обновлено ${dayClock(updatedAt, now)}` : '',
    updatedAt
  };
}

/** Два окна карточки: первые по порядку, самое тесное среди них всегда. */
export function cardWindows(pair: Pair): WindowView[] {
  if (pair.subscription) return pair.windows;
  const present = pair.windows.filter((item) => item.state === 'live' || item.state === 'stale');
  const picked = present.slice(0, 2);
  if (pair.tight && !picked.some((item) => item.id === pair.tight!.id)) picked.splice(picked.length - 1, 1, pair.tight);
  return picked;
}

/** Пары и предупреждения для листа, который открыт с главного экрана. */
export function limitsSheet(view: Overview, open: string) {
  const single = open !== 'all';
  const pairs = single ? view.pairs.filter((pair) => pair.key === open) : view.pairs;
  const target = single ? pairs[0] : undefined;
  const warnings = single ? view.warnings.filter((warning) => warning.pairKey === open
    || (!warning.pairKey && warning.subscription === target?.id
      && (warning.kind !== 'catalog' || (!target?.subscription && !target?.reloadMessage)))) : view.warnings;
  return { single, pairs, warnings,
    updated: single ? target?.updated ?? '' : view.updated,
    updatedAt: single ? target?.updatedAt ?? 0 : view.updatedAt,
  };
}
