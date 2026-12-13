// Генерация подсказки следующего сообщения для доверенного управляемого
// расширения Pi 1.10.0. Модуль не регистрирует команды и не запускает CLI:
// расширение вызывает `generateSuggestion` само, уже после проверенного
// разрешения хаба. Сам по себе вызов не является разрешением на платное
// действие и не доказывает ни процесс, ни модель, ни аккаунт: данные вызывающей
// стороны — это контекст запроса, а не подтверждение права.
//
// Поддерживается только встроенный физический провайдер `openai-codex` с API
// `openai-codex-responses` и официальным адресом из пакета:
// `https://chatgpt.com/backend-api/codex/responses`. Один вызов
// `streamSimple(...).result()` идёт по SSE без инструментов и без повторов.
// Каждый HTTP-запрос проходит через одноразовый `options.fetch`: точный POST на
// точный адрес, `redirect: "error"`, право сжигается до ввода-вывода, заголовки,
// тело и сигнал передаются непрозрачно. Глобальный `fetch` не меняется, ключи не
// читаются и не записываются, авторизацию разрешает сам официальный реестр.
// Обойти guard мог бы только сам закреплённый адаптер, вызвав другой транспорт
// напрямую; это закрывается аудитом версии пакета, а не проверкой во время
// работы, поэтому `transport: "sse"` обязателен.
//
// До включения вызывающая сторона обязана подтвердить то, что модуль проверить
// не может: идентичность процесса (код действительно исполняется в закреплённом
// процессе Pi 1.10.0, расширение установлено воркером и закреплено по хэшу,
// пакет не подменён), происхождение модели (объект пришёл из официального
// `ctx.modelRegistry` этой сессии и совпадает с моделью разрешения), владельца
// аккаунта, отсутствие другого разрешения или попытки для того же хода,
// готовность родителя (нет очереди и незавершённого ввода) и пустой черновик.
// Уникальность разрешения, эфемерную доставку текста и учёт расхода
// обеспечивают хаб и воркер, а не этот модуль.

const PROVIDER = "openai-codex";
const API = "openai-codex-responses";
const BASE_URL = "https://chatgpt.com/backend-api";
const ENDPOINT = `${BASE_URL}/codex/responses`;
const PI_VERSION = "1.10.0";

// Один короткий ответ: 48 токенов достаточно для одного сообщения и ограничивает
// возможный расход до первого байта ответа.
const MAX_TOKENS = 48;
const MAX_TEXT_BYTES = 2048;
const MAX_CONTEXT_MESSAGES = 8;
const MAX_INPUT_MESSAGES = 64;
const MAX_MESSAGE_BYTES = 1024;
const MAX_TOTAL_BYTES = 4096;
const MAX_LIFETIME_MS = 20_000;

const SYSTEM_PROMPT =
  "You draft the user's next message in an existing conversation. " +
  "Reply with only that message: no quotes, no explanation, no commentary. " +
  "Do not perform, approve, or send the work described in the conversation; " +
  "only draft the message.";
const USER_PROMPT = "Draft the user's next message now.";

const REQUEST_KEYS = [
  "version",
  "modelRegistry",
  "model",
  "expected",
  "messages",
  "signal",
  "lifetimeMs",
  "fetch",
];
const USAGE_KEYS = ["input", "output", "cacheRead", "cacheWrite"];
// C0/C1, ZWSP/ZWNJ, двунаправленные метки и изоляты, BOM и разделители строк.
const FORBIDDEN_CHARS =
  /[\u0000-\u0008\u000B-\u000D\u000E-\u001F\u007F-\u009F\u200B\u200C\u200E\u200F\u202A-\u202E\u2028\u2029\u2066-\u206F\uFEFF]/;
