import { modelLabel, providerLabel } from '#lib/format/labels.js';
import { fmt } from '#lib/format/ru.js';
import {
  OPENAI_BILLING_URL,
  codexDiagnosis,
  providerApiError,
  providerOf,
  type GoLimitReset,
  type GoLimitWindow,
  type ProviderApiError,
  type ProviderId
} from '#lib/timeline/apiError.js';
import { SESSION_STATE_WORD, windowLabel } from '#lib/timeline/hubEvent.js';
import type { InputOrigin } from '#lib/stores/inputs.js';
import type { IconName } from '#lib/ui/icons.js';

export type SystemTone = 'neutral' | 'warning' | 'danger';
export type SystemFact = { label: string; value: string };
export type SystemRow = { title: string; value?: string; href?: string };
export type SystemAction =
  | { kind: 'link'; label: string; href: string; external?: boolean }
  | { kind: 'compact'; label: string };

/** Общий вид служебного пузыря: заголовок, причина, факты, строки и свёрнутый текст. */
export type SystemView = {
  kind: 'alarm' | 'machine' | 'context' | 'limit_resumed' | 'quota_paused' | 'quota_note' | 'api_error';
  icon: IconName;
  title: string;
  titleHref?: string;
  tone: SystemTone;
  reason?: string;
  facts: SystemFact[];
  rows: SystemRow[];
  note?: string;
  action?: SystemAction;
  /** Подпись кнопки свёрнутого текста; у ошибки API это «Подробнее». */
  foldLabel?: string;
  /** Текст показывается как есть: разметка провайдера не разбирается. */
  plain?: boolean;
  /** Полный текст, который получил агент. */
  text: string;
};

/** Ввод другой сессии: бриф запуска или сообщение; рисуется на стороне агента. */
export type SessionMessageView = {
  kind: 'message' | 'spawn';
  title: string;
  model: string | null;
  href: string | null;
  body: string;
  /** Бриф запуска сворачивается по высоте: тело бывает длинным. */
  foldable: boolean;
};

type CompactCondition = {
  kind?: string;
  at?: string | null;
  session_ids?: string[] | null;
  states?: string[] | null;
  all?: boolean | null;
  provider?: string | null;
  window?: string | null;
  path?: string | null;
};

type AlarmSession = { id: string; title?: string | null; state?: string | null };

type AlarmFacts = {
  alarm_id?: string | null;
  alarm_key?: string | null;
  fired_reason?: string | null;
  alarm_path?: string | null;
  alarm_size?: number | null;
  armed_at?: string | null;
  condition?: unknown;
  note?: string | null;
  sessions?: AlarmSession[] | null;
  alarms?: AlarmFacts[] | null;
};

type MachineDetails = {
  free_gb?: number | null;
  free_pct?: number | null;
  hotspots?: {
    path?: string | null;
    bytes?: number | null;
    incremental_bytes?: number | null;
    newest_at?: string | null;
    title?: string | null;
  }[] | null;
  available_bytes?: number | null;
  total_bytes?: number | null;
  heaviest?: { title?: string | null; execution_id?: string | null; rss_bytes?: number | null }[] | null;
  leaked?: { comm?: string | null; title?: string | null; execution_id?: string | null; rss_bytes?: number | null }[] | null;
  lease_kind?: string | null;
  holder?: string | null;
  holder_title?: string | null;
  conversation_id?: string | null;
  execution_id?: string | null;
  held_minutes?: number | null;
};

const MACHINE_TITLES: Record<string, string> = {
  machine_disk_low: 'мало места',
  machine_disk_critical: 'критически мало места',
  machine_mem_low: 'мало памяти',
  machine_processes_leaked: 'остались процессы',
  lease_long_hold: 'аренда занята долго'
};

function stamp(value: string | null | undefined): number | null {
  if (!value) return null;
  const ts = Date.parse(value);
  return Number.isFinite(ts) ? ts : null;
}

function finite(value: unknown): number | null {
  return typeof value === 'number' && Number.isFinite(value) ? value : null;
}

function plural(count: number, forms: [string, string, string]): string {
  return `${count} ${fmt.plural(count, forms)}`;
}

function alarmName(key: string | null | undefined): string {
  return key ? `Будильник «${key}»` : 'Будильник';
}

