// Первый гейт canterlot. Загружается путём через `-e`, до расширений владельца,
// и запоминает исходный объект `event.input` каждого вызова. Последний гейт
// сверяет с ним ссылку и снимок, поэтому подмена входа расширением не пройдёт.
//
// Собственной политики нет: в `owner`/`bypass` ничего не делает. Входы хранятся
// по экземпляру рантайма: после замены сессии поздняя очистка прежнего экземпляра
// не должна тронуть вызов нового с тем же id.

import { readFileSync } from "node:fs";

const FIRST_INPUTS = "__canterlotGateFirstInputs";
const RUNTIME_GLOBAL = "__canterlotGateRuntime";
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

function inputsOf(runtime) {
  globalThis[FIRST_INPUTS] ??= new Map();
  let inputs = globalThis[FIRST_INPUTS].get(runtime);
  if (!inputs) {
    inputs = new Map();
    globalThis[FIRST_INPUTS].set(runtime, inputs);
  }
  return inputs;
}

/// Диалоги гасятся на время до привязки stdin, затем восстанавливаются. Если
/// за это время пришёл новый `session_start` на том же объекте `ui`, ранняя
/// отмена не должна вернуть заглушки: восстанавливает только последняя.
const uiPatches = new WeakMap();

function quiesceDialogs(ctx) {
  const ui = ctx.ui;
  let patch = uiPatches.get(ui);
  if (!patch) {
    patch = {
      saved: {
        confirm: ui.confirm,
        select: ui.select,
        input: ui.input,
        editor: ui.editor,
      },
      token: 0,
    };
    uiPatches.set(ui, patch);
  }
  const token = ++patch.token;
  ui.confirm = async () => false;
  ui.select = async () => undefined;
  ui.input = async () => undefined;
  ui.editor = async () => undefined;
  setImmediate(() => {
    if (patch.token !== token) return;
    ui.confirm = patch.saved.confirm;
    ui.select = patch.saved.select;
    ui.input = patch.saved.input;
    ui.editor = patch.saved.editor;
    uiPatches.delete(ui);
  });
}

export default function gateFirst(pi) {
  const runtime = crypto.randomUUID();
  globalThis[RUNTIME_GLOBAL] = runtime;
  let live = true;

  pi.on("session_start", async (_event, ctx) => {
    live = true;
    const stale = globalThis[FIRST_INPUTS];
    if (stale instanceof Map) {
      for (const key of stale.keys()) {
        if (key !== runtime) stale.delete(key);
      }
    }
    globalThis[RUNTIME_GLOBAL] = runtime;
    // Pi привязывает stdin только после `session_start`. Диалог, открытый здесь
    // другим расширением, клиент ответить не может, и старт зависает. Гасим
    // такие диалоги на один оборот цикла, до привязки ввода.
    quiesceDialogs(ctx);

    const control = readControl();
    if (!control) return;
    ctx.ui.setStatus("canterlot-first", "ready:" + control.nonce);
  });

  pi.on("session_shutdown", async () => {
    live = false;
    globalThis[FIRST_INPUTS]?.delete(runtime);
    if (globalThis[RUNTIME_GLOBAL] === runtime) {
      globalThis[RUNTIME_GLOBAL] = undefined;
    }
  });

  pi.on("tool_call", async (event) => {
    if (!live || globalThis[RUNTIME_GLOBAL] !== runtime) return undefined;
    const control = readControl();
    if (!control) return undefined;
    if (control.mode !== "ask" && control.mode !== "read_only") return undefined;
    inputsOf(runtime).set(event.toolCallId, event.input);
    return undefined;
  });

  // Вызов мог закрыть более ранний обработчик: последний гейт тогда не придёт.
  pi.on("tool_execution_end", async (event) => {
    globalThis[FIRST_INPUTS]?.get(runtime)?.delete(event.toolCallId);
  });
}
