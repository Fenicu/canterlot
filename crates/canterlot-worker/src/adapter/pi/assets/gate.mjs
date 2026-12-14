// Гейт canterlot как встроенное расширение Pi. Загружается последним, поэтому
// видит вход после всех расширений владельца. Политику не держит: каждый вызов
// читает pi-control.json, который воркер переписывает атомарно.
//
// Согласованный вход. Первый гейт (canterlot-pi-gate-first.mjs, путь в `-e`)
// запоминает исходный объект `event.input` по `toolCallId`. Этот гейт сверяет
// ссылку и снимок: расширение не может показать владельцу один вход, а исполнить
// другой. В `owner`/`bypass` оба гейта молчат.

import { createHash } from "node:crypto";
import { chmodSync, readFileSync, realpathSync, statSync } from "node:fs";
import { createServer } from "node:net";
import { homedir } from "node:os";
import { join, resolve, sep } from "node:path";

const GATE_MARKER = "canterlot.gate";
const DECISION_MARKER = "canterlot.decision";
const QUESTION_MARKER = "canterlot.question";
const ANSWER_MARKER = "canterlot.answer";
const TODO_MARKER = "canterlot.todo";
const TODO_TOOL = "todo_write";
const PERMISSION_TITLE = "canterlot.permission:";
const QUESTION_TITLE = "canterlot.question:";
const FIRST_INPUTS = "__canterlotGateFirstInputs";
const RUNTIME_GLOBAL = "__canterlotGateRuntime";
const RUNTIME_SEQ_GLOBAL = "__canterlotGateRuntimeSeq";
/// Статус экземпляра расширения: замена сессии создаёт новый рантайм с тем же
/// nonce и поколением политики, поэтому воркер различает их по id и номеру.
/// Номер растёт в пределах процесса: запоздавший статус прежнего экземпляра
/// приходит с меньшим номером и не возвращает гейт назад.
const RUNTIME_STATUS = "canterlot-runtime";
/// Наблюдение зарегистрированных MCP namespace: отдельный канал от готовности.
/// Он не доказывает соединение и не задерживает старт: боковой чат может не
/// иметь инструментов canterlot, и его отчёт остаётся честно пустым.
const MCP_TOOLS_STATUS = "canterlot-mcp-tools";
const MCP_TOOLS_PREFIX = "tools-visible:";
/// Наблюдение принимает только инструменты встроенного MCP Pi: чужое
/// расширение может назвать namespace так же, как разрешённый сервер.
const OBSERVED_MCP_SOURCE = "builtin:mcp";
/// Пределы наблюдения: имя сервера и runtime не растягивают statusText.
const MAX_TOOLS_NAMESPACES = 256;
const MAX_TOOLS_NAMESPACE_CHARS = 256;
const MAX_TOOLS_RUNTIME_CHARS = 128;
const MAX_TOOLS_STATUS_CHARS = 64 * 1024;
/// Потолок полной карточки разрешения: запрос владельцу должен влезть в пакет хаба.
const PERMISSION_PAYLOAD_LIMIT = 240_000;
const MAX_QUESTIONS = 4;
const MAX_QUESTION_OPTIONS = 50;
/// Те же пределы, что у супервизора и хаба для списка задач: пунктов, байт текста
/// и всей записи. Вход сверх них гейт отклоняет, а не режет: список полный.
const MAX_TODO_ITEMS = 256;
const MAX_TODO_TEXT_BYTES = 4_096;
const TODO_PAYLOAD_LIMIT = 262_144;
const TODO_STATUSES = new Set(["pending", "in_progress", "completed", "cancelled"]);
/// Заголовок панели и описания различают ближний список и доску плана.
const TODO_DESCRIPTION =
  "Replace the near-term task list shown above the input. This is not the project plan board.";
const TODO_SNIPPET = "Replace the near-term task list above the input (not the plan board)";
const TODO_INVALID =
  "todo_write takes todos: at most 256 items, each with non-empty content up to 4096 bytes and status pending, in_progress, completed or cancelled";
const MODES = new Set(["owner", "ask", "bypass", "read_only"]);
const PATH_TOOLS = new Set(["read", "ls", "grep", "find"]);
const RECURSIVE_TOOLS = new Set(["grep", "find"]);
/// Пробелы, которые Pi приводит к обычному перед разбором пути.
const UNICODE_SPACES = /[\u00A0\u2000-\u200A\u202F\u205F\u3000]/g;
/// Свидетель устоявшейся границы: включается только полным окружением адаптера
/// (nonce процесса и путь приватного сокета). Без него гейт не регистрирует ни
/// одного обработчика и не создаёт сокета — лишних операций в обычном запуске нет.
const SETTLED_STATUS = "canterlot-settled";
const SETTLED_CAP_BYTES = 4 * 1024 * 1024;
const SETTLED_HARD6 = 24 * 1024 * 1024;
const SETTLED_CAP_ENTRIES = 4096;
const SETTLED_MAX_DEPTH = 64;
const SETTLED_MAX_NODES = 262144;
const SETTLED_REQUEST_LIMIT = 1024;

function settledConfig() {
  const nonce = process.env.CANTERLOT_PI_SETTLED_NONCE;
  const socket = process.env.CANTERLOT_PI_SETTLED_SOCKET;
  if (typeof nonce !== "string" || !/^[0-9a-f]{32}$/.test(nonce)) return null;
  if (typeof socket !== "string" || socket.length === 0 || socket.length > 500 || socket.includes("\0")) {
    return null;
  }
  return { nonce, socket };
}

function settledRefuse(reason, state) {
  const error = new Error(reason);
  error.reason = reason;
  error.state = state;
  return error;
}

