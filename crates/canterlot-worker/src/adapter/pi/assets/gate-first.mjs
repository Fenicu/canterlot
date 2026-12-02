// Первый гейт canterlot. Загружается путём через `-e`, до расширений владельца,
// и запоминает исходный объект `event.input` каждого вызова. Последний гейт
// сверяет с ним ссылку и снимок, поэтому подмена входа расширением не пройдёт.
//
// Собственной политики нет: в `owner`/`bypass` ничего не делает.

import { readFileSync } from "node:fs";

const FIRST_INPUTS = "__canterlotGateFirstInputs";
const MODES = new Set(["owner", "ask", "bypass", "read_only"]);

function isObject(value) {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function validControl(raw) {
  if (!isObject(raw)) return null;
  if (raw.version !== 1) return null;
  if (!Number.isInteger(raw.generation) || raw.generation < 0) return null;
  if (typeof raw.nonce !== "string" || raw.nonce.length === 0) return null;
  if (typeof raw.mode !== "string" || !MODES.has(raw.mode)) return null;
  if (!Array.isArray(raw.free_tools)) return null;
  if (!raw.free_tools.every((entry) => isObject(entry) && typeof entry.name === "string" && entry.name.length > 0 && typeof entry.source === "string" && entry.source.length > 0)) return null;
  if (!Array.isArray(raw.protected_paths)) return null;
  if (!raw.protected_paths.every((path) => typeof path === "string" && path.length > 0)) return null;
  return raw;
}

function readControl() {
  const path = process.env.CANTERLOT_PI_CONTROL;
  if (!path) return null;
  try {
    return validControl(JSON.parse(readFileSync(path, "utf8")));
  } catch {
    return null;
  }
}

export default function gateFirst(pi) {
  pi.on("session_start", async (_event, ctx) => {
    // Pi привязывает stdin только после `session_start`. Диалог, открытый здесь
    // другим расширением, клиент ответить не может, и старт зависает. Гасим
    // такие диалоги на один оборот цикла, до привязки ввода.
    const ui = ctx.ui;
    const saved = {
      confirm: ui.confirm,
      select: ui.select,
      input: ui.input,
      editor: ui.editor,
    };
    ui.confirm = async () => false;
    ui.select = async () => undefined;
    ui.input = async () => undefined;
    ui.editor = async () => undefined;
    setImmediate(() => {
      ui.confirm = saved.confirm;
      ui.select = saved.select;
      ui.input = saved.input;
      ui.editor = saved.editor;
    });

    const control = readControl();
    if (!control) return;
    ctx.ui.setStatus("canterlot-first", "ready:" + control.nonce);
  });

  pi.on("tool_call", async (event) => {
    const control = readControl();
    if (!control) return undefined;
    if (control.mode !== "ask" && control.mode !== "read_only") return undefined;
    globalThis[FIRST_INPUTS] ??= new Map();
    globalThis[FIRST_INPUTS].set(event.toolCallId, event.input);
    return undefined;
  });

  // Вызов мог закрыть более ранний обработчик: последний гейт тогда не придёт.
  pi.on("tool_execution_end", async (event) => {
    globalThis[FIRST_INPUTS]?.delete(event.toolCallId);
  });
}
