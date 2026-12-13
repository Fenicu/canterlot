import { afterEach, describe, expect, it } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import { BlockModel, type BlockPage } from "#lib/stores/blocks.js";
import type { TimelineEntry } from "#lib/stores/timeline.js";
import AnswerCard from "#lib/timeline/AnswerCard.svelte";
import { FeedFolds } from "#lib/timeline/folds.js";
import { RowsCache } from "#lib/timeline/rows.js";

const NOW = Date.parse("2026-12-04T07:43:00.000Z");
const SCRIPT = "const r = await tools.mcp__canterlot__memory_update({});\ntext(r);";
let seq = 0;

function block(
  kind: BlockModel["kind"],
  opts: { tool?: string; text?: string; summary?: string; parent?: string } = {},
): TimelineEntry {
  seq += 1;
  const model = new BlockModel(`b${seq}`, kind);
  model.toolName = opts.tool ?? null;
  model.parentId = opts.parent ?? null;
  model.summary = opts.summary ?? null;
  model.text = opts.text ?? "";
  model.state = "final";
  model.agent = "orchestrator";
  model.inputCommandId = "run";
  model.createdSeq = String(seq);
  model.createdAt = NOW - 60_000 + seq * 1000;
  model.startedAt = model.createdAt;
  model.finishedAt = model.createdAt;
  return { kind: "block", key: `block:${model.id}`, seq: String(seq), block: model };
}

const idOf = (entry: TimelineEntry): string => (entry.kind === "block" ? entry.block.id : "");

/** Вызов и его результат так, как их пишет воркер Pi. */
function step(
  tool: string,
  input: Record<string, unknown>,
  output: string,
  opts: { parent?: string; failed?: boolean } = {},
): TimelineEntry[] {
  const status = opts.failed ? "failed" : "completed";
  const call = block("tool_call", {
    tool,
    text: JSON.stringify(input),
    summary: `${tool}, ${status}`,
    parent: opts.parent,
  });
  return [call, block("tool_result", { parent: idOf(call), text: output, summary: opts.failed ? "error" : "completed" })];
}

function scriptWith(
  tool: string,
  ...nested: ((parent: string) => TimelineEntry[])[]
): TimelineEntry[] {
  const [call, result] = step(tool, { code: SCRIPT }, "SCRIPT_OUTPUT");
  // Вложенные вызовы приходят между началом скрипта и его результатом.
  return [call!, ...nested.flatMap((make) => make(idOf(call!))), result!];
}

function script(...nested: ((parent: string) => TimelineEntry[])[]): TimelineEntry[] {
  return scriptWith("codemode", ...nested);
}

const memory = (parent: string) =>
  step("mcp__canterlot__memory_update", { id: "m1", subject: "Порядок выката" }, '{"id":"m1","version":2}', { parent });
const bash = (parent: string) => step("bash", { command: "printf NESTED_OK" }, "NESTED_OK", { parent });

const load = async (): Promise<BlockPage> => ({ content: "", offset: 0, next_offset: null, rev: 0, state: "final", total_bytes: 0 });