/** Причина срабатывания по структуре; старый ввод без неё сюда не попадает. */
function alarmReason(alarm: AlarmFacts): { reason: string; tone: SystemTone } {
  if (alarm.fired_reason === 'timed_out')
    return { reason: 'Истёк срок ожидания', tone: 'warning' };
  const condition = (alarm.condition ?? {}) as CompactCondition;
  if (condition.kind === 'at') return { reason: 'Пора', tone: 'neutral' };
  if (condition.kind === 'file' && alarm.alarm_path) {
    const size = alarm.alarm_size != null ? ` (${fmt.bytes(alarm.alarm_size)})` : '';
    return { reason: `Появился файл ${alarm.alarm_path}${size}`, tone: 'neutral' };
  }
  if (condition.kind === 'limit_reset') return { reason: 'Лимит сброшен', tone: 'neutral' };
  if (condition.kind === 'session_state' || condition.kind === 'machine' || condition.kind === 'file')
    return { reason: 'Условие выполнено', tone: 'neutral' };
  switch (alarm.fired_reason) {
    case 'condition':
      return { reason: 'Условие выполнено', tone: 'neutral' };
    case 'by_clock':
      return { reason: 'Лимит сброшен', tone: 'neutral' };
    default:
      return { reason: 'Сработал', tone: 'neutral' };
  }
}

function alarmFacts(alarm: AlarmFacts, createdAt: number | null, now: number): SystemFact[] {
  const facts: SystemFact[] = [];
  const armed = stamp(alarm.armed_at);
  if (armed !== null) {
    const waited =
      createdAt !== null && createdAt > armed
        ? ` · ждал ${fmt.durationCoarse(createdAt - armed)}`
        : '';
    facts.push({ label: 'Поставлен', value: `${fmt.messageTime(armed, now)}${waited}` });
  }
  return facts;
}

function alarmSessionRows(alarm: AlarmFacts): SystemRow[] {
  return (alarm.sessions ?? []).map((session) => ({
    title: session.title?.trim() || 'Сессия',
    value: (session.state && SESSION_STATE_WORD[session.state]) || session.state || '',
    href: `/c/${session.id}`
  }));
}

/** Сработавший будильник: одиночный или пачка. Старый ввод без новых полей — `null`. */
export function alarmView(
  origin: InputOrigin | null | undefined,
  text: string,
  createdAt: number | null,
  now: number = Date.now()
): SystemView | null {
  if (origin?.kind !== 'alarm') return null;
  const event = origin.event as (InputOrigin['event'] & AlarmFacts) | null | undefined;
  if (!event) return null;
  const batch =
    Array.isArray(event.alarms) && event.alarms.length > 1
      ? (event.alarms as AlarmFacts[])
      : null;
  if (batch) {
    const rows = batch.map((alarm) => ({
      title: alarmName(alarm.alarm_key),
      value: alarmReason(alarm).reason
    }));
    return {
      kind: 'alarm',
      icon: 'alarm',
      title: `Сработало ${plural(batch.length, ['будильник', 'будильника', 'будильников'])}`,
      tone: batch.some((alarm) => alarmReason(alarm).tone === 'warning') ? 'warning' : 'neutral',
      facts: [],
      rows,
      text
    };
  }
  if (!event.armed_at && !event.condition) return null;
  const reason = alarmReason(event);
  const note = event.note?.trim() || undefined;
  return {
    kind: 'alarm',
    icon: 'alarm',
    title: alarmName(event.alarm_key),
    tone: reason.tone,
    reason: reason.reason,
    facts: alarmFacts(event, createdAt, now),
    rows: alarmSessionRows(event),
    note,
    text
  };
}

