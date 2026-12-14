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
export const SUPPORTED_NOTICE_VERSION = 2;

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

/** Разрешение не запускает отдельный запрос: подсказка живёт в обычном ответе. */
export const ENABLED_NOTE =
  'Разрешение сохранено. Новая инструкция надёжно появляется в новом чате; в уже существующей сессии она может не примениться. Выключение сразу запрещает показ и подстановку';

/** Старая инструкция не стирается из нативной истории; исходный ответ сохраняется. */
export const RESTART_NOTE =
  'После выключения старая инструкция может остаться в истории сессии и влиять на текст ответа даже после возобновления — тогда нужен новый чат. Исходный ответ целиком остаётся в истории';

/** Подсказка ничего не отправляет: вставить её можно только явным действием. */
export const INSERT_NOTE =
  'Подсказка не заменяет ответ и не отправляется сама: в черновик она попадает только по кнопке «Подставить»';

/** Ответ может быть без подсказки; разрешение этого не гарантирует. */
export const OPTIONAL_NOTE =
  'Ответ может быть без подсказки: она появляется, только когда уместна и формат ответа это позволяет';

/**
 * Цена и последствия включения. Показываются до явного действия: отдельного запроса и
 * отдельной платы нет, расходуются обычные токены текущего хода.
 */
export function noticeLines(): string[] {
  return [
    'Подсказка добавляется в конец обычного ответа: отдельного запроса к модели и отдельной платы нет.',
    'Инструкция и подсказка расходуют обычные токены этого хода по его тарифу, поэтому остаток подписки может уменьшиться.',
    'Исходный ответ целиком сохраняется в истории вместе со строкой подсказки.',
    'В черновик подсказка попадает только по явному действию «Подставить»; сама она не отправляется.',
    'Новая инструкция надёжно появляется в новом чате; в уже существующей сессии она может не примениться. Выключение сразу запрещает показ и подстановку, но уже записанная инструкция может остаться в истории сессии и влиять на текст ответа даже после возобновления — иногда нужен новый чат.',
  ];
}
