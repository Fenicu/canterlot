/** Провайдеры, чьи ошибки приходят блоками `error` от адаптеров воркера. */
export type ProviderId = 'claude' | 'codex' | 'opencode';

/**
 * `account` — вход или проверка аккаунта, `region` — модель недоступна в регионе аккаунта,
 * `account_disabled` — провайдер отключил организацию или аккаунт, `billing` — подписка или
 * оплата приостановлены, `openai_balance` — закончился баланс OpenAI API,
 * `balance_depleted` — закончился баланс API без доказанного провайдера,
 * `opencode_go_limit` — Pi упёрся в лимит подписки OpenCode Go,
 * `rate_limit` — 429 и упор в квоту, `overloaded` — 529 и явная перегрузка,
 * `server` — прочие 5xx, `api_other` — остальное.
 */
export type ApiErrorKind =
  | 'account'
  | 'region'
  | 'account_disabled'
  | 'billing'
  | 'openrouter_credits'
  | 'openai_balance'
  | 'balance_depleted'
  | 'opencode_go_limit'
  | 'rate_limit'
  | 'overloaded'
  | 'server'
  | 'api_other';

/** Числа из авторитетного сообщения OpenRouter: сколько просили и на сколько хватает кредитов. */
export type CreditLimits = { requested: number | null; covered: number | null };

/** Явно названное в ответе Pi окно лимита OpenCode Go. */
export type GoLimitWindow = 'five_hour' | 'weekly' | 'monthly';

/** Явно названная в ответе Pi длительность до сброса; историческая, не живой отсчёт. */
export type GoLimitReset = { days: number; hours: number; minutes: number };

/** Окно и срок сброса из сообщения Pi; неизвестное остаётся `null`, а не догадкой. */
export type GoLimit = { window: GoLimitWindow | null; reset: GoLimitReset | null };

/** Разобранная ошибка API провайдера: вид, статус, ссылка действия и исходный текст. */
export type ProviderApiError = {
  provider: ProviderId | null;
  kind: ApiErrorKind;
  status: number | null;
  href: string | null;
  text: string;
  limits?: CreditLimits;
  goLimit?: GoLimit;
};

type HarnessRef = { id?: string; provider?: string } | null | undefined;

type Found = { provider: ProviderId | null; kind: ApiErrorKind; status: number | null };

/** Домены, ссылки с которых можно открыть владельцу: только сам провайдер. */
const PROVIDER_DOMAINS = ['anthropic.com', 'claude.ai', 'claude.com', 'openai.com', 'chatgpt.com'];

/** Единственная безопасная ссылка действия для доказанного баланса OpenAI API. */
export const OPENAI_BILLING_URL = 'https://platform.openai.com/settings/organization/billing/';

const PROVIDER_NAMES: [RegExp, ProviderId][] = [
  [/opencode/, 'opencode'],
  [/codex/, 'codex'],
  [/claude|anthropic/, 'claude']
];

/**
 * Провайдер харнесса: сначала идентификатор (`claude_code`, `synthetic-codex`),
 * потом поле провайдера — в старых снимках оно бывает подписью (`anthropic`).
 */
export function providerOf(harness: HarnessRef): ProviderId | null {
  if (!harness) return null;
  for (const value of [harness.id, harness.provider]) {
    const name = value?.trim().toLowerCase();
    if (!name) continue;
    const found = PROVIDER_NAMES.find(([pattern]) => pattern.test(name));
    if (found) return found[1];
  }
  return null;
}

function providerFromText(text: string): ProviderId | null {
  if (/Ошибка OpenCode/u.test(text)) return 'opencode';
  if (/\bCodex\b/u.test(text)) return 'codex';
  if (/\bClaude\b|Anthropic/u.test(text)) return 'claude';
  return null;
}

function kindOfStatus(status: number): ApiErrorKind {
  if (status === 401 || status === 403) return 'account';
  if (status === 429) return 'rate_limit';
  if (status === 529) return 'overloaded';
  if (status >= 500) return 'server';
  return 'api_other';
}

/**
 * Регион аккаунта, в котором провайдер не даёт модель. OpenCode сводит такой отказ (403) к
 * `provider.auth`, поэтому текст проверяется раньше типа: вход тут в порядке, и предлагать его
 * заново нельзя ни у одного провайдера.
 */
