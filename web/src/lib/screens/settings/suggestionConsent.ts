/**
 * Согласие на подсказки следующего сообщения для Pi, Codex и OpenCode.
 *
 * Здесь только модель экрана: закрытый список харнессов, разбор ответа, сверка
 * подтверждения записи и тексты предупреждения. Ни одна функция не запускает запрос
 * к модели и не выводит согласие из старой настройки Claude Code.
 */

/** Ровно те харнессы, для которых хаб принимает отдельное согласие. */
export const SUGGESTION_HARNESSES = [
  { id: 'pi', title: 'Pi' },
  { id: 'codex', title: 'Codex' },
  { id: 'opencode', title: 'OpenCode' },
] as const;

export type SuggestionHarness = (typeof SUGGESTION_HARNESSES)[number]['id'];

/** Версия предупреждения, текст которого показывает это приложение. */
export const SUPPORTED_NOTICE_VERSION = 1;

export interface Consent {
  enabled: boolean;
  revision: number;
  noticeVersion: number | null;
  requiredNoticeVersion: number;
}

export type ConsentRead =
  | { ok: true; consent: Consent }
  | { ok: false; reason: 'malformed' | 'unsupported' };

/** Запрос, который экран отправил: по нему сверяется ответ на запись. */
export interface ConsentWrite {
  enabled: boolean;
  expectedRevision: number;
  /** Принятая версия предупреждения; при выключении — прежняя версия строки. */
  noticeVersion: number | null;
}

function isRevision(value: unknown): value is number {
  return typeof value === 'number' && Number.isSafeInteger(value) && value >= 0;
}

/**
 * Разбор ответа GET и PUT по инвариантам #183: ревизия 0 бывает только у отсутствующей
 * строки (выключено, предупреждение не принято), принятая версия — только поддерживаемая,
 * включённая строка обязана нести эту версию. Чужой харнесс и негодные поля — отказ.
 */
export function readConsent(harness: SuggestionHarness, body: unknown): ConsentRead {
  if (typeof body !== 'object' || body === null || Array.isArray(body)) {
    return { ok: false, reason: 'malformed' };
  }
  const raw = body as Record<string, unknown>;
  if (raw.harness !== harness || typeof raw.enabled !== 'boolean' || !isRevision(raw.revision)) {
    return { ok: false, reason: 'malformed' };
  }
  const required = raw.required_notice_version;
  if (!isRevision(required) || required < 1) return { ok: false, reason: 'malformed' };
  const notice = raw.notice_version;
  if (notice !== null && (!isRevision(notice) || notice < 1)) return { ok: false, reason: 'malformed' };
  // Другой хаб знает версию предупреждения, текста которой здесь нет: разбирать её
  // ограничения отсюда нельзя, поэтому включать и менять разрешение этот экран не будет.
  if (required !== SUPPORTED_NOTICE_VERSION) return { ok: false, reason: 'unsupported' };
  // Версия 0 — отсутствие строки: ни включения, ни принятого предупреждения в ней нет.
  if (raw.revision === 0 && (raw.enabled || notice !== null)) return { ok: false, reason: 'malformed' };
  // Включённая строка без действующего предупреждения противоречит и контракту, и базе.
  if (raw.enabled && notice !== SUPPORTED_NOTICE_VERSION) return { ok: false, reason: 'malformed' };
  if (notice !== null && notice !== SUPPORTED_NOTICE_VERSION) return { ok: false, reason: 'malformed' };
  return {
    ok: true,
    consent: {
      enabled: raw.enabled,
      revision: raw.revision,
      noticeVersion: notice,
      requiredNoticeVersion: required,
    },
  };
}

/**
 * Ответ на запись подтверждает именно это действие: то же значение, ровно следующая
 * ревизия и ожидаемое предупреждение. Всё остальное — неизвестный исход, не успех.
 */
export function confirmsWrite(consent: Consent, write: ConsentWrite): boolean {
  if (!isRevision(write.expectedRevision) || write.expectedRevision === Number.MAX_SAFE_INTEGER) return false;
  if (consent.enabled !== write.enabled) return false;
  if (consent.revision !== write.expectedRevision + 1) return false;
  const expectedNotice = write.enabled ? SUPPORTED_NOTICE_VERSION : write.noticeVersion;
  return consent.noticeVersion === expectedNotice;
}