/// Оценка строки в два яруса: сначала только длина (умножить на шесть —
/// худшее экранирование), сканирование содержимого только ниже потолка.
function settledStringEstimate(text, state) {
  state.est6 += 6 * text.length + 2;
  if (state.est6 > SETTLED_HARD6) throw settledRefuse("size", state);
  let exact = 2;
  for (let index = 0; index < text.length; index += 1) {
    const code = text.charCodeAt(index);
    if (code === 0x22 || code === 0x5c || code < 0x20) {
      exact += code === 8 || code === 9 || code === 10 || code === 12 || code === 13 ? 2 : 6;
    } else if (code < 0x80) exact += 1;
    else if (code < 0x800) exact += 2;
    else if (code >= 0xd800 && code <= 0xdbff) {
      const next = index + 1 < text.length ? text.charCodeAt(index + 1) : 0;
      if (next >= 0xdc00 && next <= 0xdfff) {
        exact += 4;
        index += 1;
      } else exact += 6;
    } else if (code >= 0xdc00 && code <= 0xdfff) exact += 6;
    else exact += 3;
    if (state.est + exact > SETTLED_CAP_BYTES) {
      state.est += exact;
      throw settledRefuse("size", state);
    }
  }
  state.est += exact;
  return exact;
}

/// Проверка формы без запуска получателей, `toJSON` и сериализации: свойства
/// читаются только описаниями, поэтому accessor отклоняется, не вызываясь.
function settledValidateEntry(root, state) {
  const path = new Set();
  const stack = [{ value: root, depth: 0, exit: false }];
  while (stack.length > 0) {
    const { value, depth, exit } = stack.pop();
    if (exit) {
      path.delete(value);
      continue;
    }
    state.nodes += 1;
    if (state.nodes > SETTLED_MAX_NODES) throw settledRefuse("nodes", state);
    if (depth > SETTLED_MAX_DEPTH) throw settledRefuse("depth", state);
    if (value === null) {
      state.est += 4;
      continue;
    }
    const kind = typeof value;
    if (kind === "boolean") {
      state.est += 5;
      continue;
    }
    if (kind === "number") {
      if (!Number.isFinite(value)) throw settledRefuse("number", state);
      state.est += 24;
      continue;
    }
    if (kind === "string") {
      settledStringEstimate(value, state);
      continue;
    }
    if (kind === "undefined") continue;
    if (kind !== "object") throw settledRefuse("type", state);
    if (path.has(value)) throw settledRefuse("cycle", state);
    path.add(value);
    stack.push({ value, depth, exit: true });
    if (Array.isArray(value)) {
      if (value.length > SETTLED_MAX_NODES) throw settledRefuse("array-size", state);
      if (Object.getOwnPropertySymbols(value).length > 0) throw settledRefuse("symbol-key", state);
      for (const key of Reflect.ownKeys(value)) {
        if (key !== "length" && !(typeof key === "string" && /^(0|[1-9]\d*)$/.test(key) && Number(key) < value.length)) {
          throw settledRefuse("array-extra-key", state);
        }
      }
      state.est += 2 + value.length;
      for (let index = value.length - 1; index >= 0; index -= 1) {
        const descriptor = Object.getOwnPropertyDescriptor(value, String(index));
        stack.push({ value: descriptor && "value" in descriptor ? descriptor.value : null, depth: depth + 1 });
      }
      continue;
    }
    const proto = Object.getPrototypeOf(value);
    if (proto !== Object.prototype && proto !== null) throw settledRefuse("proto", state);
    if (Object.getOwnPropertySymbols(value).length > 0) throw settledRefuse("symbol-key", state);
    const keys = Object.keys(value);
    if (keys.length > SETTLED_MAX_NODES) throw settledRefuse("keys", state);
    state.est += 2;
    for (const key of keys) {
      settledStringEstimate(key, state);
      state.est += 2;
      const descriptor = Object.getOwnPropertyDescriptor(value, key);
      if (!descriptor || !("value" in descriptor)) throw settledRefuse("accessor", state);
      stack.push({ value: descriptor.value, depth: depth + 1 });
    }
  }
}

/// Схема `ask_user`: те же пределы, что проверяет воркер (`valid_decision`) и
/// карточка PWA — от одного до четырёх вопросов, у каждого не больше пятидесяти
/// вариантов. Схема обычным JSON: TypeBox здесь не нужен.
const ASK_USER_PARAMETERS = {
  type: "object",
  additionalProperties: false,
  properties: {
    questions: {
      type: "array",
      minItems: 1,
      maxItems: MAX_QUESTIONS,
      items: {
        type: "object",
        additionalProperties: false,
        properties: {
          question: { type: "string", minLength: 1 },
          header: { type: "string" },
          options: {
            type: "array",
            maxItems: MAX_QUESTION_OPTIONS,
            items: {
              type: "object",
              additionalProperties: false,
              properties: {
                label: { type: "string", minLength: 1 },
                description: { type: "string" },
              },
              required: ["label"],
            },
          },
          multi_select: { type: "boolean" },
          allow_custom: { type: "boolean" },
        },
        required: ["question"],
      },
    },
  },
  required: ["questions"],
};

/// Схема `todo_write`: полный список задач харнесса, а не доска плана. Массив
/// может быть пустым — это очистка панели. Пределы проверяются и здесь, и в
/// `execute`: схема только отсекает явно лишнее.
const TODO_PARAMETERS = {
  type: "object",
  additionalProperties: false,
  properties: {
    todos: {
      type: "array",
      maxItems: MAX_TODO_ITEMS,
      items: {
        type: "object",
        additionalProperties: false,
        properties: {
          content: { type: "string", minLength: 1 },
          status: { type: "string", enum: [...TODO_STATUSES] },
        },
        required: ["content", "status"],
      },
    },
  },
  required: ["todos"],
};