const REGION_TEXT = [
  /regionerror/iu,
  /not available in your country/iu,
  /not available in your region/iu,
  /unsupported_country/iu,
  /country, region, or territory not supported/iu,
  /user location is not supported/iu
];

function isRegionText(text: string): boolean {
  return REGION_TEXT.some((pattern) => pattern.test(text));
}

/**
 * Отказ по аккаунту или оплате: вход тут не поможет, поэтому это не `account`.
 * CLI называет отключённую организацию `unknown` со статусом 400, а подписку — `oauth_org_not_allowed`.
 */
const ACCOUNT_DISABLED_TEXT = [/organization has been disabled/iu, /account has been disabled/iu];
const BILLING_TEXT = [
  /oauth_org_not_allowed/iu,
  /billing_error/iu,
  /payment is past due/iu,
  /credit balance is too low/iu
];

function refusalKind(text: string): ApiErrorKind | null {
  if (ACCOUNT_DISABLED_TEXT.some((pattern) => pattern.test(text))) return 'account_disabled';
  if (BILLING_TEXT.some((pattern) => pattern.test(text))) return 'billing';
  return null;
}

const STATUS_LABEL = /\b(?:HTTP|status|code|API error)\s*[:/]?\s*(\d{3})\b/iu;
const STATUS_WORD = /\b(\d{3})\s+(?:Unauthorized|Forbidden|Too Many Requests|Bad Request|Internal Server Error|Service Unavailable|Overloaded|Not Found)\b/iu;

function statusOf(text: string): number | null {
  const match = STATUS_LABEL.exec(text) ?? STATUS_WORD.exec(text);
  return match ? Number(match[1]) : null;
}

const URL_TEXT = /https:\/\/[^\s<>"'`]+/giu;
const URL_TAIL = /[.,;:!?)\]}"'»”]+$/u;

/** Первая https-ссылка на домене провайдера; прочие ссылки не показываются никогда. */
function linkIn(text: string): string | null {
  for (const match of text.matchAll(URL_TEXT)) {
    const href = match[0].replace(URL_TAIL, '');
    let url: URL;
    try {
      url = new URL(href);
    } catch {
      continue;
    }
    if (url.protocol !== 'https:') continue;
    const host = url.hostname.toLowerCase();
    if (!PROVIDER_DOMAINS.some((domain) => host === domain || host.endsWith(`.${domain}`))) continue;
    return href;
  }
  return null;
}

/** Канонический отказ OpenCode о пустом балансе API, включая старые блоки истории. */
const OPENCODE_BALANCE_TEXT =
  /^Ошибка OpenCode \(provider\.quota\):\s*credit_balance_exhausted: You have no credits remaining\.(?:\s|$)/u;

/** Доказательство OpenAI — только стандартный HTTPS-адрес биллинга на его домене. */
function provesOpenAiBilling(text: string): boolean {
  for (const match of text.matchAll(URL_TEXT)) {
    const href = match[0].replace(URL_TAIL, '');
    let url: URL;
    try {
      url = new URL(href);
    } catch {
      continue;
    }
    if (url.protocol !== 'https:' || url.username || url.password || url.port) continue;
    if (url.hostname.toLowerCase() !== 'platform.openai.com') continue;
    const path = url.pathname.length > 1 ? url.pathname.replace(/\/+$/u, '') : url.pathname;
    if (
      path === '/settings/organization/billing' ||
      path.startsWith('/settings/organization/billing/')
    ) {
      return true;
    }
  }
  return false;
}

function opencodeBalanceKind(
  text: string,
  provider: ProviderId | null
): 'openai_balance' | 'balance_depleted' | null {
  if (provider !== 'opencode' || !OPENCODE_BALANCE_TEXT.test(text)) return null;
  return provesOpenAiBilling(text) ? 'openai_balance' : 'balance_depleted';
}