/** Предупреждение сторожа машины: числа уже в `details`, английский текст не читается. */
export function machineView(
  origin: InputOrigin | null | undefined,
  text: string
): SystemView | null {
  const event = origin?.event;
  const kind = event?.kind;
  if (!event || !kind || !(kind in MACHINE_TITLES)) return null;
  const details = event.details as MachineDetails | null | undefined;
  if (!details) return null;
  const name = event.machine_name?.trim();
  const facts: SystemFact[] = [];
  const rows: SystemRow[] = [];
  let tone: SystemTone = 'neutral';
  if (kind === 'machine_disk_low' || kind === 'machine_disk_critical') {
    const free = finite(details.free_gb);
    const pct = finite(details.free_pct);
    if (free !== null || pct !== null) {
      // Хаб отдаёт округлённые гигабайты; в пузыре все размеры — двоичные, как у `fmt.bytes`.
      const parts = [free !== null ? fmt.bytes(free * 1e9) : '', pct !== null ? `(${fmt.number(pct)} %)` : ''];
      facts.push({ label: 'Свободно', value: parts.filter(Boolean).join(' ') });
    }
    for (const spot of (details.hotspots ?? []).slice(0, 5)) {
      const path = spot.path?.trim();
      if (!path) continue;
      rows.push({
        title: spot.title?.trim() ? `worktree «${spot.title.trim()}» ${path}` : path,
        value: finite(spot.bytes) !== null ? fmt.bytes(spot.bytes as number) : ''
      });
    }
    if (kind === 'machine_disk_critical') tone = 'warning';
  } else if (kind === 'machine_mem_low') {
    const available = finite(details.available_bytes);
    const total = finite(details.total_bytes);
    if (available !== null && total !== null)
      facts.push({ label: 'Память', value: `${fmt.bytes(available)} из ${fmt.bytes(total)}` });
    for (const entry of (details.heaviest ?? []).slice(0, 5)) {
      const title = entry.title?.trim() || `execution ${entry.execution_id ?? ''}`.trim();
      if (title)
        rows.push({
          title,
          value: finite(entry.rss_bytes) !== null ? fmt.bytes(entry.rss_bytes as number) : ''
        });
    }
    tone = 'warning';
  } else if (kind === 'machine_processes_leaked') {
    for (const entry of (details.leaked ?? []).slice(0, 5)) {
      const title = entry.title?.trim()
        ? `${entry.comm ?? 'процесс'} · «${entry.title.trim()}»`
        : (entry.comm ?? 'процесс');
      rows.push({
        title,
        value: finite(entry.rss_bytes) !== null ? fmt.bytes(entry.rss_bytes as number) : ''
      });
    }
  } else {
    const holder =
      details.holder === 'owner'
        ? 'терминал владельца'
        : details.holder_title?.trim()
          ? `сессия «${details.holder_title.trim()}»`
          : details.execution_id
            ? `execution ${details.execution_id}`
            : '';
    if (holder) facts.push({ label: 'Держатель', value: holder });
    if (details.lease_kind)
      facts.push({ label: 'Аренда', value: details.lease_kind === 'gate' ? 'gate' : 'build' });
    const held = finite(details.held_minutes);
    if (held !== null) facts.push({ label: 'Держит', value: `${fmt.number(held)} мин` });
  }
  return {
    kind: 'machine',
    icon: 'server',
    title: name ? `Машина ${name}: ${MACHINE_TITLES[kind]}` : `Машина: ${MACHINE_TITLES[kind]}`,
    tone,
    facts,
    rows,
    action: { kind: 'link', label: 'Открыть машины', href: '/machines' },
    text
  };
}

/** Заполнение контекста: действие сжатия доступно только своей сессии. */
export function contextView(
  origin: InputOrigin | null | undefined,
  text: string,
  conversationId: string | null
): SystemView | null {
  const event = origin?.event;
  if (event?.kind !== 'context_high') return null;
  const percent = Number.parseInt(event.detail ?? '', 10);
  if (!Number.isFinite(percent)) return null;
  const own = conversationId !== null && event.session_id === conversationId;
  return {
    kind: 'context',
    icon: 'gauge',
    title: `Контекст заполнен на ${percent} %`,
    tone: percent >= 90 ? 'warning' : 'neutral',
    facts: [],
    rows: [],
    action: own ? { kind: 'compact', label: 'Сжать контекст' } : undefined,
    text
  };
}

function providerName(value: string | null | undefined): string {
  return value ? providerLabel(value) : '';
}

/** Сброс лимита, пауза делегата и заметка о застрявшем делегате. */
export function limitView(
  origin: InputOrigin | null | undefined,
  text: string,
  now: number = Date.now()
): SystemView | null {
  const event = origin?.event;
  if (!event) return null;
  if (event.kind === 'limit_resumed') {
    const provider = providerName(event.provider);
    const facts: SystemFact[] = [];
    if (event.window) facts.push({ label: 'Окно', value: windowLabel(event.window) });
    const reset = stamp(event.resets_at ?? event.until);
    if (reset !== null) facts.push({ label: 'Сброс', value: fmt.whenTime(reset, now) });
    return {
      kind: 'limit_resumed',
      icon: 'hourglass',
      title: provider ? `Лимит ${provider} сброшен — продолжаю` : 'Лимит сброшен — продолжаю',
      tone: 'neutral',
      facts,
      rows: [],
      text
    };
  }
  if (event.kind !== 'quota_paused') return null;
  const title = origin?.title?.trim() || 'помощник';
  const href = event.session_id ? `/c/${event.session_id}` : null;
  if (event.reason === 'no_live_execution') {
    return {
      kind: 'quota_note',
      icon: 'hourglass',
      title: `Лимит сброшен, но «${title}» сам не продолжит`,
      titleHref: href ?? undefined,
      tone: 'neutral',
      reason: 'Отправьте ему сообщение или остановите',
      facts: [],
      rows: [],
      text
    };
  }
  const provider = providerName(event.provider);
  const window = event.window ? windowLabel(event.window) : null;
  const base = `Помощник «${title}» упёрся в лимит${provider ? ` ${provider}` : ''}${window ? ` (${window})` : ''}`;
  const reset = stamp(event.resets_at ?? event.until);
  return {
    kind: 'quota_paused',
    icon: 'hourglass',
    title: reset !== null ? `${base} · сброс ${fmt.whenTime(reset, now)}` : base,
    titleHref: href ?? undefined,
    tone: 'neutral',
    facts: [],
    rows: [],
    text
  };
}

