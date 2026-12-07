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

  it("nested_calls_stand_as_their_normal_cards_after_the_script_line", () => {
    const target = render(script(memory, bash));

    expect(cards(target)).toEqual(["script.run", "canterlot.memory_update", "shell.exec"]);
    const line = target.querySelector<HTMLElement>('[data-card="script.run"]')!;
    expect(line.textContent).toContain("Скрипт: 2 вызова");
    expect(target.textContent).not.toContain("tools.mcp__canterlot__memory_update");
    expect(target.textContent).not.toContain("SCRIPT_OUTPUT");
  });

  it("the_script_and_its_output_open_on_tap", () => {
    const target = render(script(memory));

    expect(target.querySelector('[data-card="script.run"]')!.textContent).toContain("Скрипт: 1 вызов");
    target.querySelector<HTMLButtonElement>('[data-card="script.run"] button.hit')!.click();
    flushSync();

    const raw = target.querySelector('[data-card="script.run"] [data-role="card-raw"]')!;
    expect(raw.textContent).toContain("tools.mcp__canterlot__memory_update");
    expect(raw.textContent).toContain("SCRIPT_OUTPUT");
  });

  it("a_failed_nested_call_says_so_while_the_script_stays_done", () => {
    const target = render(
      script((parent) => step("bash", { command: "false" }, "boom", { parent, failed: true })),
    );

    expect(target.querySelector<HTMLElement>('[data-card="shell.exec"]')!.dataset.state).toBe("error");
    expect(target.querySelector<HTMLElement>('[data-card="script.run"]')!.dataset.state).toBe("done");
  });

  it("nested_reads_fold_into_one_summary_row_like_direct_ones", () => {
    const read = (path: string) => (parent: string) => step("read", { path }, "ok", { parent });
    const target = render(script(read("/srv/a.rs"), read("/srv/b.rs"), memory));

    expect(target.querySelectorAll(".steps")).toHaveLength(1);
    expect(cards(target)).toEqual(["script.run", "canterlot.memory_update"]);
  });

  it("a_script_with_calls_is_not_folded_away_with_its_noisy_neighbours", () => {
    const target = render([...step("mcp__other__ping", {}, "pong"), ...script(memory)]);

    expect(target.querySelector(".steps")).toBeNull();
    expect(cards(target)).toContain("script.run");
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