function claudeError(text: string, provider: ProviderId | null): Found | null {
  // Строка ошибки хода Claude Code: «{status}: {error}».
  const prefixed = /^([45]\d{2}):\s*\S/u.exec(text);
  if (prefixed) {
    const status = Number(prefixed[1]);
    return { provider, kind: kindOfStatus(status), status };
  }
  if (!/^API Error:/iu.test(text)) {
    // Адаптер заменяет 404 своим текстом, а пустую ошибку — своим запасным.
    if (provider === 'claude' && /^model not found$/u.test(text))
      return { provider, kind: 'api_other', status: null };
    if (provider === 'claude' && /^api error$/iu.test(text))
      return { provider, kind: 'api_other', status: null };
    if (provider === 'claude' && /please (?:run )?\/?login|not logged in|please log in/iu.test(text))
      return { provider, kind: 'account', status: null };
    return null;
  }
  const status = statusOf(text);
  if (status !== null) return { provider, kind: kindOfStatus(status), status };
  const lower = text.toLowerCase();
  const kind: ApiErrorKind = /overload|over capacity/u.test(lower)
    ? 'overloaded'
    : /rate.?limit|too many requests/u.test(lower)
      ? 'rate_limit'
      : /verification|verify|login|log in|api key/u.test(lower)
        ? 'account'
        : 'api_other';
  return { provider, kind, status: null };
}

// Разбираем только закрытую сводку. Неизвестные поля и текст ответа
// провайдера не становятся ни заголовком, ни содержимым «Подробнее».
const CODEX_REASONS = new Map([
  ['other', 'Ошибка Codex, причина недоступна'],
  ['responseStreamConnectionFailed', 'Не удалось подключиться к потоку ответа Codex'],
  ['responseStreamDisconnected', 'Соединение прервалось во время ответа Codex'],
  ['httpConnectionFailed', 'Не удалось установить HTTP-соединение с Codex'],
  ['responseTooManyFailedAttempts', 'Codex исчерпал попытки получить ответ'],
  ['serverOverloaded', 'Сервер перегружен'],
  ['internalServerError', 'Внутренняя ошибка сервера Codex'],
  ['modelNotFound', 'Модель не найдена в Codex'],
  ['badRequest', 'Некорректный запрос к Codex'],
  ['unauthorized', 'Codex требует входа: выполните codex login на машине'],
  ['contextWindowExceeded', 'Заполнено окно контекста Codex'],
  ['usageLimitExceeded', 'Исчерпан лимит Codex'],
  ['rateLimitExceeded', 'Codex ограничил частоту запросов'],
  ['sessionBudgetExceeded', 'Исчерпан бюджет сессии Codex'],
  ['apiKeySpendLimitExceeded', 'Исчерпан бюджет ключа API Codex'],
  ['projectSpendLimitExceeded', 'Исчерпан бюджет проекта Codex'],
  ['organizationSpendLimitExceeded', 'Исчерпан бюджет организации Codex'],
  ['gatewaySpendLimitExceeded', 'Исчерпан бюджет шлюза Codex'],
  ['flexUnavailable', 'Режим Flex в Codex недоступен'],
  ['policyCapacityUnavailable', 'Недоступны ресурсы для проверки правил Codex'],
  ['cyberPolicy', 'Запрос отклонён по правилам кибербезопасности Codex'],
  ['bioPolicy', 'Запрос отклонён по правилам биобезопасности Codex'],
  ['misalignmentPolicyViolation', 'Codex остановил ход из-за нарушения правил поведения модели'],
  ['tooManyDenials', 'Слишком много отказов в разрешениях Codex'],
  ['inferenceHookDenied', 'Обработчик рабочей среды запретил запрос к модели Codex'],
  ['sandboxError', 'Ошибка изолированной среды Codex'],
  ['threadRollbackFailed', 'Не удалось откатить диалог Codex'],
  ['activeTurnNotSteerable', 'Текущий ход Codex не принимает дополнительные сообщения'],
]);

export function codexDiagnosis(
  block: { text: string; summary?: string | null },
  provider: ProviderId | null
): { title: string; details: string } | null {
  if (provider && provider !== 'codex') return null;
  const text = block.text.trim();
  const summary = block.summary ?? '';
  const legacy = /^Ошибка Codex(?: \(HTTP ([1-5]\d{2})\))?$/u.exec(text);
  if (!summary.startsWith('codex:') && !legacy) return null;
  const match = /^codex:v1:([a-zA-Z]+)(?::([1-5]\d{2}))?$/u.exec(summary);
  const code = match?.[1];
  const title = code && code !== 'other' ? CODEX_REASONS.get(code) : null;
  if (!title) {
    return {
      title: 'Ошибка Codex, причина недоступна',
      details: !summary && legacy?.[1] ? `HTTP ${legacy[1]}` : 'Нет сведений о причине отказа.'
    };
  }
  return { title, details: match?.[2] ? `HTTP ${match[2]} · ${code}` : `Код ошибки Codex · ${code}` };
}