const API_PROVIDER_NAME: Record<ProviderId, string> = {
  claude: 'Claude',
  codex: 'Codex',
  opencode: 'OpenCode'
};

/** Заголовок отказа Pi по лимиту OpenCode Go: окно называется только явно известное. */
function goLimitTitle(window: GoLimitWindow | null): string {
  switch (window) {
    case 'weekly':
      return 'Недельный лимит OpenCode Go исчерпан';
    case 'monthly':
      return 'Месячный лимит OpenCode Go исчерпан';
    case 'five_hour':
      return 'Пятичасовой лимит OpenCode Go исчерпан';
    default:
      return 'Лимит OpenCode Go исчерпан';
  }
}

/** Исторический срок из ответа Pi, без пересчёта по текущему времени. */
function goResetText(reset: GoLimitReset): string {
  const parts: string[] = [];
  if (reset.days) parts.push(`${reset.days} дн`);
  if (reset.hours) parts.push(`${reset.hours} ч`);
  if (reset.minutes) parts.push(`${reset.minutes} мин`);
  return parts.join(' ');
}

/** Заголовок ошибки API: провайдер и вид отказа, без подробностей текста. */
function apiErrorTitle(error: ProviderApiError): string {
  if (error.kind === 'opencode_go_limit') return goLimitTitle(error.goLimit?.window ?? null);
  const name = error.provider ? API_PROVIDER_NAME[error.provider] : 'Провайдер';
  switch (error.kind) {
    case 'account':
      if (error.status === 403)
        return error.href ? `${name}: аккаунт требует проверки` : `${name}: нет доступа к аккаунту`;
      return `${name}: нужен повторный вход`;
    case 'region':
      return `${name}: модель недоступна в регионе`;
    case 'account_disabled':
      return `${name}: организация отключена`;
    case 'billing':
      return `${name}: подписка не оплачена`;
    case 'openrouter_credits':
      return 'OpenRouter: недостаточно кредитов для этого запроса';
    case 'openai_balance':
      return 'OpenAI API: закончились средства';
    case 'balance_depleted':
      return 'Закончились средства API';
    case 'rate_limit':
      return `${name}: слишком много запросов`;
    case 'overloaded':
      return `${name} перегружен`;
    case 'server':
      return `${name}: ошибка на стороне провайдера`;
    default:
      return error.status !== null
        ? `${name}: ошибка API ${error.status >= 500 ? '5xx' : '4xx'}`
        : `${name}: ошибка API`;
  }
}

/** Что значит отказ и что делать: только то, что продукт действительно делает. */
function apiErrorReason(error: ProviderApiError): string {
  switch (error.kind) {
    case 'account':
      if (error.status === 403)
        return error.href
          ? 'Провайдер не отвечает этому аккаунту, пока он не пройдёт проверку. После проверки отправьте сообщение снова.'
          : 'Провайдер не дал доступ к аккаунту. Проверьте вход и права аккаунта.';
      return 'Нужно войти заново на машине, затем отправить сообщение снова.';
    case 'region':
      return error.provider === 'opencode'
        ? 'OpenCode не даёт эту модель в регионе, выбранном в настройках аккаунта. Вход заново не поможет: выберите другую модель или смените регион в настройках OpenCode, затем отправьте сообщение снова.'
        : 'Провайдер не даёт эту модель в вашем регионе. Вход заново не поможет: выберите другую модель, затем отправьте сообщение снова.';
    case 'account_disabled':
      return 'Провайдер отключил организацию или аккаунт. Вход заново не поможет: нужна апелляция у провайдера.';
    case 'billing':
      return 'Подписка или оплата приостановлены. Вход заново не поможет: продлите подписку у провайдера.';
    case 'openrouter_credits':
      return 'Уменьшите maxTokens для этой модели или пополните баланс, затем отправьте сообщение снова. Если лимит уже изменён, проверьте, что сессия Pi использует новое значение.';
    case 'openai_balance':
      return 'Пополните баланс OpenAI API или выберите другую модель. Затем отправьте сообщение снова.';
    case 'balance_depleted':
      return 'Пополните баланс провайдера API или выберите другую модель. Затем отправьте сообщение снова.';
    case 'opencode_go_limit': {
      const reset = error.goLimit?.reset;
      if (reset) return `На момент ответа до сброса оставалось ${goResetText(reset)}.`;
      return 'Pi сообщил об исчерпании лимита OpenCode Go. Отправьте сообщение снова позже.';
    }
    case 'rate_limit':
      return 'Провайдер ограничил частоту запросов. Повторите запрос позже.';
    case 'overloaded':
      return 'Сервер провайдера перегружен. Повторите запрос позже.';
    case 'server':
      return 'Провайдер ответил ошибкой на своей стороне. Повторите запрос позже.';
    default:
      return 'Провайдер отклонил запрос. Подробности — в тексте ошибки.';
  }
}

