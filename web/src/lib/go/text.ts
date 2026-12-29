import { fmt } from '#lib/format/ru.js';
import { harnessTitle } from '#lib/format/labels.js';
import type {
  GoAccountEvidenceView,
  GoAccountStatus,
  GoAccountView,
  GoPollFailureView,
} from './types.js';

const STATUS_TEXT: Record<string, string> = {
  ready: 'Готова',
  conflicted: 'Конфликт',
  missing: 'Нет данных',
  stale: 'Устарела',
};

export function goStatusText(status: GoAccountStatus | string): string {
  return STATUS_TEXT[status] ?? 'Состояние неизвестно';
}

const EVIDENCE_TEXT: Record<string, string> = {
  none: 'Нет подтверждения',
  trial: 'Пробный опрос',
  published: 'Опубликована',
};

export function goEvidenceText(evidence: GoAccountEvidenceView | string): string {
  return EVIDENCE_TEXT[evidence] ?? 'Нет подтверждения';
}

const BLOCKER_TEXT: Record<string, string> = {
  source_conflict: 'Аккаунт объявлен на нескольких машинах: оставьте одно объявление источника',
  source_not_ready: 'Локальный источник ключа на машине не прошёл проверку',
  source_missing: 'Нет объявления локального источника ключа на машине',
  polling_machine_conflict: 'Машина опроса не совпадает с единственным объявлением источника',
  polling_machine_missing: 'Для именованной подписки не назначена машина опроса',
  polling_machine_mismatch: 'Машина опроса не совпадает с машиной объявления источника',
  catalog_missing: 'Нет объявленного каталога запуска моделей для подписки на машине',
  source_mismatch: 'Каталог запуска не совпадает с текущей ревизией источника',
  catalog_stale: 'Каталог запуска устарел: дождитесь нового отчёта машины',
  legacy_scope_conflict: 'Старые области входа не совпадают с подтверждёнными',
  legacy_source_conflict: 'Метка уже занята прежним входом Go: нужен явный перевод или другая метка',
  pair_not_named: 'Подписка ещё не переведена в именованный режим: пробный опрос не разрешает выдачу',
  snapshot_missing: 'Нужен успешный прямой опрос подписки',
  snapshot_stale: 'Последний снимок подписки не допускается: дождитесь свежего опроса',
  legacy_scopes_mismatch: 'Подтвердите ровно все старые области этого входа Go',
  legacy_scopes_missing: 'У аккаунта нет старых областей для перевода',
  already_named: 'Подписка уже переведена в именованный режим',
  recovery_lifecycle: 'Восстановление доступно только после отката новой подписки до появления истории активаций',
  recovery_legacy: 'У подписки есть прежняя область учёта или привязка. Проверьте прежний вход',
  recovery_trial: 'Нужен новый пробный замер на текущем соединении. При замене или ротации профиля восстановление закрыто',
  recovery_catalog: 'Привязка запуска менялась или у источника несколько профилей запуска',
  recovery_activation: 'У подписки есть история другой активации. Требуется отдельная проверка',
  recovery_history_conflict: 'Замеры указывают на разные источники, поколения восстановления или расход',
  recovery_history_missing: 'Недостаточно замеров исходного профиля до отката',
  recovery_work: 'Есть следы использования, прежнего допуска или незавершённой работы. Проверьте задания и привязки',
  lifecycle_conflict: 'У подписки уже есть прежняя запись режима: нужен явный перевод',
  owner_account_conversion_required: 'Метку owner можно только явно перевести из старого входа',
  poll_in_flight: 'Дождитесь завершения текущей попытки опроса',
  legacy_source_missing: 'Нет прежнего входа Go для перевода',
  turn_in_flight: 'В затронутых чатах ещё идёт ход: дождитесь завершения',
  command_in_flight: 'В затронутых чатах есть незавершённая команда: дождитесь её итога',
  input_in_flight: 'В затронутых чатах есть ожидающий ввод: дождитесь его обработки',
  schedule_in_flight: 'Среди затронутых расписаний есть запущенное: дождитесь завершения',
};

export function goBlockerText(code: string): string {
  return BLOCKER_TEXT[code] ?? 'Есть препятствие состояния подписки: обновите данные и проверьте объявления машины';
}