// Разметка и директивы не должны попасть в черновик как оборот команды.
const FORBIDDEN_MARKUP = /[<>`]|\{\{|\}\}/;
const ABORTED = Symbol("aborted");

const encoder = new TextEncoder();

export const SUGGESTION_PROVIDER = PROVIDER;
export const SUGGESTION_API = API;
export const SUGGESTION_BASE_URL = BASE_URL;
export const SUGGESTION_ENDPOINT = ENDPOINT;
export const SUGGESTION_PI_VERSION = PI_VERSION;
export const SUGGESTION_MAX_TOKENS = MAX_TOKENS;
export const SUGGESTION_MAX_TEXT_BYTES = MAX_TEXT_BYTES;
export const SUGGESTION_MAX_CONTEXT_MESSAGES = MAX_CONTEXT_MESSAGES;
export const SUGGESTION_MAX_INPUT_MESSAGES = MAX_INPUT_MESSAGES;
export const SUGGESTION_MAX_MESSAGE_BYTES = MAX_MESSAGE_BYTES;
export const SUGGESTION_MAX_TOTAL_BYTES = MAX_TOTAL_BYTES;
export const SUGGESTION_MAX_LIFETIME_MS = MAX_LIFETIME_MS;
export const SUGGESTION_SYSTEM_PROMPT = SYSTEM_PROMPT;
export const SUGGESTION_USER_PROMPT = USER_PROMPT;

function isObject(value) {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function isPlainObject(value) {
  if (!isObject(value)) return false;
  const prototype = Object.getPrototypeOf(value);
  return prototype === Object.prototype || prototype === null;
}

function utf8Bytes(text) {
  return encoder.encode(text).length;
}

// Обрезка по границе кодовой точки, а не по байту: иначе получится битый UTF-8.
function clampUtf8(text, maxBytes) {
  if (utf8Bytes(text) <= maxBytes) return text;
  let result = "";
  let bytes = 0;
  for (const char of text) {
    const size = utf8Bytes(char);
    if (bytes + size > maxBytes) break;
    result += char;
    bytes += size;
  }
  return result;
}

function finish(status, text, usage) {
  return { status, text, usage };
}

// Модуль ответа обязан быть массивом текстовых блоков; строка допустима только
// во входном сообщении пользователя.
function blockText(content) {
  if (!Array.isArray(content) || content.length === 0) return null;
  const parts = [];
  for (const part of content) {
    if (!isPlainObject(part) || part.type !== "text" || typeof part.text !== "string") {
      return null;
    }
    parts.push(part.text);
  }
  return parts.join("\n");
}

function messageText(content) {
  if (typeof content === "string") return content;
  return blockText(content);
}

function usageCounts(usage) {
  if (!isPlainObject(usage)) return null;
  const counts = {};
  for (const key of USAGE_KEYS) {
    const value = usage[key];
    if (!Number.isSafeInteger(value) || value < 0) return null;
    counts[key] = value;
  }
  return counts;
}

// Конверт прошлого ответа, который нужен оценщику контекста Pi: без `usage` с
// `totalTokens` он падает до запроса. Стоимость не переносится: это не счёт.
function historyUsage(usage) {
  const counts = usageCounts(usage);
  if (counts === null) return null;
  const totalTokens =
    counts.input + counts.output + counts.cacheRead + counts.cacheWrite;
  if (!Number.isSafeInteger(totalTokens)) return null;
  return {
    ...counts,
    totalTokens,
    cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
  };
}

function recentWithinBytes(messages) {
  const recent = messages.slice(-MAX_CONTEXT_MESSAGES);
  const kept = [];
  let total = 0;
  for (let index = recent.length - 1; index >= 0; index--) {
    const size = utf8Bytes(recent[index].content[0].text);
    if (total + size > MAX_TOTAL_BYTES && kept.length > 0) continue;
    total += size;
    kept.unshift(recent[index]);
  }
  return kept;
}

/**
 * Оставляет только разрешённые текстовые ходы пользователя и ассистента.
 * Инструменты, изображения, системные указания и незавершённые ходы отбрасывают
 * весь запрос: частичный контекст здесь опаснее отказа.
 */
function sanitizeMessages(input) {
  if (
    !Array.isArray(input) ||
    input.length === 0 ||
    input.length > MAX_INPUT_MESSAGES
  ) {
    return null;
  }
  const sanitized = [];
  for (const entry of input) {
    if (!isPlainObject(entry)) return null;
    const role = entry.role;
    if (role !== "user" && role !== "assistant") return null;
    // У ответа ассистента конверт всегда с массивом блоков; строка допустима
    // только как содержимое сообщения пользователя.
    const text =
      role === "assistant"
        ? blockText(entry.content)
        : messageText(entry.content);
    if (text === null) return null;
    if (text.trim() === "") continue;
    const capped = clampUtf8(text, MAX_MESSAGE_BYTES);
    if (capped.trim() === "") continue;
    const content = [{ type: "text", text: capped }];
    if (role === "user") {
      sanitized.push({ role, content, timestamp: 0 });
      continue;
    }
    const usage = historyUsage(entry.usage);
    if (usage === null) return null;
    if (
      typeof entry.api !== "string" ||
      entry.api === "" ||
      typeof entry.provider !== "string" ||
      entry.provider === "" ||
      typeof entry.model !== "string" ||
      entry.model === ""
    ) {
      return null;
    }
    // Только завершённый ответ без ожидающих вызовов инструментов.
    if (entry.stopReason !== "stop") return null;
    sanitized.push({
      role,
      content,
      api: entry.api,
      provider: entry.provider,
      model: entry.model,
      usage,
      stopReason: "stop",
      timestamp: 0,
    });
  }
  if (sanitized.length === 0) return null;
  return recentWithinBytes(sanitized);
}

function validSignal(signal) {
  return (
    isObject(signal) &&
    typeof signal.aborted === "boolean" &&
    typeof signal.addEventListener === "function" &&
    typeof signal.removeEventListener === "function"
  );
}

function validModel(model, expected) {
  if (!isPlainObject(expected)) return false;
  const keys = Object.keys(expected);
  if (
    keys.length !== 2 ||
    !keys.includes("provider") ||
    !keys.includes("model")
  ) {
    return false;
  }
  if (
    expected.provider !== PROVIDER ||
    typeof expected.model !== "string" ||
    expected.model === ""
  ) {
    return false;
  }
  if (!isPlainObject(model)) return false;
  if (model.provider !== PROVIDER || model.api !== API) return false;
  if (model.id !== expected.model) return false;
  // Только официальная база из пакета: не виртуальный маршрут и не свой адрес.
  if (model.baseUrl !== BASE_URL) return false;
  if (model.type !== undefined && model.type !== "chat") return false;
  if (!Array.isArray(model.input) || !model.input.includes("text")) return false;
  // Без положительного предела модель могла бы запросить больше 48 токенов.
  if (!Number.isSafeInteger(model.maxTokens) || model.maxTokens < MAX_TOKENS) {
    return false;
  }
  return true;
}

function validateRequest(request) {
  if (!isPlainObject(request)) return null;
  if (Object.keys(request).some((key) => !REQUEST_KEYS.includes(key))) {
    return null;
  }
  const {
    version,
    modelRegistry,
    model,
    expected,
    messages,
    signal,
    lifetimeMs,
    fetch: fetchImpl,
  } = request;
  if (version !== PI_VERSION) return null;
  if (
    !isObject(modelRegistry) ||
    typeof modelRegistry.streamSimple !== "function"
  ) {
    return null;
  }
  if (typeof fetchImpl !== "function") return null;
  if (!validSignal(signal)) return null;
  if (
    !Number.isSafeInteger(lifetimeMs) ||
    lifetimeMs < 1 ||
    lifetimeMs > MAX_LIFETIME_MS
  ) {
    return null;
  }
  if (!validModel(model, expected)) return null;
  const sanitized = sanitizeMessages(messages);
  if (sanitized === null) return null;
  return {
    modelRegistry,
    model,
    expectedModel: expected.model,
    messages: sanitized,
    signal,
    lifetimeMs,
    fetchImpl,
  };
}

/**
 * Одноразовый guard на один запрос. Запоминает только исходный `fetch`, флаг и
 * счётчики: адрес и метод проверяются, заголовки и тело не читаются и не
 * сохраняются. Право сжигается синхронно до вызова `fetch`, поэтому упавший
 * первый запрос не даёт повтора.
 */
function createGuard(fetchImpl) {
  let used = false;
  let calls = 0;
  let refusals = 0;
  const guarded = (input, init) => {
    if (used) {
      refusals++;
      return Promise.reject(new Error("suggestion: second request refused"));
    }
    if (typeof input !== "string" || input !== ENDPOINT) {
      refusals++;
      return Promise.reject(new Error("suggestion: endpoint refused"));
    }
    if (!isPlainObject(init) || init.method !== "POST") {
      refusals++;
      return Promise.reject(new Error("suggestion: method refused"));
    }
    used = true;
    calls++;
    // Тело, заголовки и сигнал идут как есть; меняется только политика 3xx.
    return Promise.resolve().then(() =>
      fetchImpl(input, { ...init, redirect: "error" }),
    );
  };
  return {
    guarded,
    stats: () => ({ calls, refusals, used }),
  };
}

function linkLifetime(signal, lifetimeMs) {
  const controller = new AbortController();
  let timedOut = false;
  const onAbort = () => controller.abort();
  signal.addEventListener("abort", onAbort, { once: true });
  // Таймер живёт только до конца вызова и снимается в `dispose`.
  const timer = setTimeout(() => {
    timedOut = true;
    controller.abort();
  }, lifetimeMs);
  return {
    controller,
    timedOut: () => timedOut,
    dispose: () => {
      clearTimeout(timer);
      signal.removeEventListener("abort", onAbort);
    },
  };
}

function raceAbort(promise, controller) {
  let listener;
  const aborted = new Promise((resolve) => {
    listener = () => resolve(ABORTED);
    if (controller.signal.aborted) resolve(ABORTED);
    else controller.signal.addEventListener("abort", listener, { once: true });
  });
  return {
    raced: Promise.race([promise, aborted]),
    dispose: () => {
      if (listener) controller.signal.removeEventListener("abort", listener);
    },
  };
}

function sanitizeOutput(raw) {
  const text = raw.trim();
  if (text === "") return null;
  if (utf8Bytes(text) > MAX_TEXT_BYTES) return null;
  if (FORBIDDEN_CHARS.test(text) || FORBIDDEN_MARKUP.test(text)) return null;
  // Команды и шаблоны Pi начинаются с этих префиксов; подсказка их не несёт.
  if (text.startsWith("/") || text.startsWith("!")) return null;
  return text;
}

function interpret(message, expectedModel, guardStats) {
  if (!isPlainObject(message)) return finish("error", null, null);
  if (message.stopReason === "error") return finish("error", null, null);
  if (message.stopReason === "aborted") return finish("aborted", null, null);
  // Счётчики известны и на отброшенном ответе: расход уже мог состояться.
  const usage = usageCounts(message.usage);
  if (
    message.role !== "assistant" ||
    message.api !== API ||
    message.provider !== PROVIDER ||
    message.model !== expectedModel
  ) {
    return finish("result", null, usage);
  }
  if (guardStats.refusals > 0) return finish("refused", null, usage);
  if (message.stopReason !== "stop") return finish("stop", null, usage);
  const text = blockText(message.content);
  if (text === null) return finish("content", null, usage);
  const clean = sanitizeOutput(text);
  if (clean === null) return finish("text", null, usage);
  return finish("ok", clean, usage);
}

/**
 * Единственная точка входа. Возвращает только фиксированный статус, готовый
 * текст (или `null`) и разрешённые счётчики расхода (или `null`, если они
 * неизвестны). Текст ошибки, стоимость, заголовки и авторизация не выходят.
 *
 * Статусы: `ok`, `invalid`, `refused`, `aborted`, `timeout`, `error`, `result`,
 * `stop`, `content`, `text`.
 */
export async function generateSuggestion(request) {
  const valid = validateRequest(request);
  if (valid === null) return finish("invalid", null, null);
  const {
    modelRegistry,
    model,
    expectedModel,
    messages,
    signal,
    lifetimeMs,
    fetchImpl,
  } = valid;
  if (signal.aborted) return finish("aborted", null, null);

  const lifetime = linkLifetime(signal, lifetimeMs);
  try {
    const guard = createGuard(fetchImpl);
    const context = {
      systemPrompt: SYSTEM_PROMPT,
      messages: [
        ...messages,
        {
          role: "user",
          content: [{ type: "text", text: USER_PROMPT }],
          timestamp: 0,
        },
      ],
    };
    const options = {
      signal: lifetime.controller.signal,
      transport: "sse",
      maxRetries: 0,
      maxTokens: MAX_TOKENS,
      cacheRetention: "none",
      fetch: guard.guarded,
    };

    let stream;
    try {
      stream = modelRegistry.streamSimple(model, context, options);
    } catch {
      return finish("error", null, null);
    }
    if (!stream || typeof stream.result !== "function") {
      return finish("error", null, null);
    }

    // Не ждём поток, который игнорирует отмену: гонка с сигналом возвращает
    // управление, а поздний результат не попадает в ответ.
    const resultPromise = Promise.resolve().then(() => stream.result());
    resultPromise.catch(() => {});
    const wait = raceAbort(resultPromise, lifetime.controller);
    let message;
    try {
      message = await wait.raced;
    } catch {
      return finish(guard.stats().refusals > 0 ? "refused" : "error", null, null);
    } finally {
      wait.dispose();
    }

    if (
      message === ABORTED ||
      lifetime.controller.signal.aborted ||
      signal.aborted
    ) {
      return finish(lifetime.timedOut() ? "timeout" : "aborted", null, null);
    }
    return interpret(message, expectedModel, guard.stats());
  } finally {
    lifetime.dispose();
  }
}