/** Группированное число токенов для фактов карточки. */
function tokenCount(value: number | null | undefined): string | null {
  if (value == null) return null;
  return `${fmt.tokens(value)} ${fmt.plural(value, ['токен', 'токена', 'токенов'])}`;
}

/**
 * Ошибка API провайдера отдельным служебным пузырём. Пустой — обычное уведомление
 * (отказ инструмента, ошибка адаптера или воркера) остаётся в карточке ответа.
 */
export function apiErrorView(
  block: { kind: string; text: string; summary?: string | null },
  harness?: { id?: string; provider?: string } | null
): SystemView | null {
  if (block.kind !== 'error') return null;
  const provider = providerOf(harness);
  const diagnosis = codexDiagnosis(block, provider);
  if (diagnosis) {
    return {
      kind: 'api_error',
      icon: 'warning',
      title: diagnosis.title,
      tone: 'danger',
      facts: [],
      rows: [],
      foldLabel: 'Подробнее',
      plain: true,
      text: diagnosis.details
    };
  }
  const error = providerApiError(block.text, provider);
  if (!error) return null;
  const facts: SystemFact[] = [];
  if (error.kind === 'openrouter_credits' && error.limits) {
    const requested = tokenCount(error.limits.requested);
    if (requested) facts.push({ label: 'Запрошенный лимит ответа', value: requested });
    const covered = tokenCount(error.limits.covered);
    if (covered) facts.push({ label: 'По оценке OpenRouter хватит на', value: covered });
  }
  return {
    kind: 'api_error',
    icon: 'warning',
    title: apiErrorTitle(error),
    tone:
      error.kind === 'rate_limit' ||
      error.kind === 'overloaded' ||
      error.kind === 'opencode_go_limit'
        ? 'warning'
        : 'danger',
    reason: apiErrorReason(error),
    facts,
    rows: [],
    action:
      error.kind === 'openrouter_credits'
        ? {
            kind: 'link',
            label: 'Баланс OpenRouter',
            href: 'https://openrouter.ai/settings/credits',
            external: true
          }
        : error.kind === 'openai_balance'
          ? {
              kind: 'link',
              label: 'Открыть баланс OpenAI',
              href: OPENAI_BILLING_URL,
              external: true
            }
          : error.kind === 'balance_depleted' || error.kind === 'opencode_go_limit'
            ? undefined
            : error.href
              ? {
                  kind: 'link',
                  label: 'Открыть страницу провайдера',
                  href: error.href,
                  external: true
                }
              : undefined,
    foldLabel: 'Подробнее',
    plain: true,
    text: error.text
  };
}

function withoutServiceHeader(text: string): string {
  const [head, ...rest] = text.split('\n\n');
  return head?.startsWith('[canterlot]') && rest.length > 0 ? rest.join('\n\n') : text;
}

/** Сообщение или бриф от другой сессии: заголовок, модель, ссылка и тело. */
export function sessionMessageView(
  origin: InputOrigin | null | undefined,
  text: string
): SessionMessageView | null {
  if (origin?.kind !== 'message' && origin?.kind !== 'spawn') return null;
  const deleted = origin.sender_deleted === true;
  const title = origin.title?.trim();
  const name = title || (deleted ? 'удалённая сессия' : 'сессия');
  const heading =
    origin.kind === 'spawn'
      ? `Задание от сессии «${name}»`
      : deleted && !title
        ? 'Сессия удалена'
        : `Сессия «${name}»`;
  const body = withoutServiceHeader(text);
  return {
    kind: origin.kind,
    title: heading,
    model: deleted ? null : origin.model?.trim() ? modelLabel(origin.model.trim()) : null,
    href: deleted || !origin.from ? null : `/c/${origin.from}`,
    body,
    foldable: origin.kind === 'spawn'
  };
}
