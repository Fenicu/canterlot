/**
 * Согласие на подсказки следующего сообщения для Pi, Codex и OpenCode.
 *
 * Здесь только модель экрана: закрытый список харнессов, разбор ответа и тексты
 * предупреждения. Ни одна функция не запускает запрос к модели и не выводит согласие
 * из старой настройки Claude Code.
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

function isRevision(value: unknown): value is number {
  return typeof value === 'number' && Number.isSafeInteger(value) && value >= 0;
}

/**
 * Разбор ответа GET и PUT. Чужой харнесс, отсутствие полей, строка-заглушка или
 * неизвестная версия предупреждения — отказ: показывать «включено» по такому ответу
 * нельзя. Значения по умолчанию здесь не подставляются, кроме явного `null`.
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
  // Включённая запись без принятой версии предупреждения противоречит контракту.
  if (raw.enabled && notice === null) return { ok: false, reason: 'malformed' };
  // Текст другой версии приложение не знает: согласиться на него нельзя, и «включено»
  // по такой записи не показываем.
  if (required !== SUPPORTED_NOTICE_VERSION) return { ok: false, reason: 'unsupported' };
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

/** Почему разрешение не загрузилось; строка называет харнесс и не обещает работу. */
export function loadFailureText(title: string, reason: 'malformed' | 'unsupported' | 'missing' | 'network'): string {
  switch (reason) {
    case 'missing':
      return `Хаб не поддерживает отдельное разрешение для ${title}. Пока подсказки выключены`;
    case 'unsupported':
      return `Приложение не знает действующей версии предупреждения для ${title}. Обновите приложение; пока подсказки выключены`;
    case 'malformed':
      return `Хаб вернул неожиданный ответ о подсказках для ${title}. Пока подсказки выключены`;
    case 'network':
      return `Не удалось загрузить разрешение для ${title}: нет связи с хабом. Пока подсказки выключены`;
  }
}

/** Устаревшая ревизия: показанное значение перечитано, но включать его заново нельзя. */
export function conflictText(title: string): string {
  return `Разрешение для ${title} изменили в другом месте. Показано сохранённое значение; повторите действие вручную, если оно всё ещё нужно`;
}

/** Ответ на запись не подтверждает сохранённое согласие: показываем выключенное и просим проверить. */
export function unconfirmedResponseText(title: string): string {
  return `Хаб не подтвердил сохранение для ${title}: ответ не совпал с ожидаемым. Состояние показано как выключенное; проверьте его перед повтором`;
}

/** Исход записи неизвестен: связь оборвалась после отправки, повтор запускает владелец. */
export function unknownOutcomeText(title: string): string {
  return `Не удалось подтвердить сохранение для ${title}. Состояние на хабе неизвестно: проверьте его перед повтором`;
}

/** Разрешение — не готовность: сессия может не поддерживать подсказки, и запрос оно не запускает. */
export const ENABLED_NOTE =
  'Разрешение сохранено. Оно не запускает запрос к модели и не доказывает, что открытая сессия поддерживает подсказки';

/** Пауза не меняет согласие: различаем нехватку квоты и серию ошибок. */
export const PAUSE_NOTE =
  'При низком остатке квоты подсказки не начинаются и ждут восстановления лимита, а несколько ошибок подряд дают паузу на время. Разрешение и настройка при этом не меняются';

/**
 * Цена и последствия включения. Показываются до явного действия: каждый пункт —
 * отдельное условие, которое владелец принимает вместе с разрешением.
 */
export function noticeLines(title: string): string[] {
  return [
    'Каждый вариант — отдельный запрос к той же модели с контекстом этого разговора.',
    `Запрос расходует дополнительную квоту подписки ${title}, а не лимит основного ответа.`,
    'CLI может повторить запрос внутри себя и потратить квоту ещё раз; Canterlot своих повторов не добавляет.',
    'Отмена скрывает подсказку, но уже начатый запрос может всё равно израсходовать квоту.',
    'На моделях с оплатой за каждый запрос подсказки не работают: платный API Canterlot не включает.',
    'Подсказка никогда не отправляется сама: Tab или «Подставить» вставляют её в пустой черновик.',
    'При низком остатке квоты подсказки не начинаются и ждут восстановления лимита.',
    'После нескольких ошибок подряд включается пауза; разрешение и настройка при этом не меняются.',
  ];
}