export function goPollFailureText(kind: GoPollFailureView | string): string {
  switch (kind) {
    case 'no_key':
      return 'нет ключа';
    case 'unauthorized':
      return 'ключ не принят (401)';
    case 'access_not_confirmed':
      return 'доступ Go не подтверждён (403)';
    case 'rate_limited':
      return 'слишком частые опросы (429)';
    case 'unavailable':
      return 'провайдер недоступен';
    case 'invalid_response':
      return 'некорректный ответ';
    case 'binding_conflict':
      return 'конфликт привязки';
    default:
      return 'ошибка опроса';
  }
}

function windowText(window: string): string {
  switch (window) {
    case 'five_hour':
      return '5 часов (пятичасовое)';
    case 'weekly':
      return 'неделя';
    case 'monthly':
      return 'месяц';
    case 'weekly_fable':
      return 'неделя Fable';
    default:
      return 'окно лимита';
  }
}

function statusWord(status: string): string {
  switch (status) {
    case 'ok':
      return 'готово';
    case 'rate_limited':
      return 'ограничено провайдером';
    case 'exhausted':
      return 'исчерпано';
    default:
      return 'состояние неизвестно';
  }
}

const REFUSAL_TEXT: Record<string, string> = {
  duplicate_identity: 'Несколько объявлений с одной подпиской и моделью: выберите одну подписку',
  identity_mismatch: 'Подписка не совпадает с выбранными машиной, моделью или харнессом',
  not_explicit_account: 'Выбрана другая подписка, а не явно указанная',
  not_auto_eligible: 'Подписка не включена в Авто',
  delegates_not_allowed: 'Владелец не разрешил делегатам использовать эту подписку',
  approval_required: 'Явный выбор делегата требует разового одобрения владельца',
  approval_disallowed: 'Автономное действие не может запросить одобрение этой подписки',
  general_blocked: 'Общее правило проекта или политики запрещает эту подписку',
  hard_access_denied: 'Доступ к модели Go запрещён политикой или провайдером',
  hard_auth_unavailable: 'Нет подтверждённой авторизации профиля Go',
  hard_binding_conflict: 'Привязка подписки конфликтует с другим объявлением',
  hard_profile_unavailable: 'Локальный профиль подписки недоступен на машине',
  account_unavailable: 'Подписка недоступна на этой машине для выбранной модели',
  free_blocked: 'Бесплатная модель временно заблокирована лимитом',
  mixed_billing: 'Нельзя смешивать платные и бесплатные подписки в одном Авто',
  reserve_active: 'Действует недельный резерв владельца',
  score_not_positive: 'Недостаточный запас подписки для следующего хода',
  outranked: 'Другая подписка получила больший запас или меньшую нагрузку',
  invalid_threshold: 'Порог окна лимита недопустим',
  invalid_usage: 'Показание окна лимита некорректно',
  missing_window: 'Для платного Авто нужны все три окна лимита',
  stale_window: 'Окно лимита устарело: нужен свежий опрос',
  window_exhausted: 'Окно лимита исчерпано',
  over_threshold: 'Расход окна выше порога',
  forecast_blocked: 'Прогноз окна не позволяет запуск',
  account_status: 'Подписка сейчас не готова',
};

export function goRefusalText(code: string | null | undefined): string {
  if (!code) return '';
  const [head = '', ...rest] = code.split(':');
  if (head === 'parallel_busy') {
    const [active = '', limit = ''] = rest[0]?.split('/') ?? [];
    return `Подписка занята: активных ходов ${active || '0'} из ${limit || '0'}`;
  }
  if (head === 'account_status') {
    const state = rest[0] ?? '';
    const word = state === 'ready' ? 'готова' : state === 'error' ? 'ошибка' : 'состояние неизвестно';
    return `Состояние подписки: ${word}`;
  }
  if (head === 'window_status') {
    const [window = '', status = ''] = rest;
    return `Окно «${windowText(window)}» ${statusWord(status)}`;
  }
  if (
    head === 'invalid_threshold' ||
    head === 'invalid_usage' ||
    head === 'missing_window' ||
    head === 'stale_window' ||
    head === 'window_exhausted' ||
    head === 'over_threshold' ||
    head === 'forecast_blocked'
  ) {
    const window = rest[0] ?? '';
    return `${REFUSAL_TEXT[head] ?? 'Окно лимита не подходит'}: ${windowText(window)}`;
  }
  return REFUSAL_TEXT[head] ?? 'Подписка сейчас не подходит для этого выбора: проверьте права, лимиты и доступность';
}