function isObject(value) {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

/// Пробелы ровно как у Rust `char::is_whitespace` (его зовёт `str::trim()` в
/// `gate.rs`): JS `trim()` не считает пробелом U+0085, а U+FEFF считает, и
/// расхождение давало бы успешный вызов без обновления списка.
const RUST_SPACE = /[\u0009-\u000D\u0020\u0085\u00A0\u1680\u2000-\u200A\u2028\u2029\u202F\u205F\u3000]/u;

function blank(text) {
  if (text.length === 0) return true;
  for (const char of text) {
    if (!RUST_SPACE.test(char)) return false;
  }
  return true;
}

/// Строка без одиночных суррогатов: такой текст не переживёт JSON-разбор в
/// воркере, а вызов не должен выглядеть успешным.
function wellFormed(text) {
  if (typeof text.isWellFormed === "function") return text.isWellFormed();
  for (let index = 0; index < text.length; index += 1) {
    const code = text.charCodeAt(index);
    if (code >= 0xd800 && code <= 0xdbff) {
      const next = text.charCodeAt(index + 1);
      if (!(next >= 0xdc00 && next <= 0xdfff)) return false;
      index += 1;
    } else if (code >= 0xdc00 && code <= 0xdfff) {
      return false;
    }
  }
  return true;
}

/// Строгая схема: любое расхождение делает политику неизвестной, а значит закрытой.
function validateControl(raw) {
  if (!isObject(raw)) return null;
  if (raw.version !== 1) return null;
  if (!Number.isInteger(raw.generation) || raw.generation < 0) return null;
  if (typeof raw.nonce !== "string" || raw.nonce.length === 0) return null;
  if (typeof raw.mode !== "string" || !MODES.has(raw.mode)) return null;
  if (!Array.isArray(raw.free_tools)) return null;
  for (const entry of raw.free_tools) {
    if (!isObject(entry)) return null;
    if (typeof entry.name !== "string" || entry.name.length === 0) return null;
    if (typeof entry.source !== "string" || entry.source.length === 0) return null;
    // MCP-инструменты: у всех серверов один `sourceInfo`, сервер доказывает `namespace`.
    if (entry.namespace !== undefined && (typeof entry.namespace !== "string" || entry.namespace.length === 0)) {
      return null;
    }
  }
  if (!Array.isArray(raw.mcp_allowed)) return null;
  if (!raw.mcp_allowed.every((namespace) => typeof namespace === "string" && namespace.length > 0)) {
    return null;
  }
  if (typeof raw.isolated !== "boolean") return null;
  if (!Array.isArray(raw.protected_paths)) return null;
  if (!raw.protected_paths.every((path) => typeof path === "string" && path.length > 0)) {
    return null;
  }
  return raw;
}

function readControl() {
  const path = process.env.CANTERLOT_PI_CONTROL;
  if (!path) return null;
  try {
    return validateControl(JSON.parse(readFileSync(path, "utf8")));
  } catch {
    return null;
  }
}

function sourceOf(pi, name) {
  const tools = pi.getAllTools();
  if (!Array.isArray(tools)) return null;
  const tool = tools.find((candidate) => candidate && candidate.name === name);
  const source = tool && tool.sourceInfo && tool.sourceInfo.path;
  return typeof source === "string" && source ? source : null;
}

/// Наше определение инструмента: объект схемы тот же, что мы передали в
/// `registerTool` (Pi отдаёт его же из `getAllTools()`). Источник и имя у чужого
/// расширения совпадают с нашими, поэтому доказывает только тождество схемы.
/// Без доказательства инструмент свободным не становится.
function ownTool(pi, name, parameters) {
  let tools;
  try {
    tools = pi.getAllTools();
  } catch {
    return false;
  }
  if (!Array.isArray(tools)) return false;
  const tool = tools.find((candidate) => candidate && candidate.name === name);
  return Boolean(tool && tool.parameters === parameters);
}

/// Сервер MCP-инструмента: инструменты всех серверов несут один `sourceInfo.path`,
/// а имя сервера есть только в `namespace` (`mcp__<сервер>`, алиас — само имя).
function namespaceOf(pi, name) {
  const tools = pi.getAllTools();
  if (!Array.isArray(tools)) return null;
  const tool = tools.find((candidate) => candidate && candidate.name === name);
  const namespace = tool && tool.namespace && tool.namespace.name;
  return typeof namespace === "string" && namespace ? namespace : null;
}

/// Путь разрешается как `dist/core/tools/path-utils.js`: снять `@`, привести
/// Unicode-пробелы к обычным, раскрыть `~`, затем разрешить от cwd.
function resolveArg(raw, cwd) {
  let path = typeof raw === "string" && raw.length > 0 ? raw : ".";
  path = path.replace(UNICODE_SPACES, " ");
  if (path.startsWith("@")) path = path.slice(1);
  if (path === "~") path = homedir();
  else if (path.startsWith("~/")) path = join(homedir(), path.slice(2));
  return resolve(cwd, path);
}

function real(path) {
  try {
    statSync(path);
    return realpathSync(path);
  } catch {
    return null;
  }
}

function protectedReal(path) {
  try {
    return realpathSync(path);
  } catch {
    return path;
  }
}

function inside(path, root) {
  if (!path || !root) return false;
  const prefix = root.endsWith(sep) ? root : root + sep;
  return path === root || path.startsWith(prefix);
}

function protectedRoots(control) {
  return control.protected_paths.map(protectedReal);
}

/// `read` и `ls` смотрят ровно свой путь; `grep`/`find` обходят каталог, поэтому
/// их корень не должен ни лежать в защищённом каталоге, ни быть его предком.
function scopeIsFree(toolName, input, control, cwd) {
  if (!PATH_TOOLS.has(toolName)) return true;
  const root = real(resolveArg(input && input.path, cwd));
  if (!root) return false;
  const roots = protectedRoots(control);
  if (roots.some((protectedRoot) => inside(root, protectedRoot))) return false;
  if (RECURSIVE_TOOLS.has(toolName)) {
    let isDirectory = false;
    try {
      isDirectory = statSync(root).isDirectory();
    } catch {
      return false;
    }
    if (isDirectory && roots.some((protectedRoot) => inside(protectedRoot, root))) {
      return false;
    }
  }
  return true;
}

function isFree(pi, control, toolName, input, cwd) {
  const entry = control.free_tools.find((candidate) => candidate.name === toolName);
  if (!entry) return false;
  if (sourceOf(pi, toolName) !== entry.source) return false;
  if (entry.namespace !== undefined && namespaceOf(pi, toolName) !== entry.namespace) return false;
  return scopeIsFree(toolName, input, control, cwd);
}

/// MCP-инструмент чужого сервера в изолированном исполнении. Имя проверяем
/// только как запасной признак: сервер берём из `namespace`, иначе сервер
/// без namespace нельзя отличить от нашего.
function foreignMcp(pi, control, toolName) {
  if (!control.isolated) return null;
  const namespace = namespaceOf(pi, toolName);
  if (namespace && namespace.startsWith("mcp__")) {
    return control.mcp_allowed.includes(namespace) ? null : namespace;
  }
  return toolName.startsWith("mcp__") ? "without namespace" : null;
}

/// Namespace всех MCP-инструментов, которые видит Pi.
function mcpNamespaces(pi) {
  const tools = pi.getAllTools();
  if (!Array.isArray(tools)) return [];
  const out = new Set();
  for (const tool of tools) {
    const namespace = tool && tool.namespace && tool.namespace.name;
    if (typeof namespace === "string" && namespace.startsWith("mcp__")) {
      out.add(namespace);
    }
  }
  return [...out].sort();
}

/// Наблюдение для сведений о сессии: только встроенный источник MCP и только
/// namespace из допуска этого исполнения. Готовность и изоляция по-прежнему
/// смотрят на `mcpNamespaces`, поэтому чужие namespace там видны как раньше.
function observedMcpNamespaces(pi, control) {
  const tools = pi.getAllTools();
  if (!Array.isArray(tools)) return [];
  const allowed = new Set(control.mcp_allowed);
  const out = new Set();
  for (const tool of tools) {
    const source = tool && tool.sourceInfo && tool.sourceInfo.path;
    if (source !== OBSERVED_MCP_SOURCE) continue;
    const namespace = tool && tool.namespace && tool.namespace.name;
    if (typeof namespace !== "string" || !namespace.startsWith("mcp__")) continue;
    if (namespace.length > MAX_TOOLS_NAMESPACE_CHARS) continue;
    if (!allowed.has(namespace)) continue;
    out.add(namespace);
    if (out.size >= MAX_TOOLS_NAMESPACES) break;
  }
  return [...out].sort();
}

function currentRuntime() {
  const shared = globalThis[RUNTIME_GLOBAL];
  return typeof shared === "string" && shared ? shared : null;
}

function noticeBase(control, event, runtime) {
  return {
    marker: GATE_MARKER,
    nonce: control.nonce,
    generation: control.generation,
    runtime,
    mode: control.mode,
    toolCallId: event.toolCallId,
    parentToolCallId: event.parentToolCallId ?? null,
    toolName: event.toolName,
  };
}

function notice(control, event, runtime, decision, input) {
  return JSON.stringify({ ...noticeBase(control, event, runtime), input, decision });
}

/// Тот же вид, что собирает воркер для карточки: по нему считается потолок.
function permissionPayload(toolName, toolCallId, input) {
  const payload = {
    tool_name: toolName,
    tool_use_id: toolCallId,
    agent: "orchestrator",
    deny_also_interrupts: false,
    input_full: true,
    input,
  };
  if (toolName === "bash") {
    payload.command =
      typeof input.command === "string" ? input.command : JSON.stringify(input.command ?? input);
  }
  if (toolName === "edit" || toolName === "write") {
    payload.input = { ...input, file_path: input.path ?? null };
  }
  return payload;
}

function blocked(reason) {
  return { block: true, reason };
}

/// Вопросы инструмента в форме карточки: id выдаём сами, чтобы ответы были
/// привязаны к позиции, а не к тексту.
function normalizeQuestions(params) {
  if (!isObject(params) || !Array.isArray(params.questions)) return null;
  if (params.questions.length < 1 || params.questions.length > MAX_QUESTIONS) return null;
  const out = [];
  for (let index = 0; index < params.questions.length; index += 1) {
    const raw = params.questions[index];
    if (!isObject(raw)) return null;
    const text = typeof raw.question === "string" ? raw.question.trim() : "";
    if (!text) return null;
    const options = [];
    if (raw.options !== undefined) {
      if (!Array.isArray(raw.options) || raw.options.length > MAX_QUESTION_OPTIONS) return null;
      for (const option of raw.options) {
        if (!isObject(option)) return null;
        const label = typeof option.label === "string" ? option.label.trim() : "";
        if (!label) return null;
        const description = typeof option.description === "string" ? option.description : "";
        options.push(description ? { label, description } : { label });
      }
    }
    out.push({
      id: `q${index}`,
      text,
      header: typeof raw.header === "string" ? raw.header : "",
      options,
      multi_select: raw.multi_select === true && options.length > 0,
      // Без вариантов ответить можно только текстом.
      allow_custom: raw.allow_custom === true || options.length === 0,
    });
  }
  return out;
}

function questionResult(questions, answers) {
  const lines = questions.map((question, index) => {
    const answer = answers[index];
    const text = Array.isArray(answer) ? answer.join(", ") : answer;
    return `${index + 1}. ${question.text}\n${text}`;
  });
  return {
    content: [{ type: "text", text: `The owner answered:\n${lines.join("\n")}` }],
    details: { answers },
  };
}

function cancelledResult() {
  return {
    content: [{ type: "text", text: "The owner cancelled the question. Continue without it." }],
    details: { cancelled: true },
  };
}

function errorResult(text) {
  return { content: [{ type: "text", text }], details: { error: true } };
}

/// Отказ списка задач: в ленте это ошибка вызова, а не успешная замена.
function todoError(text) {
  return {
    content: [{ type: "text", text }],
    details: { error: true, count: 0 },
    isError: true,
  };
}

/// Полный список из входа: пустой массив допустим и очищает панель. Любое
/// расхождение отклоняет весь вызов, чтобы старый список остался целым.
function normalizeTodos(params) {
  if (!isObject(params) || Object.keys(params).length !== 1) return null;
  const raw = params.todos;
  if (!Array.isArray(raw) || raw.length > MAX_TODO_ITEMS) return null;
  const items = [];
  for (const entry of raw) {
    if (!isObject(entry) || Object.keys(entry).length !== 2) return null;
    const content = typeof entry.content === "string" ? entry.content : null;
    if (content === null || !wellFormed(content) || blank(content) || content.includes("\0")) {
      return null;
    }
    if (Buffer.byteLength(content, "utf8") > MAX_TODO_TEXT_BYTES) return null;
    if (!TODO_STATUSES.has(entry.status)) return null;
    items.push({ content, status: entry.status });
  }
  return items;
}

/// Замена списка задач: вход уже проверен, дальше — одно уведомление с nonce.
/// Воркер применит его только к успешно завершённому вызову с тем же toolCallId.
function todoUpdate(ctx, toolCallId, params, runtime, stale) {
  if (stale()) return todoError("canterlot gate: session replaced");
  const control = readControl();
  if (!control) return todoError("canterlot gate: control file unavailable");
  const items = normalizeTodos(params);
  if (!items) return todoError(TODO_INVALID);
  const message = JSON.stringify({
    marker: TODO_MARKER,
    nonce: control.nonce,
    runtime,
    toolName: TODO_TOOL,
    toolCallId,
    items,
  });
  if (Buffer.byteLength(message, "utf8") > TODO_PAYLOAD_LIMIT) {
    return todoError("the task list is too large to show in the panel");
  }
  ctx.ui.notify(message, "info");
  const text =
    items.length === 0
      ? "Task list cleared."
      : `Task list updated: ${items.length} item${items.length === 1 ? "" : "s"}.`;
  return { content: [{ type: "text", text }], details: { count: items.length } };
}

/// Вопрос владельцу через гейт: карточка открывается уведомлением, значения
/// приходят ответами на `ctx.ui.select`/`ctx.ui.input`. Многовариантный ответ
/// передаётся JSON-массивом: select Pi возвращает любую строку, варианты он не
/// проверяет, а карточку собирает воркер из уведомления.
async function askUser(ctx, toolCallId, params, signal, runtime, stale) {
  if (stale()) return errorResult("canterlot gate: session replaced");
  const control = readControl();
  if (!control) return errorResult("canterlot gate: control file unavailable");
  const questions = normalizeQuestions(params);
  if (!questions) {
    return errorResult("ask_user takes 1 to 4 questions with non-empty text and options");
  }
  const notice = JSON.stringify({
    marker: QUESTION_MARKER,
    nonce: control.nonce,
    runtime,
    toolCallId,
    questions,
    agent: "orchestrator",
  });
  if (Buffer.byteLength(notice, "utf8") > PERMISSION_PAYLOAD_LIMIT) {
    return errorResult("questions are too large to show to the owner");
  }
  ctx.ui.notify(notice, "info");

  const title = QUESTION_TITLE + control.nonce;
  const answers = [];
  for (const question of questions) {
    let value;
    try {
      if (question.options.length > 0) {
        value = await ctx.ui.select(
          title,
          question.options.map((option) => option.label),
          { signal },
        );
      } else {
        value = await ctx.ui.input(title, question.header || "Answer", { signal });
      }
    } catch {
      return cancelledResult();
    }
    if (stale()) return cancelledResult();
    if (value === undefined || value === null) return cancelledResult();
    if (question.multi_select) {
      let parsed;
      try {
        parsed = typeof value === "string" ? JSON.parse(value) : value;
      } catch {
        return cancelledResult();
      }
      if (!Array.isArray(parsed) || parsed.length === 0) return cancelledResult();
      answers.push(parsed.map(String));
    } else {
      answers.push(String(value));
    }
  }

  if (stale()) return cancelledResult();
  ctx.ui.notify(
    JSON.stringify({
      marker: ANSWER_MARKER,
      nonce: control.nonce,
      runtime,
      toolCallId,
    }),
    "info",
  );
  return questionResult(questions, answers);
}

export default function gate(pi) {
  let runtime = currentRuntime() ?? crypto.randomUUID();
  const runtimeSeq = (Number(globalThis[RUNTIME_SEQ_GLOBAL]) || 0) + 1;
  globalThis[RUNTIME_SEQ_GLOBAL] = runtimeSeq;
  let live = true;
  let mcp = null;
  /// Последний отчёт о видимых MCP namespace: одинаковый снимок не повторяется.
  let mcpTools = null;

  const stale = () => {
    if (!live) return true;
    const shared = currentRuntime();
    return shared !== null && shared !== runtime;
  };
  const inputsOf = () => globalThis[FIRST_INPUTS]?.get(runtime);

  const stopMcp = (state = mcp) => {
    if (!state) return;
    state.live = false;
    if (state.timer) clearInterval(state.timer);
    if (mcp === state) mcp = null;
  };

  /// Полный снимок namespace, у инструментов которых есть `namespace.name`.
  /// Это последнее наблюдение, а не состояние соединения: сервер без
  /// инструментов просто не попадает в список. Отказ чтения или отправки не
  /// должен мешать готовности, ходу или таймеру готовности.
  const reportMcpTools = (ctx, control) => {
    if (!live || stale()) return;
    try {
      if (
        typeof runtime !== "string"
        || runtime.length === 0
        || runtime.length > MAX_TOOLS_RUNTIME_CHARS
      ) {
        return;
      }
      const namespaces = observedMcpNamespaces(pi, control);
      const text = JSON.stringify(namespaces);
      const status = MCP_TOOLS_PREFIX + runtime + ":" + control.nonce + ":" + text;
      if (status.length > MAX_TOOLS_STATUS_CHARS || status === mcpTools) return;
      ctx.ui.setStatus(MCP_TOOLS_STATUS, status);
      mcpTools = status;
    } catch {
      // Наблюдение необязательно: сырой текст ошибки не уходит владельцу.
    }
  };

  /// Готовность canterlot: он зарегистрировал хотя бы один инструмент. Отчёт
  /// отправляется после двух проверок подряд, чтобы собрать и серверы, которые
  /// подключаются рядом. Таймер живёт только до `session_shutdown`: после
  /// замены сессии захваченный `ctx` уже недействителен.
  const startMcp = (ctx, control) => {
    const state = { live: true, timer: null };
    let stable = 0;
    const timer = setInterval(() => {
      if (!state.live || mcp !== state || stale()) return;
      const namespaces = mcpNamespaces(pi);
      if (!namespaces.includes("mcp__canterlot")) return;
      stable += 1;
      if (stable < 2) return;
      stopMcp(state);
      ctx.ui.setStatus(
        "canterlot-mcp",
        "mcp-ready:" + control.nonce + ":" + JSON.stringify(namespaces),
      );
    }, 100);
    state.timer = timer;
    mcp = state;
    // Таймер готовности не должен держать процесс Pi после EOF.
    timer.unref?.();
  };

  pi.registerTool({
    name: "ask_user",
    label: "Ask user",
    description:
      "Ask the owner one to four questions with options or free text and wait for the answers.",
    promptSnippet: "Ask the owner a question and wait for the answer",
    parameters: ASK_USER_PARAMETERS,
    executionMode: "sequential",
    async execute(toolCallId, params, signal, _onUpdate, ctx) {
      return askUser(ctx, toolCallId, params, signal, runtime, stale);
    },
  });
  // Ближний список задач над вводом. Не доска плана: полный набор пунктов
  // хода, который заменяется целиком; пустой массив очищает панель.
  pi.registerTool({
    name: TODO_TOOL,
    label: "Todo list",
    description: TODO_DESCRIPTION,
    promptSnippet: TODO_SNIPPET,
    promptGuidelines: [
      "Call todo_write with the whole near-term list whenever a step starts or finishes; an empty todos array clears it.",
      "Keep todo_write for the current task; the project plan board is the canterlot plan_* tools.",
    ],
    parameters: TODO_PARAMETERS,
    executionMode: "sequential",
    // Pi приводит аргументы к схеме до `execute` (`content: 321` становится
    // строкой). Сырой вход проверяем здесь, до приведения: иначе испорченный
    // вызов вернул бы успех и ложное обновление.
    prepareArguments(raw) {
      if (normalizeTodos(raw) === null) throw new Error(TODO_INVALID);
      return raw;
    },
    async execute(toolCallId, params, _signal, _onUpdate, ctx) {
      return todoUpdate(ctx, toolCallId, params, runtime, stale);
    },
  });
  pi.on("session_start", async (_event, ctx) => {
    live = true;
    runtime = currentRuntime() ?? runtime;
    stopMcp();
    mcpTools = null;
    const control = readControl();
    if (!control) return;
    // Новый экземпляр рантайма: воркер закрывает карточки прежнего и не
    // принимает его подтверждения, хотя nonce и поколение те же.
    ctx.ui.setStatus(RUNTIME_STATUS, runtime + ":" + runtimeSeq);
    ctx.ui.setStatus("canterlot", "gate-ready:" + control.nonce);
    reportMcpTools(ctx, control);
    startMcp(ctx, control);
  });

  pi.on("session_shutdown", async () => {
    live = false;
    stopMcp();
    mcpTools = null;
  });

  // Граница хода — естественное обновление для серверов, чьи инструменты
  // появились после старта. Отдельного опроса или таймера здесь нет.
  pi.on("turn_end", async (_event, ctx) => {
    if (!live || stale()) return;
    const control = readControl();
    if (!control) return;
    reportMcpTools(ctx, control);
  });

  pi.on("tool_call", async (event, ctx) => {
    if (stale()) {
      return blocked("canterlot gate: session replaced");
    }
    const control = readControl();
    // Без валидной политики режим неизвестен: закрываем всё.
    if (!control) {
      return blocked("canterlot gate: control file unavailable");
    }
    const foreign = foreignMcp(pi, control, event.toolName);
    if (foreign) {
      return blocked(`MCP server ${foreign} is not allowed in this execution`);
    }
    if (control.mode === "owner" || control.mode === "bypass") {
      inputsOf()?.delete(event.toolCallId);
      return undefined;
    }

    // Свой вопрос никогда не просит разрешения и работает в read_only: он сам
    // показывает карточку владельцу. Карточку вызова отпускаем как свободную.
    if (event.toolName === "ask_user" && ownTool(pi, "ask_user", ASK_USER_PARAMETERS)) {
      inputsOf()?.delete(event.toolCallId);
      ctx.ui.notify(notice(control, event, runtime, "free", event.input), "info");
      return undefined;
    }

    // Список задач — внутренние метаданные сессии: ни файлов, ни оболочки, ни
    // сети он не трогает, поэтому свободен и в `read_only`, как `ask_user`.
    if (event.toolName === TODO_TOOL && ownTool(pi, TODO_TOOL, TODO_PARAMETERS)) {
      inputsOf()?.delete(event.toolCallId);
      ctx.ui.notify(notice(control, event, runtime, "free", event.input), "info");
      return undefined;
    }

    const inputs = inputsOf();
    const original = inputs && inputs.get(event.toolCallId);
    try {
      if (!original) {
        // Первый гейт не загрузился или не увидел вызов: доказывать нечего.
        return blocked("canterlot gate: first gate did not see this call");
      }
      if (event.input !== original) {
        return blocked("arguments were replaced by an extension; cannot approve");
      }
      let snapshot;
      try {
        snapshot = JSON.stringify(original);
      } catch {
        return blocked("arguments cannot be serialized; cannot approve");
      }
      const input = JSON.parse(snapshot);
      const cwd = process.cwd();
      const free = isFree(pi, control, event.toolName, original, cwd);

      if (free) {
        ctx.ui.notify(notice(control, event, runtime, "free", input), "info");
        return undefined;
      }
      if (control.mode === "read_only") {
        ctx.ui.notify(notice(control, event, runtime, "deny", input), "info");
        return blocked(`read-only mode: ${event.toolName} is not allowed`);
      }
      if (control.mode !== "ask") {
        ctx.ui.notify(notice(control, event, runtime, "deny", input), "info");
        return blocked("canterlot gate: unknown mode");
      }

      const payload = permissionPayload(event.toolName, event.toolCallId, input);
      const bytes = Buffer.byteLength(JSON.stringify(payload), "utf8");
      if (bytes > PERMISSION_PAYLOAD_LIMIT) {
        // В отказе нет входа: иначе он сам не влезет в карточку.
        ctx.ui.notify(
          JSON.stringify({
            marker: GATE_MARKER,
            nonce: control.nonce,
            generation: control.generation,
            runtime,
            mode: control.mode,
            toolCallId: event.toolCallId,
            toolName: event.toolName,
            decision: "deny",
            bytes,
          }),
          "info",
        );
        return blocked("arguments too large to approve in ask mode");
      }

      const dialogId = crypto.randomUUID();
      const message = JSON.stringify({
        ...noticeBase(control, event, runtime),
        input,
        decision: "ask",
        dialogId,
      });
      ctx.ui.notify(message, "info");
      let allowed = false;
      try {
        // Без срока: владелец отвечает с телефона сколько нужно. Сигнал хода
        // нужен, чтобы прерывание сняло вопрос, а не оставило его висеть.
        allowed = await ctx.ui.confirm(PERMISSION_TITLE + control.nonce, message, {
          signal: ctx.signal,
        });
      } catch {
        allowed = false;
      }

      // Ответ на карточку прежнего рантайма не разрешает вызов нового.
      if (stale()) {
        return blocked("canterlot gate: session replaced");
      }

      // Между показом карточки и ответом политика могла сузиться, а вход —
      // измениться. Сверяем и то, и другое до исполнения.
      if (JSON.stringify(original) !== snapshot) {
        ack(control, event, ctx, runtime, dialogId, false);
        return blocked("arguments changed while waiting for approval");
      }
      if (event.input !== original) {
        ack(control, event, ctx, runtime, dialogId, false);
        return blocked("arguments were replaced by an extension; cannot approve");
      }
      const after = readControl();
      if (!after) {
        ack(control, event, ctx, runtime, dialogId, false);
        return blocked("canterlot gate: control file unavailable");
      }
      if (after.generation !== control.generation) {
        const stillFree = isFree(pi, after, event.toolName, original, cwd);
        const allows =
          after.mode === "owner" || after.mode === "bypass" || stillFree;
        if (after.mode === "read_only" && !stillFree) {
          ack(after, event, ctx, runtime, dialogId, false);
          return blocked(`read-only mode: ${event.toolName} is not allowed`);
        }
        if (!allows && after.mode !== "ask") {
          ack(after, event, ctx, runtime, dialogId, false);
          return blocked("permission policy changed while waiting for approval");
        }
      }
      ack(after, event, ctx, runtime, dialogId, allowed === true);
      if (allowed === true) return undefined;
      return blocked("denied by the owner");
    } finally {
      inputs?.delete(event.toolCallId);
    }
  });

  // Свидетель покоя: обработчики и сокет появляются только при полном
  // окружении адаптера. Кадр статуса несёт лишь итоги (nonce, pid, сессию,
  // лист, счёт, дайджест канонических байтов без заголовка): содержимое
  // записей в кадр не попадает. Подтверждение приходит не промптом (он мог
  // бы стать входом модели), а приватным запросом по локальному сокету.
  const settled = settledConfig();
  if (settled) {
    let settledSeq = 0;
    let settledBound = null;
    let settledCtx = null;
    let settledServer = null;

    const capture = (ctx, kind, req) => {
      settledSeq += 1;
      const started = performance.now();
      const manager = ctx.sessionManager;
      const out = {
        v: 1,
        kind,
        seq: settledSeq,
        nonce: settled.nonce,
        pid: process.pid,
        sessionId: manager.getSessionId(),
        sessionFile: manager.getSessionFile() ?? null,
        cwd: manager.getCwd(),
        leaf: manager.getLeafId(),
        idle: ctx.isIdle(),
        pending: ctx.hasPendingMessages(),
      };
      if (req !== undefined) out.req = req;
      if (
        settledBound
        && (settledBound.sessionId !== out.sessionId || settledBound.sessionFile !== out.sessionFile)
      ) {
        out.boundMismatch = true;
      }
      // Runtime API 1.10.0: `getEntryCount` есть у рантайма, но отсутствует в
      // `ReadonlySessionManager`. Без него список клонировать нельзя: сначала
      // отказ по потолку числа, и лишь потом `getEntries`.
      const hasCountApi = typeof manager.getEntryCount === "function";
      out.hasCountApi = hasCountApi;
      try {
        if (stale()) throw settledRefuse("stale", null);
        if (!hasCountApi) throw settledRefuse("nocountapi", null);
        out.countApi = manager.getEntryCount();
        if (!Number.isInteger(out.countApi) || out.countApi < 0) throw settledRefuse("countapi", null);
        if (out.countApi > SETTLED_CAP_ENTRIES) throw settledRefuse("count-cap", null);
        if (typeof out.sessionFile !== "string" || out.sessionFile.length === 0) {
          throw settledRefuse("nopersist", null);
        }
        const entries = manager.getEntries();
        out.count = entries.length;
        if (entries.length !== out.countApi) throw settledRefuse("count-mismatch", null);
        if (entries.length > SETTLED_CAP_ENTRIES) throw settledRefuse("count-cap", null);
        const state = { nodes: 0, est: 0, est6: 0 };
        for (const entry of entries) {
          state.est += 1; // завершающий перевод строки
          settledValidateEntry(entry, state);
        }
        if (state.est > SETTLED_CAP_BYTES) throw settledRefuse("size", state);
        const hash = createHash("sha256");
        let bytes = 0;
        for (const entry of entries) {
          const line = JSON.stringify(entry) + "\n";
          bytes += Buffer.byteLength(line);
          if (bytes > SETTLED_CAP_BYTES) throw settledRefuse("size-post", state);
          hash.update(line);
        }
        out.digest = hash.digest("hex");
        out.canonicalBytes = bytes;
        out.nodes = state.nodes;
      } catch (error) {
        out.refused = (error && error.reason) || "throw";
        if (error && error.state) out.nodes = error.state.nodes;
      }
      out.ms = Math.round((performance.now() - started) * 10) / 10;
      try {
        ctx.ui.setStatus(SETTLED_STATUS, JSON.stringify(out));
      } catch {
        // Кадр не ушёл: адаптер просто не получит свидетеля и закроет ход без него.
      }
      return out;
    };

    const replySocket = (socket, payload) => {
      try {
        socket.end(JSON.stringify(payload) + "\n");
      } catch {
        try {
          socket.destroy();
        } catch {
          // Соединение уже закрыто.
        }
      }
    };

    // Границы канала подтверждения: одно соединение — один запрос, не более
    // четырёх одновременно, молчащее соединение гасится по сроку. Всё, что
    // сверх этого, уничтожается без ответа и без свидетеля.
    const SETTLED_MAX_SOCKETS = 4;
    const SETTLED_SOCKET_IDLE_MS = 5_000;
    let settledSockets = new Set();

    const ensureSettledServer = () => {
      if (settledServer) return;
      let server;
      try {
        server = createServer((socket) => {
          if (settledSockets.size >= SETTLED_MAX_SOCKETS) {
            try {
              socket.destroy();
            } catch {
              // Соединение уже закрыто.
            }
            return;
          }
          settledSockets.add(socket);
          let answered = false;
          const forget = () => {
            settledSockets.delete(socket);
          };
          socket.setTimeout(SETTLED_SOCKET_IDLE_MS, () => {
            try {
              socket.destroy();
            } catch {
              // Соединение уже закрыто.
            }
          });
          socket.on("close", forget);
          socket.on("error", () => {
            forget();
            try {
              socket.destroy();
            } catch {
              // Соединение уже закрыто.
            }
          });
          const chunks = [];
          let total = 0;
          socket.on("data", (chunk) => {
            if (answered) return;
            total += chunk.length;
            if (total > SETTLED_REQUEST_LIMIT) {
              answered = true;
              replySocket(socket, { ok: false });
              return;
            }
            chunks.push(chunk);
            const text = Buffer.concat(chunks).toString("utf8");
            const newline = text.indexOf("\n");
            if (newline < 0) return;
            answered = true;
            let request = null;
            try {
              request = JSON.parse(text.slice(0, newline));
            } catch {
              request = null;
            }
            if (
              !request
              || request.v !== 1
              || request.op !== "confirm"
              || request.nonce !== settled.nonce
              || typeof request.req !== "string"
              || !/^[A-Za-z0-9_-]{1,64}$/.test(request.req)
              || !settledCtx
              || stale()
            ) {
              replySocket(socket, { ok: false });
              return;
            }
            const out = capture(settledCtx, "confirm", request.req);
            replySocket(socket, { ok: true, seq: out.seq });
          });
        });
      } catch {
        return;
      }
      settledServer = server;
      server.on("error", () => {
        if (settledServer === server) settledServer = null;
      });
      try {
        server.listen(settled.socket, () => {
          try {
            chmodSync(settled.socket, 0o600);
          } catch {
            // Права сокета не меняем молча: адаптер сверяет только nonce.
          }
        });
      } catch {
        settledServer = null;
      }
    };

    const closeSettledServer = () => {
      const server = settledServer;
      settledServer = null;
      for (const socket of settledSockets) {
        try {
          socket.destroy();
        } catch {
          // Соединение уже закрыто.
        }
      }
      settledSockets.clear();
      if (!server) return;
      try {
        server.close();
      } catch {
        // Сервер уже закрыт.
      }
    };

    pi.on("session_start", async (_event, ctx) => {
      settledCtx = ctx;
      const manager = ctx.sessionManager;
      settledBound = {
        sessionId: manager.getSessionId(),
        sessionFile: manager.getSessionFile() ?? null,
      };
      ensureSettledServer();
      capture(ctx, "start");
    });

    pi.on("session_shutdown", async () => {
      settledCtx = null;
      settledBound = null;
      closeSettledServer();
    });

    pi.on("agent_settled", async (_event, ctx) => {
      settledCtx = ctx;
      capture(ctx, "settled");
    });
  }
}

function ack(control, event, ctx, runtime, dialogId, allowed) {
  ctx.ui.notify(
    JSON.stringify({
      marker: DECISION_MARKER,
      nonce: control.nonce,
      generation: control.generation,
      runtime,
      dialogId,
      toolCallId: event.toolCallId,
      allowed: allowed === true,
    }),
    "info",
  );
}