/** История до появления версионной сводки. */
const CODEX_TEXT: [RegExp, ApiErrorKind][] = [
  [/^Сервер перегружен(?: \(HTTP (\d{3})\))?$/u, 'overloaded'],
  [/^Внутренняя ошибка сервера(?: \(HTTP (\d{3})\))?$/u, 'server'],
  [/^Некорректный запрос(?: \(HTTP (\d{3})\))?$/u, 'api_other'],
  [/^Слишком много неудачных попыток(?: \(HTTP (\d{3})\))?$/u, 'api_other'],
  [/^Ошибка соединения(?: \(HTTP (\d{3})\))?$/u, 'api_other'],
  [/^Codex требует входа/u, 'account'],
  [/^Исчерпан лимит Codex$/u, 'rate_limit'],
  [/^Codex ограничил частоту запросов$/u, 'rate_limit'],
  [/^Модель не найдена$/u, 'api_other']
];

function codexError(text: string, provider: ProviderId | null): Found | null {
  for (const [pattern, kind] of CODEX_TEXT) {
    const match = pattern.exec(text);
    if (!match) continue;
    return { provider, kind, status: match[1] ? Number(match[1]) : null };
  }
  return null;
}

/** OpenCode называет тип отказа провайдера в скобках: `provider.auth`, `provider.quota`. */
const OPENCODE_TEXT = /^Ошибка OpenCode \((provider\.[\w-]+)\):\s?([\s\S]*)$/u;

const OPENCODE_KIND: Record<string, ApiErrorKind> = {
  'provider.auth': 'account',
  'provider.rate-limit': 'rate_limit',
  'provider.overloaded': 'overloaded',
  'provider.quota': 'rate_limit',
  'provider.free-limit': 'rate_limit',
  'provider.go-limit': 'rate_limit',
  'provider.chatgpt-limit': 'rate_limit',
  'provider.budget-limit': 'rate_limit',
  'provider.internal': 'server',
  'provider.invalid-request': 'api_other',
  'provider.model-budget-limit': 'api_other'
};

function opencodeError(text: string, provider: ProviderId | null): Found | null {
  const match = OPENCODE_TEXT.exec(text);
  if (!match) return null;
  // Без типа провайдер не доказан: это может быть отказ самого сервера OpenCode.
  if (!match[1]?.startsWith('provider.')) return null;
  const kind = OPENCODE_KIND[match[1]] ?? 'api_other';
  return { provider, kind, status: statusOf(match[2] ?? '') };
}

/**
 * Терминальная ошибка Pi приходит как `Ошибка Pi: 402 <JSON>` и обрезается воркером по
 * 4096 байтам. Целый JSON разбирается штатно; узкое восстановление нужно только оборванному
 * массиву `previous_errors`.
 */
const OPENROUTER_CREDIT_TEXT = /requires more credits|fewer max_tokens/iu;
const REQUESTED_TOKENS = /\bYou requested up to ([0-9]+)(?![0-9])(?![.,][0-9])\s+tokens\b/iu;
const COVERED_TOKENS =
  /\bcan only afford ([0-9]+)(?![0-9])(?![.,][0-9])(?=\s*(?:tokens\b|[.,;)]))/iu;

type JsonObject = Record<string, unknown>;

