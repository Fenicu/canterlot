import { dayClock, type GoDirectPoll, type GoPollFailure } from '#lib/stores/limits.js';

export interface PollConsumer {
  machine: string;
  harness: string;
  label: string;
}

/** Прямой опрос пары для карточки и листа подробностей. */
export interface PairPoll {
  poller: string | null;
  consumers: PollConsumer[];
  /** Начало последнего успешного запроса по часам хаба — база свежести, как в допуске. */
  startedAt: number;
  started: string;
  /** Время получения ответа воркером; показывается отдельно от начала запроса. */
  fetchedAt: number;
  fetched: string;
  /** Время получения ответа хабом; тоже отдельная отметка. */
  receivedAt: number;
  received: string;
  /** Совместимое имя свежести: это отметка `started_at`, а не `fetched_at` воркера. */
  lastSuccessAt: number;
  lastSuccess: string;
  failureAt: number;
  /** Русская подпись типизированного сбоя; `null` — последняя попытка успешна. */
  failure: string | null;
  failureTime: string;
  retryAfterSeconds: number | null;
  retryAt: number;
  /** «повтор не раньше 09:40»; пусто, если срок уже прошёл. */
  retryText: string;
  inFlight: boolean;
}

const FAILURE_TEXT: Record<GoPollFailure, string> = {
  no_key: 'нет ключа',
  unauthorized: 'ключ не принят (401)',
  access_not_confirmed: 'доступ Go не подтверждён (403)',
  rate_limited: 'слишком частые опросы (429)',
  unavailable: 'провайдер недоступен',
  invalid_response: 'некорректный ответ',
  binding_conflict: 'конфликт привязки',
};

export function pollFailureText(kind: GoPollFailure): string {
  return FAILURE_TEXT[kind] ?? 'ошибка опроса';
}

export function directPollStale(poll: PairPoll | null, now: number, staleAfterMs: number): boolean {
  return Boolean(poll && Number.isFinite(poll.startedAt) && now - poll.startedAt > staleAfterMs);
}

function harnessTitle(harness: string): string {
  if (harness === 'opencode') return 'OpenCode';
  if (harness === 'pi') return 'Pi';
  if (harness === 'claude_code' || harness === 'claude') return 'Claude Code';
  if (harness === 'codex') return 'Codex';
  return harness;
}

export function directPollView(direct: GoDirectPoll | null | undefined, now: number): PairPoll | null {
  if (!direct) return null;
  const started = direct.started_at ? Date.parse(direct.started_at) : Number.NaN;
  const fetched = direct.fetched_at ? Date.parse(direct.fetched_at) : Number.NaN;
  const received = direct.received_at ? Date.parse(direct.received_at) : Number.NaN;
  const failed = direct.last_failure_at ? Date.parse(direct.last_failure_at) : Number.NaN;
  const retryAfter = direct.retry_after_seconds;
  const retryAt = Number.isFinite(failed) && retryAfter != null ? failed + retryAfter * 1000 : Number.NaN;
  const retryText = Number.isFinite(retryAt) && retryAt > now
    ? `повтор не раньше ${dayClock(retryAt, now)}`
    : '';
  const startedText = Number.isFinite(started) ? dayClock(started, now) : '';
  return {
    poller: direct.poller_machine_name ?? null,
    consumers: direct.consumers.map((consumer) => ({
      machine: consumer.machine_name,
      harness: consumer.harness,
      label: `${consumer.machine_name} · ${harnessTitle(consumer.harness)}`,
    })),
    startedAt: Number.isFinite(started) ? started : Number.NaN,
    started: startedText,
    fetchedAt: Number.isFinite(fetched) ? fetched : Number.NaN,
    fetched: Number.isFinite(fetched) ? dayClock(fetched, now) : '',
    receivedAt: Number.isFinite(received) ? received : Number.NaN,
    received: Number.isFinite(received) ? dayClock(received, now) : '',
    lastSuccessAt: Number.isFinite(started) ? started : Number.NaN,
    lastSuccess: startedText,
    failureAt: Number.isFinite(failed) ? failed : Number.NaN,
    failure: direct.last_failure ? pollFailureText(direct.last_failure) : null,
    failureTime: Number.isFinite(failed) ? dayClock(failed, now) : '',
    retryAfterSeconds: retryAfter,
    retryAt,
    retryText,
    inFlight: direct.in_flight,
  };
}
