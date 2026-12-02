// Гейт canterlot как встроенное расширение Pi. Загружается последним, поэтому
// видит вход после всех расширений владельца. Политику не держит: каждый вызов
// читает pi-control.json, который воркер переписывает атомарно.
//
// Режимы:
//   owner, bypass — ничего не делает;
//   read_only     — свободные вызовы пропускает, остальные закрывает без вопроса;
//   ask           — свободные пропускает, остальные спрашивает у владельца.

import { readFileSync, realpathSync } from "node:fs";
import { resolve, sep } from "node:path";

const GATE_MARKER = "canterlot.gate";
const DECISION_MARKER = "canterlot.decision";
const PERMISSION_TITLE = "canterlot.permission:";
/// Потолок входа для карточки: запрос владельцу должен влезть в пакет хаба.
const ASK_INPUT_LIMIT = 240_000;
/// Инструменты чтения, у которых путь проверяется на защищённые каталоги.
const PATH_TOOLS = new Set(["read", "ls", "grep", "find"]);

function readControl() {
  const path = process.env.CANTERLOT_PI_CONTROL;
  if (!path) return null;
  try {
    const control = JSON.parse(readFileSync(path, "utf8"));
    if (!control || typeof control !== "object") return null;
    if (typeof control.nonce !== "string" || !control.nonce) return null;
    if (typeof control.mode !== "string") return null;
    return control;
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

/// Настоящий путь аргумента лежит в защищённом каталоге. Нерезрешимый путь
/// считается защищённым: без realpath нельзя доказать, что читать безопасно.
function hitsProtected(input, protectedPaths) {
  if (!input || typeof input !== "object") return false;
  const path = input.path;
  if (typeof path !== "string" || path.length === 0) return false;
  let real;
  try {
    real = realpathSync(resolve(process.cwd(), path));
  } catch {
    return true;
  }
  return protectedPaths.some((root) => {
    if (typeof root !== "string" || root.length === 0) return false;
    let protectedRoot = root;
    try {
      protectedRoot = realpathSync(root);
    } catch {
      // Каталога ещё нет: сравниваем как записан.
    }
    const prefix = protectedRoot.endsWith(sep) ? protectedRoot : protectedRoot + sep;
    return real === protectedRoot || real.startsWith(prefix);
  });
}

function isFree(pi, control, toolName, input) {
  const entries = Array.isArray(control.free_tools) ? control.free_tools : [];
  const entry = entries.find((candidate) => candidate && candidate.name === toolName);
  if (!entry || typeof entry.source !== "string") return false;
  if (sourceOf(pi, toolName) !== entry.source) return false;
  if (PATH_TOOLS.has(toolName) && hitsProtected(input, control.protected_paths ?? [])) {
    return false;
  }
  return true;
}

function notice(control, event, decision) {
  return JSON.stringify({
    marker: GATE_MARKER,
    nonce: control.nonce,
    toolCallId: event.toolCallId,
    parentToolCallId: event.parentToolCallId ?? null,
    toolName: event.toolName,
    input: event.input,
    decision,
  });
}

export default function gate(pi) {
  pi.on("session_start", async (_event, ctx) => {
    const control = readControl();
    if (!control) return;
    ctx.ui.setStatus("canterlot", "gate-ready:" + control.nonce);
  });

  pi.on("tool_call", async (event, ctx) => {
    const control = readControl();
    // Без контрольного файла режим неизвестен: закрываем всё. Явного
    // владельческого режима тут прочитать не из чего, поэтому отказ.
    if (!control) {
      return { block: true, reason: "canterlot gate: control file unavailable" };
    }
    if (control.mode === "owner" || control.mode === "bypass") {
      return undefined;
    }

    const free = isFree(pi, control, event.toolName, event.input);
    if (free) {
      ctx.ui.notify(notice(control, event, "free"), "info");
      return undefined;
    }
    if (control.mode === "read_only") {
      ctx.ui.notify(notice(control, event, "deny"), "info");
      return {
        block: true,
        reason: `read-only mode: ${event.toolName} is not allowed`,
      };
    }
    if (control.mode !== "ask") {
      ctx.ui.notify(notice(control, event, "deny"), "info");
      return { block: true, reason: "canterlot gate: unknown mode" };
    }

    let body;
    try {
      body = JSON.stringify(event.input);
    } catch {
      ctx.ui.notify(notice(control, event, "deny"), "info");
      return { block: true, reason: "arguments too large to approve in ask mode" };
    }
    if (Buffer.byteLength(body, "utf8") > ASK_INPUT_LIMIT) {
      ctx.ui.notify(notice(control, event, "deny"), "info");
      return { block: true, reason: "arguments too large to approve in ask mode" };
    }

    ctx.ui.notify(notice(control, event, "ask"), "info");
    let allowed = false;
    try {
      // Без срока: владелец отвечает с телефона сколько нужно. Сигнал хода
      // нужен, чтобы прерывание сняло вопрос, а не оставило его висеть.
      allowed = await ctx.ui.confirm(
        PERMISSION_TITLE + control.nonce,
        notice(control, event, "ask"),
        ctx.signal ? { signal: ctx.signal } : undefined,
      );
    } catch {
      allowed = false;
    }
    ctx.ui.notify(
      JSON.stringify({
        marker: DECISION_MARKER,
        nonce: control.nonce,
        toolCallId: event.toolCallId,
        allowed: allowed === true,
      }),
      "info",
    );
    if (allowed === true) return undefined;
    return { block: true, reason: "denied by the owner" };
  });
}