function isRecord(value: unknown): value is JsonObject {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

/** Индекс закрывающей кавычки строки; null — строка оборвана. */
function stringEnd(text: string, at: number): number | null {
  let index = at + 1;
  let escaped = false;
  while (index < text.length) {
    const char = text[index]!;
    if (escaped) {
      escaped = false;
      index += 1;
      continue;
    }
    if (char === '\\') {
      escaped = true;
      index += 1;
      continue;
    }
    if (char === '"') return index;
    index += 1;
  }
  return null;
}

/**
 * Начало массива `previous_errors` вне строк. Упоминание ключа внутри message или другого
 * значения строкой не считается и права резать JSON не даёт.
 */
function previousErrorsArrayAt(json: string): number | null {
  let index = 0;
  while (index < json.length) {
    if (json[index] !== '"') {
      index += 1;
      continue;
    }
    const end = stringEnd(json, index);
    if (end === null) return null;
    const key = json.slice(index + 1, end);
    let cursor = end + 1;
    while (/\s/u.test(json[cursor] ?? '')) cursor += 1;
    if (key === 'previous_errors' && json[cursor] === ':') {
      cursor += 1;
      while (/\s/u.test(json[cursor] ?? '')) cursor += 1;
      if (json[cursor] === '[') return cursor;
    }
    index = end + 1;
  }
  return null;
}

/** Массив `previous_errors` закрыт до конца текста: обрезка не в нём, восстановление запрещено. */
function arrayCloses(json: string, at: number): boolean {
  let index = at;
  let depth = 0;
  while (index < json.length) {
    const char = json[index]!;
    if (char === '"') {
      const end = stringEnd(json, index);
      if (end === null) return false;
      index = end + 1;
      continue;
    }
    if (char === '[') depth += 1;
    else if (char === ']') {
      depth -= 1;
      if (depth === 0) return true;
    }
    index += 1;
  }
  return false;
}

/** Закрывающие скобки открытых объектов префикса; неожиданный массив — отказ. */
function objectClosers(prefix: string): string | null {
  const stack: string[] = [];
  let index = 0;
  while (index < prefix.length) {
    const char = prefix[index]!;
    if (char === '"') {
      const end = stringEnd(prefix, index);
      if (end === null) return null;
      index = end + 1;
      continue;
    }
    if (char === '{') stack.push('}');
    else if (char === '[') return null;
    else if (char === '}' || char === ']') {
      if (stack.pop() !== char) return null;
    }
    index += 1;
  }
  return stack.reverse().join('');
}

function jsonEnvelope(text: string): JsonObject | null {
  const prefix = /^Ошибка Pi:\s*402\s*/u.exec(text);
  if (!prefix) return null;
  const body = text.slice(prefix[0].length).trim();
  try {
    const value: unknown = JSON.parse(body);
    return isRecord(value) ? value : null;
  } catch {
    const array = previousErrorsArrayAt(body);
    if (array === null || arrayCloses(body, array)) return null;
    const closers = objectClosers(body.slice(0, array));
    if (closers === null) return null;
    try {
      const value: unknown = JSON.parse(`${body.slice(0, array)}[]${closers}`);
      return isRecord(value) ? value : null;
    } catch {
      return null;
    }
  }
}

/** Источник лимита доказывается только прямыми метаданными, не историей прошлых ошибок. */
function creditSource(envelope: JsonObject, error: JsonObject): boolean {
  let found = false;
  for (const metadata of [envelope.metadata, error.metadata]) {
    if (!isRecord(metadata) || !('limit_source' in metadata)) continue;
    if (metadata.limit_source !== 'openrouter_credits') return false;
    found = true;
  }
  return found;
}

function countOf(message: string, pattern: RegExp): number | null {
  const raw = pattern.exec(message)?.[1];
  if (raw === undefined) return null;
  const value = Number(raw);
  return Number.isSafeInteger(value) && value >= 0 ? value : null;
}

/**
 * Отказ OpenRouter по кредитам. Числа берутся только из сообщения верхнего уровня;
 * `metadata.previous_errors` — история, она не доказывает ни источник, ни лимиты.
 */
function piCreditRefusal(text: string): CreditLimits | null {
  const envelope = jsonEnvelope(text);
  if (!envelope) return null;
  const error = envelope.error;
  if (!isRecord(error)) return null;
  if (error.type !== 'billing_error' || error.error_type !== 'payment_required') return null;
  const message = error.message;
  if (typeof message !== 'string' || !OPENROUTER_CREDIT_TEXT.test(message)) return null;
  if (!creditSource(envelope, error)) return null;
  return {
    requested: countOf(message, REQUESTED_TOKENS),
    covered: countOf(message, COVERED_TOKENS)
  };
}

const PI_GO_WINDOWS: Record<string, GoLimitWindow> = {
  weekly: 'weekly',
  monthly: 'monthly',
  '5-hour': 'five_hour'
};

/** Длительность вида `1d 3h`, `2h 42m` или `25m`; иные единицы не толкуются. */
function goReset(raw: string): GoLimitReset | null {
  const match = /^(?:(\d+)\s*d)?\s*(?:(\d+)\s*h)?\s*(?:(\d+)\s*m)?$/iu.exec(raw.trim());
  if (!match || (!match[1] && !match[2] && !match[3])) return null;
  const reset = {
    days: Number(match[1] ?? 0),
    hours: Number(match[2] ?? 0),
    minutes: Number(match[3] ?? 0)
  };
  if (![reset.days, reset.hours, reset.minutes].every(Number.isSafeInteger)) return null;
  if (reset.days + reset.hours + reset.minutes === 0) return null;
  return reset;
}

/** Окно и срок берутся только из явной скобки сразу после фразы отказа. */
function piGoDetails(message: string): GoLimit {
  const rest = message.trim().slice('OpenCode Go usage limit reached'.length);
  const clause = /^\s*\(([^)]*)\)/u.exec(rest)?.[1];
  if (clause === undefined) return { window: null, reset: null };
  const [head = '', ...tail] = clause.split(',').map((part) => part.trim());
  const window = PI_GO_WINDOWS[head.toLowerCase()] ?? null;
  let reset: GoLimitReset | null = null;
  if (tail.length === 1) {
    const duration = /^resets in\s+(.+)$/iu.exec(tail[0]!)?.[1];
    if (duration !== undefined) reset = goReset(duration);
  }
  return { window, reset };
}

