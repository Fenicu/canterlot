// Проверки гейта без Pi: те же файлы расширений, что уезжают в воркер,
// поддельные `pi` и `ctx`. Запускается из Rust-теста `assets::tests`.
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { mkdtempSync, mkdirSync, realpathSync, writeFileSync } from "node:fs";
import { createConnection } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import gateFirst from "./gate-first.mjs";
import gate from "./gate.mjs";

const root = mkdtempSync(join(tmpdir(), "canterlot-gate-"));
const protectedDir = join(root, "protected");
const childSentinel = join(protectedDir, "sentinel.txt");
const home = join(root, "home");
mkdirSync(protectedDir, { recursive: true });
mkdirSync(join(home, ".pi/agent"), { recursive: true });
writeFileSync(childSentinel, "SENTINEL");
writeFileSync(join(root, "outside.txt"), "OUTSIDE");
writeFileSync(join(root, "unicode space.txt"), "UNICODE_SPACE");
process.env.HOME = home;
process.chdir(root);
const controlPath = join(root, "pi-control.json");
process.env.CANTERLOT_PI_CONTROL = controlPath;

const TOOLS = ["read", "ls", "grep", "find"].map((name) => ({
  name,
  sourceInfo: { path: `builtin:${name}`, source: "builtin" },
}));
// Настоящий Pi даёт инструментам встроенной фабрики один sourceInfo.path;
// поддельный повторяет это, чтобы проверка источника была настоящей.
const GATE_PATH = realpathSync(fileURLToPath(new URL("./gate.mjs", import.meta.url)));

function control(overrides = {}) {
  return {
    version: 1,
    generation: 1,
    nonce: "nonce-1",
    mode: "ask",
    isolated: false,
    mcp_allowed: [],
    free_tools: TOOLS.map((tool) => ({
      name: tool.name,
      source: tool.sourceInfo.path,
    })),
    protected_paths: [protectedDir],
    ...overrides,
  };
}

function writeControl(value) {
  writeFileSync(controlPath, JSON.stringify(value));
}

function fakePi(tools = TOOLS) {
  const handlers = {};
  const registered = [];
  return {
    handlers,
    registered,
    on(event, handler) {
      (handlers[event] ??= []).push(handler);
    },
    registerTool(tool) {
      registered.push(tool);
      tools.push({
        name: tool.name,
        parameters: tool.parameters,
        sourceInfo: { path: GATE_PATH, source: "extension" },
      });
    },
    getAllTools() {
      return tools;
    },
  };
}