function timestamp(value: string | null | undefined): number {
  if (!value) return Number.NaN;
  const parsed = Date.parse(value);
  return Number.isFinite(parsed) ? parsed : Number.NaN;
}

function ageText(seconds: number | null | undefined): string {
  if (seconds == null || !Number.isFinite(seconds)) return '';
  if (seconds < 0) return 'только что';
  if (seconds < 60) return 'меньше минуты назад';
  if (seconds < 3600) return `${Math.max(1, Math.floor(seconds / 60))} мин назад`;
  return `${Math.floor(seconds / 3600)} ч назад`;
}

export interface GoPollSummary {
  evidence: string;
  poller: string | null;
  consumers: string[];
  lastGood: string | null;
  failure: string | null;
  freshness: 'fresh' | 'stale' | 'missing';
  freshnessText: string;
  times: string[];
}

export function goPollSummary(
  account: GoAccountView,
  now: number,
  staleAfterSecs = 2100,
): GoPollSummary {
  const poll = account.poll;
  const started = timestamp(poll.started_at);
  const fetched = timestamp(poll.fetched_at);
  const received = timestamp(poll.received_at);
  const failed = timestamp(poll.last_failure_at);
  const age = poll.age_seconds;
  const evidence = goEvidenceText(account.evidence);
  const poller = account.lifecycle.polling_machine_name ?? null;
  const consumers: string[] = [];
  for (const consumer of account.consumers) {
    const label = `${consumer.machine_name} · ${harnessTitle(consumer.harness)}`;
    if (!consumers.includes(label)) consumers.push(label);
  }

  let lastGood: string | null = null;
  if (Number.isFinite(started) && age != null) {
    lastGood = `Снимок от ${fmt.whenTime(started, now)} · ${ageText(age)}`;
  }
  if (poll.last_good_retained) {
    lastGood = lastGood
      ? `${lastGood}; последний успешный снимок сохранён при ошибке`
      : 'Последний успешный снимок сохранён при ошибке';
  }

  let failure: string | null = null;
  if (poll.last_failure) {
    const parts = [goPollFailureText(poll.last_failure)];
    if (Number.isFinite(failed)) parts.push(fmt.whenTime(failed, now));
    if (Number.isFinite(failed) && poll.retry_after_seconds != null) {
      parts.push(`повтор не раньше ${fmt.whenTime(failed + poll.retry_after_seconds * 1000, now)}`);
    }
    failure = parts.join(' · ');
  }

  const times: string[] = [];
  if (Number.isFinite(started)) times.push(`Начало опроса: ${fmt.whenTime(started, now)}`);
  if (Number.isFinite(fetched)) times.push(`Ответ воркера: ${fmt.whenTime(fetched, now)}`);
  if (Number.isFinite(received)) times.push(`Получен хабом: ${fmt.whenTime(received, now)}`);

  const maxAge = Math.min(staleAfterSecs, 300);
  const blockerCodes = new Set(account.blockers.map((item) => item.code));
  let freshness: GoPollSummary['freshness'];
  let freshnessText: string;
  if (blockerCodes.has('snapshot_missing')) {
    freshness = 'missing';
    freshnessText = 'Сервер не подтверждает успешный снимок';
  } else if (blockerCodes.has('snapshot_stale')) {
    freshness = 'stale';
    freshnessText = 'Сервер не допускает последний снимок';
  } else if (!Number.isFinite(started) || age == null) {
    freshness = 'missing';
    freshnessText = 'Успешного снимка нет';
  } else if (poll.last_failure) {
    freshness = 'stale';
    freshnessText = poll.last_good_retained
      ? 'Последний успешный снимок сохранён, но после ошибки опроса не допускается'
      : 'Снимок не допускается после ошибки опроса';
  } else if (age > maxAge) {
    freshness = 'stale';
    freshnessText = 'Снимок устарел';
  } else {
    freshness = 'fresh';
    freshnessText = 'Свежий снимок';
  }

  return { evidence, poller, consumers, lastGood, failure, freshness, freshnessText, times };
}