/** Почему разрешение не загрузилось; строка называет харнесс и не объявляет состояние. */
export function loadFailureText(title: string, reason: 'malformed' | 'unsupported' | 'missing' | 'network'): string {
  switch (reason) {
    case 'missing':
      return `Хаб не поддерживает отдельное разрешение для ${title}. Обновите хаб; состояние неизвестно`;
    case 'unsupported':
      return `Приложение не знает действующей версии предупреждения для ${title}. Обновите приложение; состояние неизвестно, менять разрешение здесь нельзя`;
    case 'malformed':
      return `Хаб вернул неожиданный ответ о подсказках для ${title}. Состояние неизвестно`;
    case 'network':
      return `Не удалось загрузить разрешение для ${title}: нет связи с хабом. Состояние неизвестно`;
  }
}

/** Конфликт ревизии без утверждения, какое значение теперь на хабе. */
export function conflictText(title: string): string {
  return `Разрешение для ${title} изменили в другом месте`;
}

/** Конфликт перечитан: значение с хаба показано как текущее, но включает его владелец. */
export function conflictShownText(title: string): string {
  return `${conflictText(title)}. Показано значение, сохранённое на хабе; чтобы изменить его, повторите действие вручную`;
}

/** Конфликт не перечитан: прежнее значение не выдаётся за текущее. */
export function conflictRereadFailedText(title: string): string {
  return `${conflictText(title)}. Перечитать не удалось: нет связи с хабом; состояние неизвестно`;
}

/** Ответ на запись не подтверждает согласие: успех не показываем. */
export function unconfirmedResponseText(title: string): string {
  return `Хаб ответил неожиданно на сохранение для ${title}. Состояние не подтверждено; проверьте его перед повтором`;
}

/** Исход записи неизвестен: связь оборвалась после отправки, повтор запускает владелец. */
export function unknownOutcomeText(title: string): string {
  return `Не удалось подтвердить сохранение для ${title}. Состояние на хабе неизвестно; проверьте его перед повтором`;
}

/** Повтор с тем же ключом и другим телом: сохранённый ответ не доказывает текущее согласие. */
export function repeatConflictText(title: string): string {
  return `Хаб отклонил повтор запроса для ${title} с другим содержимым. Состояние не подтверждено; проверьте его перед повтором`;
}

/** Разрешение — не готовность: сессия может не поддерживать подсказки, и запрос оно не запускает. */
export const ENABLED_NOTE =
  'Разрешение сохранено. Когда сессия поддерживает подсказки, они появляются без нового включения; вручную остаются только вставка и отправка. Само разрешение запрос не запускает и не доказывает готовность открытой сессии';

/** Пауза не меняет согласие: различаем нехватку квоты и серию ошибок. */
export const PAUSE_NOTE =
  'При низком остатке квоты подсказки ждут восстановления лимита, а несколько ошибок подряд дают паузу на время. Разрешение при этом не меняется';

/**
 * Цена и последствия включения. Показываются до явного действия: тот же маршрут и
 * тариф, что у обычных сообщений, без платного API и без автозапуска при отказе.
 */
export function noticeLines(): string[] {
  return [
    'Каждая подсказка — отдельный запрос к той же модели с контекстом этого разговора.',
    'Он расходует ту же квоту провайдера и тарифа, что и обычные сообщения, поэтому остаток подписки может уменьшиться.',
    'CLI может повторить запрос сам и потратить квоту ещё раз, в том числе после отмены.',
    'Платный API и доплата за превышение не используются: если маршрут или тариф не подтверждён, запрос не начнётся.',
  ];
}

/** После включения подходящие подсказки приходят сами; вручную только вставка и отправка. */
export const AUTOMATIC_NOTE =
  'После включения подходящие подсказки появляются автоматически; вручную вы только вставляете или отправляете. При низком остатке квоты они ждут восстановления лимита, после нескольких ошибок подряд — пауза; разрешение не меняется';

/** Разрешение не обещает поддержку текущей сессии и само по себе ничего не выполняет. */
export const PERMISSION_NOTE =
  'Разрешение не гарантирует, что открытая сессия поддерживает подсказки, и само не запускает запрос к модели';