/**
 * Терминальный отказ Pi по лимиту подписки OpenCode Go: только статус 429 и верхние поля
 * JSON. Вложенная история `previous_errors` не доказывает ни типа, ни срока.
 */
function piGoLimit(text: string): GoLimit | null {
  const prefix = /^Ошибка Pi:\s*429:\s*/u.exec(text);
  if (!prefix) return null;
  let envelope: unknown;
  try {
    envelope = JSON.parse(text.slice(prefix[0].length).trim());
  } catch {
    return null;
  }
  if (!isRecord(envelope) || envelope.type !== 'GoUsageLimitError') return null;
  const message = envelope.message;
  if (typeof message !== 'string' || !/^OpenCode Go usage limit reached\b/iu.test(message.trim())) {
    return null;
  }
  return piGoDetails(message);
}

/** Без известного харнесса остаются только безошибочные признаки ошибки API. */
function genericError(text: string): Found | null {
  const prefixed = /^([45]\d{2}):\s*API Error:/iu.exec(text);
  if (prefixed) {
    const status = Number(prefixed[1]);
    return { provider: null, kind: kindOfStatus(status), status };
  }
  if (/^API Error:/iu.test(text)) return { provider: null, kind: 'api_other', status: null };
  return null;
}

/**
 * Разбирает текст блока `error`. Всё, что не доказано как ошибка API провайдера
 * (отказ инструмента, ошибка адаптера или воркера), остаётся обычным уведомлением.
 */
export function providerApiError(text: string, provider: ProviderId | null = null): ProviderApiError | null {
  const trimmed = text.trim();
  if (!trimmed) return null;
  const limits = piCreditRefusal(trimmed);
  if (limits) {
    // Ссылку даёт только продукт: адрес из тела ошибки не становится действием.
    return { provider: null, kind: 'openrouter_credits', status: 402, href: null, text, limits };
  }
  const goLimit = piGoLimit(trimmed);
  if (goLimit) {
    // Ответ Pi сам доказывает подписку и срок; ссылки и продолжения из его текста не берём.
    return { provider: null, kind: 'opencode_go_limit', status: 429, href: null, text, goLimit };
  }
  const owner = provider ?? providerFromText(trimmed);
  const balance = opencodeBalanceKind(trimmed, owner);
  if (balance) {
    // Ссылку действия даёт только продукт, а тело отказа не становится целью ссылки.
    return { provider: owner, kind: balance, status: statusOf(trimmed), href: null, text };
  }
  let found: Found | null;
  // Регион важнее типа отказа: `provider.auth` у OpenCode и 403 у остальных значат не про вход.
  if (isRegionText(trimmed)) {
    found = { provider: owner, kind: 'region', status: statusOf(trimmed) };
  } else if (refusalKind(trimmed)) {
    // Аккаунт и оплата тоже не вход: тип отказа бывает `unknown`, а статус 400.
    found = { provider: owner, kind: refusalKind(trimmed)!, status: statusOf(trimmed) };
  } else {
    switch (owner) {
      case 'claude':
        found = claudeError(trimmed, owner);
        break;
      case 'codex':
        found = codexError(trimmed, owner);
        break;
      case 'opencode':
        found = opencodeError(trimmed, owner);
        break;
      default:
        found = genericError(trimmed);
    }
  }
  if (!found) return null;
  return { ...found, href: linkIn(trimmed), text };
}
