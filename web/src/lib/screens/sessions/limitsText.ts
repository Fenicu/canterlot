import { goSubscription, pendingPairText, type GoSubscriptionView } from "#lib/limits/goSubscription.js";
import { directPollView, type PairPoll } from "#lib/limits/direct.js";
import {
  accountRank,
  accountCreditEntries,
  accountCreditLines,
  accountCredentialLines,
  accountLabel,
  accountOf,
  dayClock,
  limitKey,
  limitView,
  multiAccountProviders,
  statusBadge,
  consoleBadge,
  type ConsoleBadge,
  type CredentialLine,
  type CreditEntry,
  type CreditsLine,
  type LimitThresholds,
  type StatusBadge,
  type MeterView,
  type ProviderLimits,
} from "#lib/stores/limits.js";

export interface LimitRow {
  provider: string;
  /** Учётная запись лимитов; `owner` по умолчанию. */
  account: string;
  /** Ключ строки: пара (провайдер, учётная запись), у `owner` — сам провайдер. */
  key: string;
  /** У провайдера несколько учётных записей: имя записи стоит в подписи и в `data-account`. */
  named: boolean;
  label: string;
  five: MeterView;
  week: MeterView;
  /** Недельная квота Fable есть только у Claude и может отсутствовать в старых данных. */
  fable: MeterView | null;
  /** Месячное окно есть не у всех провайдеров и может отсутствовать в старых данных. */
  month: MeterView | null;
  /** Хаб не знает ни одного окна: строка сводится к «нет данных». */
  empty: boolean;
  /** Провайдер на недельном резерве: это дополнение к остаткам, а не замена им. */
  reserve: boolean;
  /** Показание выведено из локальных журналов, а не получено от провайдера. */
  estimated: boolean;
  /** Статус провайдера словом, когда он не в порядке; иначе `null`. */
  status: StatusBadge | null;
  /** Отдельный сбой Console API у OpenCode; поколение Go остаётся в `status`. */
  consoleStatus: ConsoleBadge | null;
  /** Конец входа по машинам: строка на машину с известной датой; у одной машины без её имени. */
  credentials: CredentialLine[];
  /** Сбросы лимитов по машинам; пусто — их нет или воркер о них молчит. */
  creditLines: CreditsLine[];
  /** Каждый сброс со сроком: полный экран лимитов перечисляет их поимённо. */
  creditList: CreditEntry[];
  /** Прямой опрос OpenCode Go: опросчик, потребители, возраст и сбой; `null` у прежнего канала. */
  poll: PairPoll | null;
  subscription: GoSubscriptionView | null;
  reloadMessage: string;
}

export interface LimitStrip {
  rows: LimitRow[];
  tone: "default" | "warning" | "danger" | "reserve";
  /** «обновлено 17:44»: время самого свежего показания любого окна. */
  updated: string;
  /** То же время числом для сравнения; 0, пока показаний нет. */
  updatedAt: number;
}

const TONE_RANK = { default: 0, warning: 1, danger: 2, reserve: 3 } as const;

/** У провайдера есть хоть одно окно лимита. */
export function hasWindows(provider: ProviderLimits): boolean {
  return Boolean(provider.five_hour || provider.weekly || provider.weekly_fable || provider.monthly);
}

export function limitStrip(
  providers: ProviderLimits[],
  now: number,
  cfg: LimitThresholds,
  opts: { prefer?: string } = {},
): LimitStrip {
  // У Pi нет понятия лимитов: его строка без единого окна не показывается, иначе она
  // вечно говорила бы «нет данных»; с первым окном строка вернётся. То же правило у хаба.
  const visible = providers.filter((provider) => provider.provider !== "pi" || hasWindows(provider));
  const multi = multiAccountProviders(visible);
  // Записи одного провайдера идут подряд: сначала `owner`, затем остальные по имени.
  const ordered = visible.toSorted(
    (a, b) =>
      providerRank(a.provider, opts.prefer) - providerRank(b.provider, opts.prefer) ||
      accountRank(a).localeCompare(accountRank(b)),
  );
  const views = ordered.map((provider) => ({
    provider,
    view: limitView(provider, now, cfg),
  }));
  let tone: LimitStrip["tone"] = "default";
  for (const { provider, view } of views) {
    const started = !provider.subscription && provider.direct?.started_at ? Date.parse(provider.direct.started_at) : Number.NaN;
    const unhealthy = (provider.subscription
      ? Boolean(provider.pairReload || provider.subscription.last_failure || !provider.subscription.source_available || view.stale)
      : Boolean(provider.direct?.last_failure))
      || (Number.isFinite(started) && now - started > cfg.stale_after_secs * 1000);
    const effective = unhealthy && view.tone === "default" ? "warning" : view.tone;
    if (TONE_RANK[effective] > TONE_RANK[tone]) tone = effective;
  }
  const seen = views
    .flatMap(({ provider, view }) => provider.subscription
      ? provider.pairReload ? [] : [Date.parse(provider.subscription.observed_at ?? "")]
      : [view.five.observedAt, view.week.observedAt, view.fable?.observedAt ?? Number.NaN])
    .filter((stamp) => Number.isFinite(stamp));
  const latest = seen.length ? Math.max(...seen) : 0;
  const consoleShown = new Set<string>();
  return {
    rows: views.map(({ provider, view }) => {
      // Console API общий на провайдера: у нескольких учётных записей строка одна.
      const consoleStatus = provider.provider === "opencode" && !consoleShown.has(provider.provider)
        ? consoleBadge(provider.status)
        : null;
      if (consoleStatus) consoleShown.add(provider.provider);
      return limitRow(provider, view, multi, now, consoleStatus);
    }),
    tone,
    updated: latest ? `обновлено ${dayClock(latest, now)}` : "",
    updatedAt: latest,
  };
}

function limitRow(
  provider: ProviderLimits,
  view: ReturnType<typeof limitView>,
  multi: ReadonlySet<string>,
  now: number,
  consoleStatus: ConsoleBadge | null,
): LimitRow {
  const subscription = goSubscription(provider, now);
  const hiddenReading = Boolean(subscription || provider.pairReload);
  const label = subscription?.label ?? accountLabel(provider.provider, provider.account, multi);
  return {
    provider: provider.provider,
    account: accountOf(provider),
    key: limitKey(provider.provider, provider.account),
    named: Boolean(subscription) || multi.has(provider.provider),
    label,
    five: view.five,
    week: view.week,
    fable: view.fable,
    month: view.month,
    empty: hiddenReading ? !view.five.known && !view.week.known && !view.month?.known : !hasWindows(provider),
    reserve: !hiddenReading && provider.weekly_reserve_active,
    estimated: !hiddenReading && provider.data_confidence === "estimated",
    status: statusBadge(provider.provider, provider.status),
    consoleStatus,
    credentials: hiddenReading ? [] : accountCredentialLines(provider, label, now),
    creditLines: hiddenReading ? [] : accountCreditLines(provider, label, now),
    creditList: hiddenReading ? [] : accountCreditEntries(provider),
    poll: hiddenReading ? null : directPollView(provider.direct, now),
    subscription,
    reloadMessage: pendingPairText(provider),
  };
}

/** Порядок провайдеров: выбранный, затем Claude, Codex и остальные. */
export function providerRank(provider: string, prefer?: string): number {
  if (prefer && provider === prefer) return 0;
  if (provider === "claude") return 1;
  if (provider === "codex") return 2;
  return 3;
}
