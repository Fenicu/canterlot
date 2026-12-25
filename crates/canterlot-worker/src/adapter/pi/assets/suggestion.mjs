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
// История принимается только целыми завершёнными ходами «пользователь →
// ассистент»; хвост, пустой или неуспешный ответ отбрасывают весь запрос.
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
// Управляющие символы и Unicode Default_Ignorable: двунаправленные метки и
// изоляты, ZWJ, мягкий перенос, BOM и селекторы вариантов.
const HIDDEN_CHAR = /[\p{Default_Ignorable_Code_Point}\p{Cc}]/u;
// Заполнители без смысла: U+2800 не входит в Default_Ignorable.
const FILLER_CHAR = /[\u2800]/u;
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
  let total = 0;
  for (const key of USAGE_KEYS) {
    const value = usage[key];
    if (!Number.isSafeInteger(value) || value < 0) return null;
    counts[key] = value;
    total += value;
  }
  if (!Number.isSafeInteger(total)) return null;
  // Нули без подтверждения — заглушка, а не бесплатный вызов.
  return total === 0 ? null : counts;
}

function hasErrorMessage(value) {
  return value !== undefined && value !== null && value !== "";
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

// Хвост истории режется только целыми парами «пользователь → ассистент».
// Первая пара, которая не помещается, останавливает отбор: пропускать её и
// брать более старые ходы без её контекста нельзя.
function recentTurns(turns) {
  const kept = [];
  let total = 0;
  for (let index = turns.length - 1; index >= 0; index--) {
    if (kept.length + 1 > Math.floor(MAX_CONTEXT_MESSAGES / 2)) break;
    const turn = turns[index];
    const size =
      utf8Bytes(turn.user.content[0].text) +
      utf8Bytes(turn.assistant.content[0].text);
    if (total + size > MAX_TOTAL_BYTES) break;
    kept.unshift(turn);
    total += size;
  }
  if (kept.length === 0) return null;
  return kept.flatMap((turn) => [turn.user, turn.assistant]);
}

function sanitizeUser(entry) {
  if (!isPlainObject(entry) || entry.role !== "user") return null;
  const text = messageText(entry.content);
  if (text === null || text.trim() === "") return null;
  const capped = clampUtf8(text, MAX_MESSAGE_BYTES);
  if (capped.trim() === "") return null;
  return {
    role: "user",
    content: [{ type: "text", text: capped }],
    timestamp: 0,
  };
}

function sanitizeAssistant(entry) {
  if (!isPlainObject(entry) || entry.role !== "assistant") return null;
  const text = blockText(entry.content);
  if (text === null || text.trim() === "") return null;
  const capped = clampUtf8(text, MAX_MESSAGE_BYTES);
  if (capped.trim() === "") return null;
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
  // Только завершённый ответ без ожидающих вызовов и без противоречия
  // успешного завершения с текстом ошибки.
  if (entry.stopReason !== "stop" || hasErrorMessage(entry.errorMessage)) {
    return null;
  }
  return {
    role: "assistant",
    content: [{ type: "text", text: capped }],
    api: entry.api,
    provider: entry.provider,
    model: entry.model,
    usage,
    stopReason: "stop",
    timestamp: 0,
  };
}

/**
 * Оставляет только целые завершённые текстовые ходы «пользователь → ассистент».
 * Хвост из одного пользователя, пустой или неуспешный ответ, инструменты,
 * изображения и системные указания отбрасывают весь запрос.
 */
function sanitizeMessages(input) {
  if (
    !Array.isArray(input) ||
    input.length < 2 ||
    input.length % 2 !== 0 ||
    input.length > MAX_INPUT_MESSAGES
  ) {
    return null;
  }
  const turns = [];
  for (let index = 0; index < input.length; index += 2) {
    const user = sanitizeUser(input[index]);
    if (user === null) return null;
    const assistant = sanitizeAssistant(input[index + 1]);
    if (assistant === null) return null;
    turns.push({ user, assistant });
  }
  return recentTurns(turns);
}

function validSignal(signal) {
  return (
    isObject(signal) &&
    typeof signal.aborted === "boolean" &&
    typeof signal.addEventListener === "function" &&
    typeof signal.removeEventListener === "function"
  );
}

// Установленный адаптер молча опускает `max_output_tokens`, если compat явно
// запрещает этот предел. Такой модели нельзя обещать ограниченный выход.
function validCompat(compat) {
  if (compat === undefined) return true;
  if (!isPlainObject(compat)) return false;
  const supported = compat.supportsMaxOutputTokens;
  return supported === undefined || supported === true;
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
  if (!validCompat(model.compat)) return false;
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
  if (version !== PI_VERSION && version !== "1.11.0") return null;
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

function signalAborted(signal) {
  return isObject(signal) && signal.aborted === true;
}

/**
 * Одноразовый guard на один запрос. Запоминает только исходный `fetch`, флаг,
 * булев итог ответа и счётчики: адрес и метод проверяются, заголовки и тело не
 * читаются и не сохраняются. Право сжигается на первой попытке синхронно, даже
 * если адрес или метод неверны. Перед самым вводом-выводом повторно проверяются
 * закрытие guard, живой срок и эффективный сигнал запроса. `close` вызывается на
 * каждом выходе, поэтому сохранённый `fetch` не отправит запрос после возврата.
 */
function createGuard(fetchImpl, isLive) {
  let used = false;
  let closed = false;
  let calls = 0;
  let successes = 0;
  let refusals = 0;
  const refuse = (message) => {
    refusals++;
    return Promise.reject(new Error(message));
  };
  const guarded = (input, init) => {
    if (closed) return refuse("suggestion: guard closed");
    if (used) return refuse("suggestion: second request refused");
    // Право сжигается до любых проверок адреса и метода.
    used = true;
    if (!isLive()) return refuse("suggestion: request no longer live");
    if (typeof input !== "string" || input !== ENDPOINT) {
      return refuse("suggestion: endpoint refused");
    }
    if (!isPlainObject(init) || init.method !== "POST") {
      return refuse("suggestion: method refused");
    }
    if (signalAborted(init.signal) || !isLive()) {
      return refuse("suggestion: request no longer live");
    }
    return Promise.resolve()
      .then(() => {
        // Микрозадача между проверкой и I/O: отмена могла прийти только что.
        if (closed || !isLive() || signalAborted(init.signal)) {
          refusals++;
          throw new Error("suggestion: request no longer live");
        }
        calls++;
        // Тело, заголовки и сигнал идут как есть; меняется только политика 3xx.
        return fetchImpl(input, { ...init, redirect: "error" });
      })
      .then((response) => {
        if (response !== null && typeof response === "object" && response.ok === true) {
          successes++;
        }
        return response;
      });
  };
  return {
    guarded,
    stats: () => ({ calls, successes, refusals, used, closed }),
    complete: () => {
      closed = true;
    },
    close: () => {
      closed = true;
    },
  };
}

function linkLifetime(signal, lifetimeMs, setTimer, clearTimer) {
  const controller = new AbortController();
  let timedOut = false;
  const onAbort = () => controller.abort();
  signal.addEventListener("abort", onAbort, { once: true });
  // Таймер живёт только до конца вызова и снимается в `dispose`.
  const timer = setTimer(() => {
    timedOut = true;
    controller.abort();
  }, lifetimeMs);
  return {
    controller,
    timedOut: () => timedOut,
    dispose: () => {
      clearTimer(timer);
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

function hasHiddenChar(text) {
  for (const char of text) {
    // Перевод строки и табуляция — обычные разделители, не скрытый текст.
    if (char === "\n" || char === "\t") continue;
    if (HIDDEN_CHAR.test(char) || FILLER_CHAR.test(char)) return true;
  }
  return false;
}

function hasVisibleText(text) {
  for (const char of text) {
    if (FILLER_CHAR.test(char) || /\s/u.test(char)) continue;
    return true;
  }
  return false;
}

function sanitizeOutput(raw) {
  // Предел и скрытые символы проверяются до trim: пробелы, заполнители и
  // управляющие символы на краях не должны прятать сырой перебор.
  if (utf8Bytes(raw) > MAX_TEXT_BYTES) return null;
  if (hasHiddenChar(raw) || FORBIDDEN_MARKUP.test(raw)) return null;
  const text = raw.trim();
  if (text === "" || !hasVisibleText(text)) return null;
  if (hasHiddenChar(text) || FORBIDDEN_MARKUP.test(text)) return null;
  // Команды и шаблоны Pi начинаются с этих префиксов; подсказка их не несёт.
  if (text.startsWith("/") || text.startsWith("!")) return null;
  return text;
}

// Поздний ответ от ожидаемой модели может нести уже потраченный расход.
function expiredUsage(message, expectedModel, guardStats) {
  if (!isPlainObject(message) || message.role !== "assistant") return null;
  if (
    message.api !== API ||
    message.provider !== PROVIDER ||
    message.model !== expectedModel
  ) {
    return null;
  }
  if (guardStats.calls !== 1) return null;
  return usageCounts(message.usage);
}

function interpret(message, expectedModel, guardStats, expired) {
  if (!isPlainObject(message)) return finish("error", null, null);
  if (message.role !== "assistant") return finish("result", null, null);
  // Чужой провайдер или модель: расход не приписываем ожидаемой модели.
  if (
    message.api !== API ||
    message.provider !== PROVIDER ||
    message.model !== expectedModel
  ) {
    return finish("foreign", null, null);
  }
  // Ненулевые счётчики остаются известными и на отброшенном ответе; нули и
  // отсутствующие поля означают «неизвестно», а не «бесплатно».
  const usage = usageCounts(message.usage);
  if (guardStats.calls === 0) return finish("refused", null, null);
  if (guardStats.refusals > 0) return finish("refused", null, usage);
  if (message.stopReason === "error") return finish("error", null, usage);
  if (message.stopReason === "aborted") return finish("aborted", null, usage);
  if (message.stopReason === "stop" && hasErrorMessage(message.errorMessage)) {
    return finish("result", null, usage);
  }
  if (message.stopReason !== "stop") return finish("stop", null, usage);
  // Дедлайн проверяется ещё раз непосредственно перед выдачей текста.
  if (expired()) {
    return finish("timeout", null, guardStats.calls === 1 ? usage : null);
  }
  // Текст принимается только после одного действительно успешного запроса.
  if (guardStats.successes !== 1) return finish("refused", null, null);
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
 * `foreign`, `stop`, `content`, `text`.
 *
 * Отмена возвращает управление через гонку с сигналом, не дожидаясь потока,
 * который её игнорирует. Позднее завершение такого потока отбрасывается; его
 * будущий расход и побочные эффекты снаружи не наблюдаемы.
 */
async function generateSuggestionWith(request, now, setTimer, clearTimer) {
  const startedAt = now();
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
  const deadline = startedAt + lifetimeMs;
  // Абсолютный монотонный дедлайн, а не только таймер: синхронная работа до
  // первой отправки не должна продлевать срок.
  const expired = () => now() >= deadline;
  if (signal.aborted) return finish("aborted", null, null);
  if (expired()) return finish("timeout", null, null);

  const lifetime = linkLifetime(signal, lifetimeMs, setTimer, clearTimer);
  let guard = null;
  try {
    const live = () =>
      !signal.aborted &&
      !expired() &&
      !lifetime.controller.signal.aborted;
    guard = createGuard(fetchImpl, live);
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

    // Дедлайн проверяется перед созданием потока: просроченный вызов не
    // доходит до реестра.
    if (expired()) return finish("timeout", null, null);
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
      if (expired()) return finish("timeout", null, null);
      const stats = guard.stats();
      return finish(stats.refusals > 0 ? "refused" : "error", null, null);
    } finally {
      wait.dispose();
    }

    if (
      message === ABORTED ||
      lifetime.controller.signal.aborted ||
      signal.aborted
    ) {
      return finish(
        lifetime.timedOut() || expired() ? "timeout" : "aborted",
        null,
        null,
      );
    }
    const stats = guard.stats();
    // После получения результата новые запросы через сохранённый fetch
    // запрещены, даже пока разбирается ответ.
    guard.complete();
    // Ответ мог прийти уже после дедлайна: текст не выдаётся, но реальный
    // расход ожидаемой модели сохраняется.
    if (expired()) {
      return finish(
        "timeout",
        null,
        expiredUsage(message, expectedModel, stats),
      );
    }
    return interpret(message, expectedModel, stats, expired);
  } finally {
    // Закрываем guard на каждом выходе, включая ошибку и отмену.
    guard?.close();
    lifetime.dispose();
  }
}

/**
 * Сборка генератора с явными часами и таймером. Боевой вызов использует
 * монотонные часы и обычный таймер; тесты подставляют детерминированные.
 */
export function createSuggestion({
  now = () => performance.now(),
  setTimer = (callback, milliseconds) => setTimeout(callback, milliseconds),
  clearTimer = (timer) => clearTimeout(timer),
} = {}) {
  return (request) => generateSuggestionWith(request, now, setTimer, clearTimer);
}

export const generateSuggestion = createSuggestion();