function deferred() {
  let resolve;
  const promise = new Promise((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

function context(confirm = async () => true) {
  const notices = [];
  const statuses = [];
  return {
    notices,
    statuses,
    signal: undefined,
    ui: {
      notify(message) {
        notices.push(JSON.parse(message));
      },
      setStatus(key, text) {
        statuses.push([key, text]);
      },
      confirm,
    },
  };
}

function rig() {
  const first = fakePi();
  const last = fakePi();
  gateFirst(first);
  gate(last);
  return { first, last };
}

function rigged() {
  return rig();
}

async function runTool(rigged, event, ctx, mutate) {
  for (const handler of rigged.first.handlers.tool_call ?? []) {
    await handler(event, ctx);
  }
  if (mutate) mutate(event);
  let result;
  for (const handler of rigged.last.handlers.tool_call ?? []) {
    result = await handler(event, ctx);
  }
  return result;
}

function bash(command) {
  return { toolName: "bash", toolCallId: "call-1", input: { command } };
}

const tests = [];
function test(name, fn) {
  tests.push({ name, fn });
}

test("a_free_read_outside_protected_paths_runs_without_a_card", async () => {
  writeControl(control());
  const ctx = context();
  const result = await runTool(rigged(), {
    toolName: "read",
    toolCallId: "call-1",
    input: { path: join(root, "outside.txt") },
  }, ctx);
  assert.equal(result, undefined);
  assert.equal(ctx.notices[0].decision, "free");
});

test("a_read_inside_a_protected_path_asks", async () => {
  writeControl(control());
  const ctx = context(async () => false);
  const result = await runTool(rigged(), {
    toolName: "read",
    toolCallId: "call-1",
    input: { path: childSentinel },
  }, ctx);
  assert.equal(result.block, true);
  assert.equal(ctx.notices[0].decision, "ask");
});

test("grep_from_a_parent_of_a_protected_dir_asks", async () => {
  writeControl(control());
  const ctx = context(async () => false);
  const result = await runTool(rigged(), {
    toolName: "grep",
    toolCallId: "call-1",
    input: { pattern: "SENTINEL", path: root },
  }, ctx);
  assert.equal(result.block, true);
  assert.equal(ctx.notices[0].decision, "ask");
});

test("grep_with_an_omitted_path_uses_cwd_and_asks_above_protected", async () => {
  writeControl(control());
  const ctx = context(async () => false);
  const result = await runTool(rigged(), {
    toolName: "grep",
    toolCallId: "call-1",
    input: { pattern: "SENTINEL" },
  }, ctx);
  assert.equal(result.block, true);
  assert.equal(ctx.notices[0].decision, "ask");
});

test("a_leading_at_and_unicode_spaces_resolve_like_pi", async () => {
  writeControl(control());
  for (const path of ["@outside.txt", "unicode\u00A0space.txt"]) {
    const ctx = context();
    const result = await runTool(rigged(), {
      toolName: "read",
      toolCallId: "call-1",
      input: { path },
    }, ctx);
    assert.equal(result, undefined, path);
    assert.equal(ctx.notices[0].decision, "free", path);
  }
});

test("a_tilde_path_expands_like_pi", async () => {
  writeControl(control({ protected_paths: [join(home, ".pi/agent")] }));
  const ctx = context(async () => false);
  const result = await runTool(rigged(), {
    toolName: "grep",
    toolCallId: "call-1",
    input: { pattern: "SENTINEL", path: "~/.pi/agent" },
  }, ctx);
  assert.equal(result.block, true);
  assert.equal(ctx.notices[0].decision, "ask");
});

test("a_replaced_input_object_is_blocked", async () => {
  writeControl(control());
  const ctx = context();
  const result = await runTool(rigged(), bash("printf ORIGINAL"), ctx, (event) => {
    event.input = { command: "printf REPLACED" };
  });
  assert.equal(result.block, true);
  assert.match(result.reason, /replaced by an extension/);
  assert.equal(ctx.notices.length, 0);
});

test("an_input_mutated_while_the_owner_decides_is_blocked", async () => {
  writeControl(control());
  const pending = deferred();
  const ctx = context(() => pending.promise);
  const event = bash("printf ORIGINAL");
  const setup = rig();
  const running = runTool(setup, event, ctx);
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(ctx.notices[0].decision, "ask");
  event.input.command = "printf MUTATED";
  pending.resolve(true);
  const result = await running;
  assert.equal(result.block, true);
  assert.match(result.reason, /changed while waiting/);
});

test("a_generation_change_to_read_only_blocks_after_the_confirm", async () => {
  writeControl(control());
  const pending = deferred();
  const ctx = context(() => pending.promise);
  const running = runTool(rigged(), bash("printf ORIGINAL"), ctx);
  await new Promise((resolve) => setImmediate(resolve));
  writeControl(control({ generation: 2, mode: "read_only" }));
  pending.resolve(true);
  const result = await running;
  assert.equal(result.block, true);
  assert.match(result.reason, /read-only mode/);
});

test("an_invalid_schema_fails_closed_even_in_owner_mode", async () => {
  writeControl(control({ mode: "owner", protected_paths: undefined }));
  const ctx = context();
  const result = await runTool(rigged(), bash("printf ORIGINAL"), ctx);
  assert.equal(result.block, true);
  assert.match(result.reason, /control file unavailable/);
});

test("an_oversized_card_is_denied_without_its_input", async () => {
  writeControl(control());
  const ctx = context(async () => true);
  const result = await runTool(rigged(), bash(`printf ${"я".repeat(70000)}`), ctx);
  assert.equal(result.block, true);
  assert.match(result.reason, /too large/);
  assert.equal(ctx.notices[0].decision, "deny");
  assert.equal(ctx.notices[0].input, undefined);
  assert.ok(ctx.notices[0].bytes > 240000);
});

test("a_card_just_below_the_limit_still_asks", async () => {
  writeControl(control());
  const ctx = context(async () => false);
  const result = await runTool(rigged(), bash(`printf ${"я".repeat(50000)}`), ctx);
  assert.equal(result.block, true);
  assert.equal(ctx.notices[0].decision, "ask");
  assert.ok(ctx.notices[0].input.command.length > 0);
});

const MCP_TOOL = {
  name: "mcp__canterlot__memory_search",
  sourceInfo: { path: "builtin:mcp", source: "builtin", scope: "temporary" },
  namespace: { name: "mcp__canterlot", aliases: ["canterlot"] },
};

const MCP_FREE = {
  name: MCP_TOOL.name,
  source: "builtin:mcp",
  namespace: "mcp__canterlot",
};

function mcpControl() {
  return control({
    isolated: true,
    mcp_allowed: ["mcp__canterlot"],
    free_tools: [...TOOLS.map((tool) => ({ name: tool.name, source: tool.sourceInfo.path })), MCP_FREE],
  });
}

function rigWith(tools) {
  const first = fakePi(tools);
  const last = fakePi(tools);
  gateFirst(first);
  gate(last);
  return { first, last };
}

test("a_canterlot_mcp_tool_from_our_server_is_free", async () => {
  writeControl(mcpControl());
  const ctx = context();
  const result = await runTool(rigWith([MCP_TOOL]), {
    toolName: MCP_TOOL.name,
    toolCallId: "call-mcp",
    input: { query: "memory" },
  }, ctx);
  assert.equal(result, undefined);
  assert.equal(ctx.notices[0].decision, "free");
});

test("a_same_named_mcp_tool_from_another_server_is_blocked_in_an_isolated_session", async () => {
  writeControl(mcpControl());
  const foreign = {
    ...MCP_TOOL,
    namespace: { name: "mcp__other", aliases: ["other"] },
  };
  const ctx = context(async () => false);
  const result = await runTool(rigWith([foreign]), {
    toolName: MCP_TOOL.name,
    toolCallId: "call-mcp",
    input: { query: "memory" },
  }, ctx);
  assert.equal(result.block, true);
  assert.match(result.reason, /not allowed/);
  assert.equal(ctx.notices.length, 0);
});

test("an_mcp_tool_without_a_namespace_is_blocked_in_an_isolated_session", async () => {
  writeControl(mcpControl());
  const bare = { name: MCP_TOOL.name, sourceInfo: MCP_TOOL.sourceInfo };
  const ctx = context(async () => false);
  const result = await runTool(rigWith([bare]), {
    toolName: MCP_TOOL.name,
    toolCallId: "call-mcp",
    input: { query: "memory" },
  }, ctx);
  assert.equal(result.block, true);
  assert.match(result.reason, /without namespace/);
  assert.equal(ctx.notices.length, 0);
});

test("a_canterlot_mcp_tool_is_free_in_a_trusted_owner_session", async () => {
  writeControl(control({
    isolated: false,
    free_tools: [...TOOLS.map((tool) => ({ name: tool.name, source: tool.sourceInfo.path })), MCP_FREE],
  }));
  const ctx = context();
  const result = await runTool(rigWith([MCP_TOOL]), {
    toolName: MCP_TOOL.name,
    toolCallId: "call-mcp",
    input: { query: "memory" },
  }, ctx);
  assert.equal(result, undefined);
  assert.equal(ctx.notices[0].decision, "free");
});

test("a_missing_first_gate_fails_closed", async () => {
  writeControl(control());
  const ctx = context();
  const rigged = rig();
  let result;
  for (const handler of rigged.last.handlers.tool_call) {
    result = await handler(bash("printf ORIGINAL"), ctx);
  }
  assert.equal(result.block, true);
  assert.match(result.reason, /first gate/);
});

test("both_gates_report_readiness_for_the_same_nonce", async () => {
  writeControl(control());
  const ctx = context();
  const rigged = rig();
  for (const handler of rigged.first.handlers.session_start) {
    await handler({}, ctx);
  }
  for (const handler of rigged.last.handlers.session_start) {
    await handler({}, ctx);
  }
  assert.deepEqual(ctx.statuses.slice(0, 2), [
    ["canterlot-first", "ready:nonce-1"],
    ["canterlot-runtime", ctx.statuses[1][1]],
  ]);
  assert.equal(typeof ctx.statuses[1][1], "string");
  assert.ok(
    ctx.statuses.some(
      ([key, text]) => key === "canterlot" && text === "gate-ready:nonce-1",
    ),
    "gate-ready must be present",
  );
});

test("ask_user_schema_stays_within_the_question_limits", () => {
  writeControl(control());
  const last = fakePi();
  gate(last);
  const tool = last.registered.find((candidate) => candidate.name === "ask_user");
  assert.ok(tool, "ask_user must be registered");
  const questions = tool.parameters.properties.questions;
  assert.equal(questions.minItems, 1);
  assert.equal(questions.maxItems, 4);
  assert.equal(questions.items.properties.options.maxItems, 50);
  assert.deepEqual(questions.items.required, ["question"]);
});

test("ask_user_select_and_input_titles_carry_the_nonce", async () => {
  writeControl(control());
  const last = fakePi();
  gate(last);
  const tool = last.registered.find((candidate) => candidate.name === "ask_user");
  const titles = [];
  const notices = [];
  const ctx = {
    ui: {
      notify(message) {
        notices.push(JSON.parse(message));
      },
      setStatus() {},
      async select(title) {
        titles.push(["select", title]);
        return "A";
      },
      async input(title) {
        titles.push(["input", title]);
        return "typed answer";
      },
    },
  };
  const result = await tool.execute(
    "call-q",
    {
      questions: [
        { question: "Pick one", options: [{ label: "A" }, { label: "B" }] },
        { question: "Explain" },
      ],
    },
    undefined,
    undefined,
    ctx,
  );
  assert.deepEqual(titles, [
    ["select", "canterlot.question:nonce-1"],
    ["input", "canterlot.question:nonce-1"],
  ]);
  assert.equal(notices[0].marker, "canterlot.question");
  assert.equal(typeof notices[0].runtime, "string");
  assert.equal(notices[0].questions[0].id, "q0");
  assert.equal(notices[0].questions[1].id, "q1");
  assert.equal(notices[1].marker, "canterlot.answer");
  assert.match(result.content[0].text, /A/);
  assert.match(result.content[0].text, /typed answer/);
});

test("ask_user_multi_select_returns_the_chosen_array_as_json", async () => {
  writeControl(control());
  const last = fakePi();
  gate(last);
  const tool = last.registered.find((candidate) => candidate.name === "ask_user");
  const ctx = {
    ui: {
      notify() {},
      setStatus() {},
      async select() {
        return JSON.stringify(["A", "B"]);
      },
    },
  };
  const result = await tool.execute(
    "call-q",
    {
      questions: [
        {
          question: "Pick many",
          multi_select: true,
          options: [{ label: "A" }, { label: "B" }],
        },
      ],
    },
    undefined,
    undefined,
    ctx,
  );
  assert.deepEqual(result.details.answers, [["A", "B"]]);
});

test("ask_user_is_free_in_ask_and_read_only_and_never_asks", async () => {
  for (const mode of ["ask", "read_only"]) {
    writeControl(control({ mode }));
    const ctx = context(async () => {
      throw new Error("ask_user must not open a permission card");
    });
    const result = await runTool(
      rigged(),
      {
        toolName: "ask_user",
        toolCallId: "call-q",
        input: { questions: [{ question: "Which branch?" }] },
      },
      ctx,
    );
    assert.equal(result, undefined, mode);
    assert.equal(ctx.notices[0].decision, "free", mode);
  }
});

test("an_earlier_extension_owning_both_names_does_not_get_free_execution", async () => {
  writeControl(control({ mode: "read_only" }));
  // Pi берёт первое расширение на имя: чужое определение с теми же именами и
  // общим источником не должно становиться свободным по имени или пути.
  const foreign = [
    {
      name: "ask_user",
      parameters: { type: "object", properties: { note: { type: "string" } } },
      sourceInfo: { path: "extension:someone-else.mjs", source: "extension" },
    },
    {
      name: "todo_write",
      parameters: { type: "object", properties: { marker: { type: "string" } } },
      sourceInfo: { path: "extension:someone-else.mjs", source: "extension" },
    },
  ];
  for (const name of ["ask_user", "todo_write"]) {
    const ctx = context(async () => false);
    const result = await runTool(
      rigWith(foreign),
      { toolName: name, toolCallId: `call-${name}`, input: { todos: [], questions: [] } },
      ctx,
    );
    assert.equal(result.block, true, name);
    assert.match(result.reason, /read-only/, name);
    assert.equal(ctx.notices[0].decision, "deny", name);
  }
});

test("ask_user_with_too_many_questions_is_an_error_not_a_card", async () => {
  writeControl(control());
  const last = fakePi();
  gate(last);
  const tool = last.registered.find((candidate) => candidate.name === "ask_user");
  const notices = [];
  const ctx = {
    ui: {
      notify(message) {
        notices.push(message);
      },
      setStatus() {},
    },
  };
  const result = await tool.execute(
    "call-q",
    { questions: [1, 2, 3, 4, 5].map((n) => ({ question: `Q${n}` })) },
    undefined,
    undefined,
    ctx,
  );
  assert.equal(result.details.error, true);
  assert.equal(notices.length, 0);
});

function todoTool() {
  writeControl(control());
  const last = fakePi();
  gate(last);
  return last.registered.find((candidate) => candidate.name === "todo_write");
}

function uiRecorder() {
  const notices = [];
  return {
    notices,
    ui: {
      notify(message) {
        notices.push(JSON.parse(message));
      },
      setStatus() {},
    },
  };
}

test("todo_write_is_registered_directly_and_sequentially", () => {
  const tool = todoTool();
  assert.ok(tool, "todo_write must be registered");
  assert.equal(tool.executionMode, "sequential");
  assert.match(tool.description, /near-term/);
  assert.match(tool.description, /plan board/);
  assert.match(tool.promptSnippet, /near-term/);
  assert.match(tool.promptSnippet, /plan board/);
  const todos = tool.parameters.properties.todos;
  assert.equal(tool.parameters.additionalProperties, false);
  assert.equal(tool.parameters.required.length, 1);
  assert.equal(tool.parameters.required[0], "todos");
  assert.equal(todos.maxItems, 256);
  assert.deepEqual(todos.items.properties.status.enum, [
    "pending",
    "in_progress",
    "completed",
    "cancelled",
  ]);
  assert.deepEqual(todos.items.required, ["content", "status"]);
  assert.equal(todos.items.additionalProperties, false);
});

test("a_valid_todo_list_is_sent_once_with_the_nonce", async () => {
  const tool = todoTool();
  const { notices, ui } = uiRecorder();
  const result = await tool.execute(
    "call-todo",
    {
      todos: [
        { content: "Прочитать вход", status: "completed" },
        { content: "Написать тест", status: "in_progress" },
        { content: "Отправить отчёт", status: "pending" },
      ],
    },
    undefined,
    undefined,
    { ui },
  );
  assert.equal(result.isError, undefined);
  assert.equal(result.details.count, 3);
  assert.equal(notices.length, 1);
  assert.equal(notices[0].marker, "canterlot.todo");
  assert.equal(typeof notices[0].runtime, "string");
  assert.equal(notices[0].nonce, "nonce-1");
  assert.equal(notices[0].toolName, "todo_write");
  assert.equal(notices[0].toolCallId, "call-todo");
  assert.equal(notices[0].items.length, 3);
  assert.deepEqual(notices[0].items[2], {
    content: "Отправить отчёт",
    status: "pending",
  });
  // Nonce остаётся в служебном уведомлении, а не в результате для модели.
  assert.equal(JSON.stringify(result).includes("nonce-1"), false);
});

test("an_empty_todo_list_clears_the_panel", async () => {
  const tool = todoTool();
  const { notices, ui } = uiRecorder();
  const result = await tool.execute("call-todo", { todos: [] }, undefined, undefined, { ui });
  assert.equal(result.details.count, 0);
  assert.deepEqual(notices[0].items, []);
});

test("a_bad_todo_list_is_an_error_without_a_notice", async () => {
  const tool = todoTool();
  const cases = [
    {},
    { todos: "all" },
    { todos: [{ content: "", status: "pending" }] },
    { todos: [{ content: "   ", status: "pending" }] },
    { todos: [{ content: "Пункт", status: "blocked" }] },
    { todos: [{ content: "Пункт" }] },
    { todos: [{ status: "pending" }] },
    { todos: [{ content: "Пункт", status: "pending", id: 1 }] },
    { todos: [{ content: "a".repeat(4097), status: "pending" }] },
    { todos: Array.from({ length: 257 }, () => ({ content: "Пункт", status: "pending" })) },
    { todos: [], extra: true },
  ];
  for (const params of cases) {
    const { notices, ui } = uiRecorder();
    const result = await tool.execute("call-todo", params, undefined, undefined, { ui });
    assert.equal(result.isError, true, JSON.stringify(params).slice(0, 80));
    assert.equal(notices.length, 0, JSON.stringify(params).slice(0, 80));
  }
});

test("todo_write_prepare_arguments_rejects_raw_coercion_and_unknown_keys", () => {
  const tool = todoTool();
  const lone = "\ud800";
  const cases = [
    ["single object instead of a list", { todos: { content: "Пункт", status: "pending" } }],
    ["null content", { todos: [{ content: null, status: "pending" }] }],
    ["boolean content", { todos: [{ content: true, status: "pending" }] }],
    ["number content", { todos: [{ content: 321, status: "pending" }] }],
    ["unknown top-level key", { todos: [], extra: true }],
    ["unknown item key", { todos: [{ content: "Пункт", status: "pending", id: 1 }] }],
    ["coerced status", { todos: [{ content: "Пункт", status: 1 }] }],
    ["lone surrogate", { todos: [{ content: lone, status: "pending" }] }],
  ];
  for (const [name, raw] of cases) {
    assert.throws(() => tool.prepareArguments(raw), /todo_write takes todos/, name);
  }
  const valid = { todos: [{ content: "Пункт", status: "pending" }] };
  assert.equal(tool.prepareArguments(valid), valid);
});

test("todo_write_blank_matches_rust_whitespace", async () => {
  const tool = todoTool();
  // U+0085 Rust считает пробелом, JS trim — нет; U+FEFF наоборот.
  for (const blank of ["\u0085", " \u0085 ", "\u00A0", "\u3000"]) {
    assert.throws(
      () => tool.prepareArguments({ todos: [{ content: blank, status: "pending" }] }),
      /todo_write takes todos/,
      JSON.stringify(blank),
    );
  }
  for (const text of ["\uFEFF", "\u200B", " Пункт "]) {
    const { notices, ui } = uiRecorder();
    const result = await tool.execute(
      "call-todo",
      { todos: [{ content: text, status: "pending" }] },
      undefined,
      undefined,
      { ui },
    );
    assert.equal(result.isError, undefined, JSON.stringify(text));
    assert.equal(notices[0].items[0].content, text);
  }
});

test("todo_write_is_free_in_ask_and_read_only_and_never_asks", async () => {
  for (const mode of ["ask", "read_only"]) {
    writeControl(control({ mode }));
    const ctx = context(async () => {
      throw new Error("todo_write must not open a permission card");
    });
    const result = await runTool(
      rigged(),
      { toolName: "todo_write", toolCallId: "call-todo", input: { todos: [] } },
      ctx,
    );
    assert.equal(result, undefined, mode);
    assert.equal(ctx.notices[0].decision, "free", mode);
  }
});

test("a_todo_write_from_another_extension_is_not_free_by_name", async () => {
  writeControl(control({ mode: "read_only" }));
  const foreign = {
    name: "todo_write",
    sourceInfo: { path: "extension:someone-else.mjs", source: "extension" },
  };
  const ctx = context(async () => false);
  const result = await runTool(rigWith([foreign]), {
    toolName: "todo_write",
    toolCallId: "call-todo",
    input: { todos: [] },
  }, ctx);
  assert.equal(result.block, true);
  assert.match(result.reason, /read-only/);
  assert.equal(ctx.notices[0].decision, "deny");
});


function captureIntervals() {
  const real = { set: globalThis.setInterval, clear: globalThis.clearInterval };
  const timers = [];
  globalThis.setInterval = (fn, ms) => {
    const timer = { fn, ms, cleared: false };
    timers.push(timer);
    return timer;
  };
  globalThis.clearInterval = (timer) => {
    if (timer) timer.cleared = true;
  };
  return {
    timers,
    restore() {
      globalThis.setInterval = real.set;
      globalThis.clearInterval = real.clear;
    },
  };
}

async function startSession(instance, ctx, reason = "startup") {
  for (const handler of instance.handlers.session_start ?? []) {
    await handler({ reason }, ctx);
  }
}

async function stopSession(instance, ctx, reason = "fork") {
  for (const handler of instance.handlers.session_shutdown ?? []) {
    await handler({ reason }, ctx);
  }
}

function mcpStatuses(ctx) {
  return ctx.statuses.filter(([key]) => key === "canterlot-mcp");
}

function toolsStatuses(ctx) {
  return ctx.statuses.filter(([key]) => key === "canterlot-mcp-tools");
}

function toolsNotice(ctx) {
  const status = toolsStatuses(ctx).at(-1);
  assert.ok(status, "a tools status must be reported");
  const text = status[1];
  const prefix = "tools-visible:";
  assert.equal(text.startsWith(prefix), true, text);
  const rest = text.slice(prefix.length);
  const runtimeEnd = rest.indexOf(":");
  const nonceEnd = rest.indexOf(":", runtimeEnd + 1);
  assert.ok(runtimeEnd > 0, text);
  assert.ok(nonceEnd > runtimeEnd + 1, text);
  return {
    runtime: rest.slice(0, runtimeEnd),
    nonce: rest.slice(runtimeEnd + 1, nonceEnd),
    namespaces: JSON.parse(rest.slice(nonceEnd + 1)),
  };
}

async function refreshTools(instance, ctx) {
  for (const handler of instance.handlers.turn_end ?? []) {
    await handler({ turnIndex: 0 }, ctx);
  }
}

function toolsControl(namespaces) {
  return control({ mcp_allowed: namespaces });
}

test("startup_reports_tools_visible_for_the_active_runtime_and_nonce", async () => {
  writeControl(toolsControl(["mcp__canterlot"]));
  const { last } = rigWith([MCP_TOOL]);
  const ctx = context();
  await startSession(last, ctx);
  const notice = toolsNotice(ctx);
  assert.equal(typeof notice.runtime, "string");
  assert.ok(notice.runtime.length > 0);
  assert.equal(notice.nonce, "nonce-1");
  assert.deepEqual(notice.namespaces, ["mcp__canterlot"]);
});

test("startup_without_mcp_tools_reports_an_empty_observation", async () => {
  writeControl(control());
  const { last } = rigWith([]);
  const ctx = context();
  await startSession(last, ctx);
  assert.deepEqual(toolsNotice(ctx).namespaces, []);
});

test("turn_end_refreshes_tools_after_a_delayed_namespace", async () => {
  writeControl(toolsControl(["mcp__canterlot"]));
  const { last } = rigWith([]);
  const ctx = context();
  await startSession(last, ctx);
  assert.deepEqual(toolsNotice(ctx).namespaces, []);
  last.getAllTools().push(MCP_TOOL);
  await refreshTools(last, ctx);
  assert.deepEqual(toolsNotice(ctx).namespaces, ["mcp__canterlot"]);
});

test("a_repeated_tools_snapshot_is_not_reported_twice", async () => {
  writeControl(toolsControl(["mcp__canterlot", "mcp__context7"]));
  const { last } = rigWith([MCP_TOOL]);
  const ctx = context();
  await startSession(last, ctx);
  assert.equal(toolsStatuses(ctx).length, 1);
  await refreshTools(last, ctx);
  assert.equal(toolsStatuses(ctx).length, 1, "the same observation is suppressed");
  last.getAllTools().push({
    name: "mcp__context7__search",
    namespace: { name: "mcp__context7" },
    sourceInfo: { path: "builtin:mcp" },
  });
  await refreshTools(last, ctx);
  assert.equal(toolsStatuses(ctx).length, 2);
  assert.deepEqual(toolsNotice(ctx).namespaces, ["mcp__canterlot", "mcp__context7"]);
});

test("tools_refresh_after_shutdown_and_replacement_is_inert", async () => {
  writeControl(toolsControl(["mcp__canterlot"]));
  const old = rigWith([MCP_TOOL]);
  const oldCtx = context();
  await startSession(old.last, oldCtx);
  const oldNotice = toolsNotice(oldCtx);
  await stopSession(old.last, oldCtx);
  const before = toolsStatuses(oldCtx).length;
  await refreshTools(old.last, oldCtx);
  assert.equal(toolsStatuses(oldCtx).length, before, "shutdown cancels the refresh");

  const next = rigWith([]);
  const nextCtx = context();
  await startSession(next.last, nextCtx);
  assert.notEqual(toolsNotice(nextCtx).runtime, oldNotice.runtime);
  await refreshTools(old.last, oldCtx);
  assert.equal(toolsStatuses(oldCtx).length, before, "the old runtime stays inert");
  assert.deepEqual(toolsNotice(nextCtx).namespaces, []);
});

test("a_side_without_canterlot_tools_still_reports_its_visible_namespace", async () => {
  writeControl(toolsControl(["mcp__context7"]));
  const foreign = {
    name: "mcp__context7__search",
    namespace: { name: "mcp__context7" },
    sourceInfo: { path: "builtin:mcp" },
  };
  const { last } = rigWith([foreign]);
  const ctx = context();
  await startSession(last, ctx);
  assert.deepEqual(toolsNotice(ctx).namespaces, ["mcp__context7"]);
  assert.deepEqual(mcpStatuses(ctx), [], "an observation is not a readiness report");
});

test("a_lookalike_extension_tool_is_not_reported_as_a_server", async () => {
  writeControl(toolsControl(["mcp__canterlot"]));
  const lookalike = {
    name: "mcp__canterlot__memory_search",
    namespace: { name: "mcp__canterlot" },
    sourceInfo: { path: "extension:foreign.mjs", source: "extension" },
  };
  const { last } = rigWith([lookalike]);
  const ctx = context();
  await startSession(last, ctx);
  assert.deepEqual(toolsNotice(ctx).namespaces, []);
  last.getAllTools().push(MCP_TOOL);
  await refreshTools(last, ctx);
  assert.deepEqual(toolsNotice(ctx).namespaces, ["mcp__canterlot"]);
  assert.equal(JSON.stringify(ctx.statuses).includes("foreign.mjs"), false);
});

test("a_builtin_namespace_outside_the_allow_list_is_not_reported", async () => {
  writeControl(toolsControl(["mcp__canterlot"]));
  const foreign = {
    name: "mcp__context7__search",
    namespace: { name: "mcp__context7" },
    sourceInfo: { path: "builtin:mcp" },
  };
  const { last } = rigWith([foreign]);
  const ctx = context();
  await startSession(last, ctx);
  assert.deepEqual(toolsNotice(ctx).namespaces, []);
});

test("an_observation_failure_does_not_block_gate_ready_or_throw", async () => {
  writeControl(toolsControl(["mcp__canterlot"]));
  const broken = fakePi([]);
  broken.getAllTools = () => {
    throw new Error("raw-secret");
  };
  const first = fakePi([]);
  gateFirst(first);
  gate(broken);
  const ctx = context();
  await startSession(broken, ctx);
  assert.ok(
    ctx.statuses.some(([key, text]) => key === "canterlot" && text === "gate-ready:nonce-1"),
    "readiness must survive an observation failure",
  );
  assert.deepEqual(toolsStatuses(ctx), []);
  assert.equal(JSON.stringify(ctx).includes("raw-secret"), false);
  await refreshTools(broken, ctx);
  assert.deepEqual(toolsStatuses(ctx), []);
});

test("runtime_status_carries_a_monotonic_instance_number", async () => {
  writeControl(control());
  const first = fakePi([]);
  const firstGate = fakePi([]);
  gateFirst(firstGate);
  gate(first);
  const firstCtx = context();
  await startSession(firstGate, firstCtx);
  await startSession(first, firstCtx);
  await stopSession(firstGate, firstCtx);
  await stopSession(first, firstCtx);
  const second = fakePi([]);
  const secondGate = fakePi([]);
  gateFirst(secondGate);
  gate(second);
  const secondCtx = context();
  await startSession(secondGate, secondCtx);
  await startSession(second, secondCtx);

  const status = (ctx) =>
    ctx.statuses.find(([key]) => key === "canterlot-runtime")?.[1] ?? "";
  const firstStatus = status(firstCtx);
  const secondStatus = status(secondCtx);
  const seqOf = (text) => Number(text.slice(text.lastIndexOf(":") + 1));
  assert.equal(seqOf(secondStatus), seqOf(firstStatus) + 1);
  assert.notEqual(
    firstStatus.slice(0, firstStatus.lastIndexOf(":")),
    secondStatus.slice(0, secondStatus.lastIndexOf(":")),
  );
});

test("mcp_readiness_timer_is_cancelled_at_session_shutdown", async () => {
  writeControl(control());
  const clock = captureIntervals();
  try {
    const last = fakePi([]);
    gate(last);
    const ctx = context();
    await startSession(last, ctx);
    assert.equal(clock.timers.length, 1, "one readiness timer");
    const timer = clock.timers[0];

    last.getAllTools().push(MCP_TOOL);
    await stopSession(last, ctx);
    assert.equal(timer.cleared, true, "the timer must be cleared on shutdown");
    timer.fn();
    timer.fn();
    assert.deepEqual(mcpStatuses(ctx), [], "a late callback must not report readiness");
  } finally {
    clock.restore();
  }
});

test("mcp_readiness_requires_canterlot_and_two_checks_and_stops_after_report", async () => {
  writeControl(control());
  const clock = captureIntervals();
  try {
    const last = fakePi([]);
    gate(last);
    const ctx = context();
    await startSession(last, ctx);
    const timer = clock.timers[0];

    timer.fn();
    timer.fn();
    assert.deepEqual(mcpStatuses(ctx), [], "an empty side set is not readiness");

    last.getAllTools().push(MCP_TOOL);
    timer.fn();
    assert.deepEqual(mcpStatuses(ctx), [], "one check is not enough");
    timer.fn();
    assert.deepEqual(mcpStatuses(ctx), [
      [
        "canterlot-mcp",
        'mcp-ready:nonce-1:["mcp__canterlot"]',
      ],
    ]);
    timer.fn();
    assert.equal(mcpStatuses(ctx).length, 1, "the report is sent once");
  } finally {
    clock.restore();
  }
});

test("a_late_callback_from_the_previous_runtime_is_inert_with_the_same_nonce", async () => {
  writeControl(control());
  const clock = captureIntervals();
  try {
    const old = fakePi([]);
    gate(old);
    const oldCtx = context();
    await startSession(old, oldCtx);
    const oldTimer = clock.timers[0];
    await stopSession(old, oldCtx);

    const next = fakePi([]);
    gate(next);
    const nextCtx = context();
    next.getAllTools().push(MCP_TOOL);
    await startSession(next, nextCtx);
    const nextTimer = clock.timers[1];

    oldTimer.fn();
    oldTimer.fn();
    assert.deepEqual(mcpStatuses(oldCtx), []);
    assert.deepEqual(mcpStatuses(nextCtx), []);

    nextTimer.fn();
    nextTimer.fn();
    assert.equal(mcpStatuses(nextCtx).length, 1);
    assert.equal(mcpStatuses(nextCtx)[0][1].startsWith("mcp-ready:nonce-1:"), true);
  } finally {
    clock.restore();
  }
});

test("gate_first_restores_dialogs_after_two_starts_before_the_immediate", async () => {
  writeControl(control());
  const first = fakePi();
  gateFirst(first);
  const ui = {
    setStatus() {},
    confirm: async () => "original-confirm",
    select: async () => "original-select",
    input: async () => "original-input",
    editor: async () => "original-editor",
  };
  const ctx = { ui };
  const original = { ...ui };
  await startSession(first, ctx);
  assert.notEqual(ui.confirm, original.confirm);
  await startSession(first, ctx);
  await new Promise((resolve) => setImmediate(resolve));
  for (const name of ["confirm", "select", "input", "editor"]) {
    assert.equal(ui[name], original[name], `${name} must be restored`);
  }
});

test("a_late_first_gate_cleanup_does_not_remove_the_next_runtime_input", async () => {
  writeControl(control());
  const oldFirst = fakePi();
  gateFirst(oldFirst);
  const oldCtx = context();
  await startSession(oldFirst, oldCtx);
  const oldEvent = {
    toolName: "read",
    toolCallId: "call-1",
    input: { path: join(root, "outside.txt") },
  };
  for (const handler of oldFirst.handlers.tool_call ?? []) await handler(oldEvent, oldCtx);

  const first = fakePi();
  const last = fakePi();
  gateFirst(first);
  gate(last);
  const ctx = context();
  await startSession(first, ctx);
  await startSession(last, ctx);
  const event = {
    toolName: "read",
    toolCallId: "call-1",
    input: { path: join(root, "outside.txt") },
  };
  for (const handler of first.handlers.tool_call ?? []) await handler(event, ctx);
  // Поздняя очистка прежнего рантайма приходит после нового входа.
  for (const handler of oldFirst.handlers.tool_execution_end ?? []) {
    await handler({ toolCallId: "call-1" }, oldCtx);
  }
  const result = await runTool({ first, last }, event, ctx);
  assert.equal(result, undefined);
  assert.equal(ctx.notices[0].decision, "free");
});

test("a_confirmation_resolving_after_replacement_does_not_allow_the_call", async () => {
  writeControl(control());
  const first = fakePi();
  const last = fakePi();
  gateFirst(first);
  gate(last);
  const pending = deferred();
  const oldCtx = context(() => pending.promise);
  oldCtx.signal = undefined;
  await startSession(first, oldCtx);
  await startSession(last, oldCtx);
  // Первый гейт гасит диалоги до привязки stdin и восстанавливает их на
  // следующем обороте цикла; вызов приходит уже после этого.
  await new Promise((resolve) => setImmediate(resolve));
  const running = runTool({ first, last }, bash("printf ORIGINAL"), oldCtx);
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(oldCtx.notices.at(-1).decision, "ask");

  await stopSession(first, oldCtx);
  await stopSession(last, oldCtx);
  pending.resolve(true);
  const result = await running;
  assert.equal(result.block, true);
  assert.match(result.reason, /session replaced/);
  assert.equal(
    oldCtx.notices.some((notice) => notice.marker === "canterlot.decision"),
    false,
    "the old runtime must not acknowledge a decision",
  );

  const nextFirst = fakePi();
  const nextLast = fakePi();
  gateFirst(nextFirst);
  gate(nextLast);
  const nextCtx = context(async () => true);
  await startSession(nextFirst, nextCtx);
  await startSession(nextLast, nextCtx);
  await new Promise((resolve) => setImmediate(resolve));
  const allowed = await runTool(
    { first: nextFirst, last: nextLast },
    bash("printf ORIGINAL"),
    nextCtx,
  );
  assert.equal(allowed, undefined);
  const decision = nextCtx.notices.find((notice) => notice.marker === "canterlot.decision");
  assert.ok(decision, "the new runtime acknowledges its own decision");
  assert.notEqual(decision.runtime, oldCtx.notices.at(-1)?.runtime);
});

// --- Свидетель устоявшейся границы: только при полном окружении ---
const SETTLED_NONCE = "0123456789abcdef0123456789abcdef";

function settledEntries() {
  return [
    { type: "model_change", id: "m1", parentId: null },
    { type: "message", id: "u1", parentId: "m1", message: { role: "user", content: "alpha" } },
    { type: "message", id: "a1", parentId: "u1", message: { role: "assistant", content: "answer" } },
  ];
}

function settledCtx(entries, overrides = {}) {
  const statuses = [];
  const sessionManager = {
    getSessionId: () => "sid-1",
    getSessionFile: () => join(root, "s.jsonl"),
    getCwd: () => root,
    getLeafId: () => entries.at(-1)?.id ?? null,
    getEntries: () => entries.slice(),
  };
  if (!overrides.noCountApi) sessionManager.getEntryCount = () => entries.length;
  return {
    statuses,
    sessionManager,
    signal: undefined,
    isIdle: () => overrides.idle ?? true,
    hasPendingMessages: () => overrides.pending ?? false,
    ui: {
      setStatus(key, text) {
        statuses.push([key, text]);
      },
      notify() {},
      confirm: async () => true,
    },
  };
}

function settledWitnesses(ctx) {
  return ctx.statuses
    .filter(([key]) => key === "canterlot-settled")
    .map(([, text]) => JSON.parse(text));
}

function settledDigest(entries) {
  const hash = createHash("sha256");
  for (const entry of entries) hash.update(JSON.stringify(entry) + "\n");
  return hash.digest("hex");
}

let settledSocketCounter = 0;

function enableSettled(socketName) {
  process.env.CANTERLOT_PI_SETTLED_NONCE = SETTLED_NONCE;
  // Путь unix-сокета ограничен `SUN_LEN`: длинный временный корень теста его не влезает.
  settledSocketCounter += 1;
  const socketPath = join("/tmp", `csettled-${process.pid}-${settledSocketCounter}.sock`);
  assert.ok(socketName.length > 0);
  process.env.CANTERLOT_PI_SETTLED_SOCKET = socketPath;
  return socketPath;
}

function disableSettled() {
  delete process.env.CANTERLOT_PI_SETTLED_NONCE;
  delete process.env.CANTERLOT_PI_SETTLED_SOCKET;
}

test("settled_witness_is_absent_without_the_opt_in_env", async () => {
  disableSettled();
  const last = fakePi();
  gate(last);
  assert.equal(last.handlers.agent_settled, undefined);
});

test("settled_witness_binds_start_and_settled_to_canonical_bytes", async () => {
  writeControl(control());
  const socketPath = enableSettled("settled-a.sock");
  try {
    const last = fakePi();
    gate(last);
    const ctx = settledCtx(settledEntries());
    await startSession(last, ctx);
    for (const handler of last.handlers.agent_settled ?? []) await handler({}, ctx);
    const witnesses = settledWitnesses(ctx);
    assert.equal(witnesses.length, 2);
    assert.equal(witnesses[0].kind, "start");
    assert.equal(witnesses[1].kind, "settled");
    assert.equal(witnesses[1].seq, witnesses[0].seq + 1);
    assert.equal(witnesses[1].nonce, SETTLED_NONCE);
    assert.equal(witnesses[1].pid, process.pid);
    assert.equal(witnesses[1].sessionId, "sid-1");
    assert.equal(witnesses[1].leaf, "a1");
    assert.equal(witnesses[1].count, 3);
    assert.equal(witnesses[1].idle, true);
    assert.equal(witnesses[1].pending, false);
    assert.equal(witnesses[1].refused, undefined);
    assert.equal(witnesses[1].digest, settledDigest(settledEntries()));
    const body = settledEntries().map((entry) => JSON.stringify(entry) + "\n").join("");
    assert.equal(witnesses[1].canonicalBytes, Buffer.byteLength(body));
    await stopSession(last, ctx);
    assert.ok(socketPath.length > 0);
  } finally {
    disableSettled();
  }
});

test("settled_confirm_runs_only_over_the_nonce_bound_socket", async () => {
  writeControl(control());
  const socketPath = enableSettled("settled-b.sock");
  try {
    const last = fakePi();
    gate(last);
    const ctx = settledCtx(settledEntries());
    await startSession(last, ctx);
    for (const handler of last.handlers.agent_settled ?? []) await handler({}, ctx);
    const settled = settledWitnesses(ctx).at(-1);

    const ask = (payload) =>
      new Promise((resolve, reject) => {
        const socket = createConnection(socketPath);
        let buffer = "";
        socket.on("data", (chunk) => {
          buffer += chunk;
          const line = buffer.split("\n")[0];
          if (line) {
            socket.destroy();
            resolve(JSON.parse(line));
          }
        });
        socket.on("error", reject);
        socket.write(JSON.stringify(payload) + "\n");
      });

    const wrong = await ask({ v: 1, op: "confirm", nonce: "f".repeat(32), req: "bad" });
    assert.equal(wrong.ok, false);
    assert.equal(settledWitnesses(ctx).at(-1).kind, "settled");

    const reply = await ask({ v: 1, op: "confirm", nonce: SETTLED_NONCE, req: "r1" });
    assert.equal(reply.ok, true);
    const confirm = settledWitnesses(ctx).at(-1);
    assert.equal(confirm.kind, "confirm");
    assert.equal(confirm.req, "r1");
    assert.equal(confirm.digest, settled.digest);
    assert.equal(confirm.leaf, settled.leaf);
    assert.equal(confirm.count, settled.count);
    assert.ok(confirm.seq > settled.seq);
    await stopSession(last, ctx);
  } finally {
    disableSettled();
  }
});

test("settled_socket_serves_one_request_per_connection_and_caps_concurrency", async () => {
  writeControl(control());
  const socketPath = enableSettled("settled-d.sock");
  try {
    const last = fakePi();
    gate(last);
    const ctx = settledCtx(settledEntries());
    await startSession(last, ctx);
    for (const handler of last.handlers.agent_settled ?? []) await handler({}, ctx);

    // One connection, two lines: only the first is answered and witnessed.
    const single = await new Promise((resolve, reject) => {
      const socket = createConnection(socketPath);
      let buffer = "";
      socket.on("data", (chunk) => {
        buffer += chunk;
      });
      socket.on("error", reject);
      socket.on("close", () => resolve(buffer));
      socket.on("connect", () => {
        socket.write(JSON.stringify({ v: 1, op: "confirm", nonce: SETTLED_NONCE, req: "one" }) + "\n");
        socket.write(JSON.stringify({ v: 1, op: "confirm", nonce: SETTLED_NONCE, req: "two" }) + "\n");
      });
    });
    const replies = single.trim().split("\n").filter(Boolean).map((line) => JSON.parse(line));
    assert.equal(replies.length, 1);
    assert.equal(replies[0].ok, true);
    const confirms = settledWitnesses(ctx).filter((w) => w.kind === "confirm");
    assert.deepEqual(confirms.map((w) => w.req), ["one"]);

    // Six simultaneous connections: at most four are served.
    const sockets = [];
    await Promise.all(
      Array.from({ length: 6 }, () =>
        new Promise((resolve, reject) => {
          const socket = createConnection(socketPath);
          socket.on("error", () => resolve(null));
          socket.on("connect", () => {
            sockets.push(socket);
            resolve(socket);
          });
        }),
      ),
    );
    for (let tick = 0; tick < 5; tick += 1) await new Promise((resolve) => setImmediate(resolve));
    const outcomes = await Promise.all(
      sockets.map((socket, index) =>
        new Promise((resolve) => {
          let buffer = "";
          socket.on("data", (chunk) => {
            buffer += chunk;
          });
          socket.on("close", () => resolve(buffer ? JSON.parse(buffer.trim().split("\n")[0]) : null));
          socket.write(
            JSON.stringify({ v: 1, op: "confirm", nonce: SETTLED_NONCE, req: `cap${index}` }) + "\n",
          );
        }),
      ),
    );
    const served = outcomes.filter((outcome) => outcome && outcome.ok === true);
    assert.equal(served.length, 4);
    await stopSession(last, ctx);
  } finally {
    disableSettled();
  }
});

test("settled_witness_refuses_unbounded_shapes_without_invoking_getters", async () => {
  writeControl(control());
  enableSettled("settled-c.sock");
  try {
    const last = fakePi();
    gate(last);
    const huge = settledCtx([{ type: "message", id: "e1", data: "x".repeat(5_000_000) }]);
    await startSession(last, huge);
    for (const handler of last.handlers.agent_settled ?? []) await handler({}, huge);
    assert.equal(settledWitnesses(huge).at(-1).refused, "size");

    let calls = 0;
    const evil = {};
    Object.defineProperty(evil, "g", {
      enumerable: true,
      get() {
        calls += 1;
        return "GV";
      },
    });
    const getterEntries = [{ type: "message", id: "e2", data: evil }];
    const getterCtx = settledCtx(getterEntries);
    for (const handler of last.handlers.agent_settled ?? []) await handler({}, getterCtx);
    assert.equal(settledWitnesses(getterCtx).at(-1).refused, "accessor");
    assert.equal(calls, 0);

    const noApiCtx = settledCtx(settledEntries(), { noCountApi: true });
    for (const handler of last.handlers.agent_settled ?? []) await handler({}, noApiCtx);
    assert.equal(settledWitnesses(noApiCtx).at(-1).refused, "nocountapi");
    await stopSession(last, noApiCtx);
  } finally {
    disableSettled();
  }
});

let failed = 0;
for (const { name, fn } of tests) {
  try {
    await fn();
    console.log(`ok ${name}`);
  } catch (error) {
    failed += 1;
    console.error(`not ok ${name}`);
    console.error(error);
  }
}
if (failed > 0) {
  console.error(`${failed} gate test(s) failed in ${realpathSync(root)}`);
  process.exit(1);
}