describe("codemode script card", () => {
  let instance: ReturnType<typeof mount> | undefined;

  afterEach(() => {
    if (instance) void unmount(instance);
    instance = undefined;
    document.body.textContent = "";
  });

  function render(all: TimelineEntry[]) {
    const { links, rows } = new RowsCache().build(all, { now: NOW });
    const target = document.createElement("div");
    document.body.appendChild(target);
    instance = mount(AnswerCard, {
      target,
      props: {
        cardKey: "answer:run",
        entries: rows.find((row) => row.kind === "answer")!.entries,
        folds: new FeedFolds(),
        links,
        conversationId: "c",
        now: NOW,
        load,
        markable: false,
      },
    });
    flushSync();
    return target;
  }

  const cards = (target: HTMLElement) =>
    [...target.querySelectorAll<HTMLElement>("[data-card]")].map((card) => card.dataset.card);

  it("children_render_as_top_level_cards_without_the_script_wrapper", () => {
    const target = render(script(memory, bash));

    // Действия скрипта стоят сами по себе: ни строки скрипта, ни отступа, ни сводки.
    expect(cards(target)).toEqual(["canterlot.memory_update", "shell.exec"]);
    expect(target.querySelector('[data-card="script.run"]')).toBeNull();
    expect(target.querySelector(".nested")).toBeNull();
    expect(target.textContent).not.toContain("Скрипт");
    expect(target.textContent).not.toContain("tools.mcp__canterlot__memory_update");
    expect(target.textContent).not.toContain("SCRIPT_OUTPUT");
  });

  it("one_child_is_immediately_usable_on_its_own", () => {
    const target = render(script(memory));

    expect(cards(target)).toEqual(["canterlot.memory_update"]);
    const card = target.querySelector<HTMLElement>('[data-card="canterlot.memory_update"]')!;
    expect(card.textContent).toContain("Обновление записи: Порядок выката");
    card.querySelector<HTMLButtonElement>("button.hit")!.click();
    flushSync();
    expect(card.textContent).toContain("Порядок выката");
  });

  it("a_mixed_group_renders_three_specialized_cards_in_order", () => {
    const routing = (parent: string) =>
      step("mcp__canterlot__canterlot_routing_policy", {}, JSON.stringify({ policy: null, builtin: { task_types: { chat: {} } } }), { parent });
    const search = (parent: string) =>
      step("mcp__canterlot__memory_search", { query: "порядок" }, JSON.stringify({ results: [], match: "newest" }), { parent });
    const plan = (parent: string) => step("mcp__canterlot__plan_list", {}, JSON.stringify({ tasks: [] }), { parent });
    const target = render(script(routing, search, plan));

    expect(cards(target)).toEqual([
      "canterlot.routing_policy",
      "canterlot.memory_search",
      "canterlot.plan_list",
    ]);
    expect(target.textContent).toContain("Политика маршрутизации");
    expect(target.textContent).toContain("Поиск в памяти");
    expect(target.textContent).toContain("Нет открытых задач");
  });

  it("four_repeated_reads_stand_individually_with_their_files", () => {
    const read = (path: string) => (parent: string) => step("read", { path }, "ok", { parent });
    const target = render(script(read("/srv/alfa.rs"), read("/srv/bravo.rs"), read("/srv/alfa.rs"), read("/srv/charlie.rs")));

    expect(cards(target)).toEqual(["file.read", "file.read", "file.read", "file.read"]);
    expect(target.querySelector(".steps")).toBeNull();
    const text = target.textContent;
    expect(text).toContain("alfa.rs");
    expect(text).toContain("bravo.rs");
    expect(text).toContain("charlie.rs");
    expect(text).not.toContain("Изучила код");
    expect(text).not.toContain("script.run");
  });

  it("a_pi_read_child_shows_its_one_based_line_window", () => {
    const read = (parent: string) => step("read", { path: "/srv/proj/src/app.ts", offset: 120, limit: 40 }, "ok", { parent });
    const target = render(script(read));

    expect(cards(target)).toEqual(["file.read"]);
    expect(target.textContent).toContain("app.ts");
    expect(target.textContent).toContain("стр. 120–159");
    expect(target.textContent).not.toContain("121–160");
  });

  it("context7_source_children_stand_as_individual_read_and_search_cards", () => {
    const child = (tool: string, input: Record<string, unknown>, output: string) => (parent: string) => {
      const entries = step(tool, input, output, { parent });
      // Pi помечает такие вызовы разрешением по правилам CLI; карточка не должна
      // превращаться из-за этого в обычный блок с бейджем политики.
      for (const entry of entries) if (entry.kind === "block") entry.block.approvedBy = "cli_policy";
      return entries;
    };
    const search = child("mcp__canterlot__memory_search", { query: "порядок" }, '{"results":[]}');
    const read = child(
      "mcp__context7__read_code",
      { repo: "demo/reader", version: "v2.0", file_path: "src/parser/reader.rs", offset: 343, limit: 111 },
      "SOURCE_BODY",
    );
    const reread = child(
      "mcp__context7__read_code",
      { repo: "demo/reader", version: "v2.0", file_path: "src/parser/writer.rs", offset: 12, limit: 40 },
      "OTHER_BODY",
    );
    const grep = child(
      "mcp__context7__grep_code",
      { repo: "demo/reader", pattern: "parse_header", path: "src", glob: "*.rs", head_limit: 13 },
      "src/lib.rs:1:parse_header",
    );
    const target = render(script(search, read, reread, grep));

    expect(cards(target)).toEqual([
      "canterlot.memory_search",
      "context7.read_code",
      "context7.read_code",
      "context7.grep_code",
    ]);
    const text = target.textContent;
    expect(text).toContain("Чтение: reader.rs · с 343-й строки");
    expect(text).toContain("Чтение: writer.rs · с 12-й строки");
    expect(text).toContain("Поиск кода: parse_header");
    expect(target.querySelector(".tool")).toBeNull();
    expect(text).not.toContain("Разрешено правилами CLI");
    expect(text).not.toContain("read_code");
    expect(text).not.toContain("SOURCE_BODY");

    const first = target.querySelector<HTMLElement>('[data-card="context7.read_code"]')!;
    first.querySelector<HTMLButtonElement>("button.hit")!.click();
    flushSync();
    expect(first.textContent).toContain("src/parser/reader.rs");
    expect(first.textContent).toContain("SOURCE_BODY");
  });

  it("a_context7_child_of_a_running_script_stands_as_a_card", () => {
    const [call] = step("codemode", { code: SCRIPT }, "");
    if (call!.kind !== "block") throw new Error("expected block");
    call!.block.state = "streaming";
    call!.block.finishedAt = null;
    const child = step(
      "mcp__context7__read_code",
      { repo: "demo/reader", file_path: "src/parser/reader.rs", offset: 343 },
      "SOURCE_BODY",
      { parent: idOf(call!) },
    );
    for (const entry of child) if (entry.kind === "block") entry.block.approvedBy = "cli_policy";
    const target = render([call!, child[0]!, child[1]!]);

    expect(cards(target)).toEqual(["context7.read_code"]);
    expect(target.textContent).toContain("Чтение: reader.rs · с 343-й строки");
    expect(target.querySelector(".tool")).toBeNull();
    expect(target.textContent).not.toContain("Разрешено правилами CLI");
  });

  it("a_failed_nested_call_says_so_without_a_fake_parent_card", () => {
    const target = render(
      script((parent) => step("bash", { command: "false" }, "boom", { parent, failed: true })),
    );

    expect(cards(target)).toEqual(["shell.exec"]);
    expect(target.querySelector<HTMLElement>('[data-card="shell.exec"]')!.dataset.state).toBe("error");
  });

  it("a_genuine_parent_error_keeps_the_script_once_after_its_children", () => {
    const [call, result] = step("codemode", { code: SCRIPT }, "boom", { failed: true });
    const child = step("read", { path: "/srv/a.rs" }, "ok", { parent: idOf(call!) });
    const target = render([call!, child[0]!, result!]);

    expect(cards(target)).toEqual(["file.read", "script.run"]);
    expect(target.querySelectorAll('[data-card="script.run"]')).toHaveLength(1);
    expect(target.querySelector<HTMLElement>('[data-card="script.run"]')!.dataset.state).toBe("error");
    expect(target.querySelectorAll('[data-card="file.read"]')).toHaveLength(1);
  });

  it("a_running_nested_call_stands_on_its_own_while_it_works", () => {
    const [call, result] = step("codemode", { code: SCRIPT }, "SCRIPT_OUTPUT");
    const pending = block("tool_call", { tool: "bash", text: JSON.stringify({ command: "npm test" }), summary: "bash, running", parent: idOf(call!) });
    if (pending.kind !== "block") throw new Error("expected block");
    pending.block.state = "streaming";
    pending.block.finishedAt = null;
    const target = render([call!, pending, result!]);

    expect(cards(target)).toEqual(["shell.exec"]);
    expect(target.querySelector<HTMLElement>('[data-card="shell.exec"]')!.dataset.state).toBe("running");
  });

  it("a_streaming_script_without_children_stays_the_generic_block", () => {
    const [call] = step("codemode", { code: SCRIPT }, "");
    if (call!.kind !== "block") throw new Error("expected block");
    call!.block.state = "streaming";
    call!.block.finishedAt = null;
    const target = render([call!]);

    expect(target.querySelector("[data-card]")).toBeNull();
    expect(target.querySelector(".tool")!.textContent).toContain("codemode");
  });

  it("a_streaming_script_yields_to_its_first_child_as_soon_as_it_arrives", () => {
    const [call] = step("codemode", { code: SCRIPT }, "");
    if (call!.kind !== "block") throw new Error("expected block");
    call!.block.state = "streaming";
    call!.block.finishedAt = null;
    const child = block("tool_call", { tool: "read", text: JSON.stringify({ path: "/srv/live.rs" }), summary: "read, completed", parent: idOf(call!) });
    if (child.kind !== "block") throw new Error("expected block");
    const target = render([call!, child]);

    expect(cards(target)).toEqual(["file.read"]);
    expect(target.textContent).toContain("live.rs");
    expect(target.querySelector('[data-card="script.run"]')).toBeNull();
  });

  it("a_script_with_calls_is_not_folded_away_with_its_noisy_neighbours", () => {
    const target = render([...step("mcp__other__ping", {}, "pong"), ...script(memory)]);

    expect(target.querySelector(".steps")).toBeNull();
    expect(cards(target)).toEqual(["canterlot.memory_update"]);
  });

  it("a_script_without_nested_calls_stays_the_generic_tool_block", () => {
    const target = render(script());

    expect(target.querySelector("[data-card]")).toBeNull();
    expect(target.querySelector(".tool")!.textContent).toContain("codemode");
    expect(target.textContent).not.toContain("Скрипт:");
  });
});

describe("opencode execute script card", () => {
  let instance: ReturnType<typeof mount> | undefined;

  afterEach(() => {
    if (instance) void unmount(instance);
    instance = undefined;
    document.body.textContent = "";
  });

  function render(all: TimelineEntry[]) {
    const { links, rows } = new RowsCache().build(all, { now: NOW });
    const target = document.createElement("div");
    document.body.appendChild(target);
    instance = mount(AnswerCard, {
      target,
      props: {
        cardKey: "answer:run",
        entries: rows.find((row) => row.kind === "answer")!.entries,
        folds: new FeedFolds(),
        links,
        conversationId: "c",
        now: NOW,
        load,
        markable: false,
      },
    });
    flushSync();
    return target;
  }

  const cards = (target: HTMLElement) =>
    [...target.querySelectorAll<HTMLElement>("[data-card]")].map((card) => card.dataset.card);

  it("nested_calls_stand_under_the_script_line_and_the_code_stays_in_the_fold", () => {
    const target = render(scriptWith("execute", memory, bash));

    expect(cards(target)).toEqual(["script.code", "canterlot.memory_update", "shell.exec"]);
    const line = target.querySelector<HTMLElement>('[data-card="script.code"]')!;
    expect(line.textContent).toContain("Скрипт: 2 вызова");
    // Код скрыт, пока карточку не открыли.
    expect(target.textContent).not.toContain("tools.mcp__canterlot__memory_update");

    line.querySelector<HTMLButtonElement>("button.hit")!.click();
    flushSync();
    expect(target.textContent).toContain("tools.mcp__canterlot__memory_update");
  });

  it("an_execute_without_nested_calls_stays_the_code_card", () => {
    const target = render(scriptWith("execute"));

    expect(cards(target)).toEqual(["script.code"]);
    expect(target.textContent).toContain("Скрипт");
    expect(target.textContent).not.toContain("Скрипт:");
    target.querySelector<HTMLButtonElement>('[data-card="script.code"] button.hit')!.click();
    flushSync();
    expect(target.textContent).toContain("tools.mcp__canterlot__memory_update");
  });
});
