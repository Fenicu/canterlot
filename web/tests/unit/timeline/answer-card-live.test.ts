import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import type { BlockModel, BlockPage } from "#lib/stores/blocks.js";
import { BlockModel as Model } from "#lib/stores/blocks.js";
import { InterruptControl } from "#lib/composer/interrupt.svelte.js";
import type { RunCost } from "#lib/stores/chat.svelte.js";
import type { RequestItem } from "#lib/stores/requests.svelte.js";
import type { TimelineEntry } from "#lib/stores/timeline.js";
import AnswerCard from "#lib/timeline/AnswerCard.svelte";
import { FeedFolds } from "#lib/timeline/folds.js";
import { blockLinks } from "#lib/timeline/rows.js";
import { liveRun } from "./live-run.svelte";

const NOW = Date.parse("2026-11-29T07:43:00.000Z");
let seq = 0;

function block(
  kind: BlockModel["kind"],
  opts: { tool?: string; text?: string; summary?: string; state?: BlockModel["state"]; parent?: string } = {},
): TimelineEntry {
  seq += 1;
  const model = new Model(`b${seq}`, kind);
  model.toolName = opts.tool ?? null;
  model.parentId = opts.parent ?? null;
  model.summary = opts.summary ?? null;
  model.text = opts.text ?? "";
  model.state = opts.state ?? "final";
  model.inputCommandId = "run";
  model.createdAt = NOW - 60_000 + seq * 1000;
  model.startedAt = model.createdAt;
  model.finishedAt = model.createdAt;
  return { kind: "block", key: `block:${model.id}`, seq: String(seq), block: model };
}

const idOf = (entry: TimelineEntry): string => (entry.kind === "block" ? entry.block.id : "");

function step(tool: string, input: Record<string, unknown>, output = "ok"): TimelineEntry[] {
  const call = block("tool_call", { tool, text: JSON.stringify(input) });
  return [call, block("tool_result", { parent: idOf(call), text: output })];
}

function request(id: string): TimelineEntry {
  const item: RequestItem = { id, conversationId: "c", kind: "permission", state: "open", payload: { tool_name: "mcp__chrome__navigate_page" } };
  return { kind: "request", key: `request:${id}`, seq: String(2000 + Number(id.slice(1))), request: item };
}

const load = async (): Promise<BlockPage> => ({ content: "", offset: 0, next_offset: null, rev: 0, state: "final", total_bytes: 0 });
const top = (all: TimelineEntry[]): TimelineEntry[] => all.filter((entry) => entry.kind !== "block" || entry.block.parentId === null);

describe("AnswerCard folds by meaning", () => {
  let instance: ReturnType<typeof mount> | undefined;

  afterEach(() => {
    if (instance) void unmount(instance);
    instance = undefined;
    document.body.textContent = "";
  });

  function render(all: TimelineEntry[], controls: {
    interrupt?: InterruptControl;
    costs?: Map<string, RunCost>;
    onInfo?: (run: string) => void;
  } = {}) {
    const folds = new FeedFolds();
    const run = liveRun("run");
    const target = document.createElement("div");
    document.body.appendChild(target);
    instance = mount(AnswerCard, {
      target,
      props: {
        cardKey: "answer:run",
        entries: top(all),
        folds,
        links: blockLinks(all),
        conversationId: "c",
        now: NOW,
        get activeRun() {
          return run.activeRun;
        },
        load,
        markable: false,
        ...controls,
      },
    });
    flushSync();
    return { target, run };
  }

  /** Ключи строк карточки верхнего уровня: группы и одиночные строки. */
  const rowKeys = (target: HTMLElement) => [...target.querySelectorAll<HTMLElement>(".card > .entry")].map((row) => row.dataset.key);

  it("switches_from_interrupt_to_the_run_total_without_losing_details", () => {
    const interrupt = new InterruptControl({ conversationId: "c" });
    const stop = vi.spyOn(interrupt, "interrupt").mockResolvedValue();
    const onInfo = vi.fn();
    const usage = {
      model: "opus", input_tokens: 1000, output_tokens: 500,
      cache_read_tokens: 0, cache_write_tokens: 0, cost_micro_usd: 250_000,
    };
    const costs = new Map([["run", {
      run_id: "run", usage: [usage, { ...usage, model: "haiku", cost_complete: false }],
    }]]);
    const { target, run } = render([block("text", { text: "Готово." })], { interrupt, costs, onInfo });
    const footer = target.querySelector("footer")!;
    expect(target.querySelector('[data-role="run-cost"]')).toBeNull();
    target.querySelector<HTMLButtonElement>("[data-interrupt]")!.click();
    expect(stop).toHaveBeenCalledOnce();
    run.stop();
    flushSync();
    expect(target.querySelector("[data-interrupt]")).toBeNull();
    const cost = footer.querySelector<HTMLButtonElement>('[data-role="run-cost"]')!;
    expect(cost.textContent).toContain("≥ $0,50");
    expect(cost.title).toContain("токенов");
    cost.click();
    expect(onInfo).toHaveBeenCalledWith("run");
  });

  it("a_running_tool_search_after_reasoning_is_exactly_one_row", () => {
    const search = block("tool_call", { tool: "ToolSearch", text: JSON.stringify({ query: "agent-f browser tab navigate" }), summary: "agent-f browser tab navigate" });
    const { target } = render([block("text", { text: "Сейчас посмотрю." }), block("reasoning", { text: "нужен браузер" }), search]);

    expect(target.querySelectorAll(`[data-key="${search.key}"]`)).toHaveLength(1);
    expect(target.querySelector(".steps")).toBeNull();
    expect(target.textContent).not.toContain("1 шаг");
    expect(target.textContent?.match(/agent-f browser tab navigate/g)).toHaveLength(1);
  });

  it("reads_fold_into_one_line_while_memory_and_shell_cards_stay_and_nothing_reflows_at_the_end", () => {
    const memory = step("mcp__canterlot__memory_search", { query: "дни оплаты" }, '{"items":[]}');
    const shell = step("Bash", { command: "npm test" });
    const all = [
      block("text", { text: "Начинаю." }),
      ...step("Read", { file_path: "/srv/app/a.ts" }),
      ...step("Grep", { pattern: "foldSteps" }),
      ...memory,
      ...shell,
      ...step("Read", { file_path: "/srv/app/b.ts" }),
      ...step("Read", { file_path: "/srv/app/c.ts" }),
      block("tool_call", { tool: "Grep", text: JSON.stringify({ pattern: "noise" }), summary: "noise" }),
    ];
    const { target, run } = render(all);
    const live = rowKeys(target);

    expect(live).toContain(memory[0]!.key);
    expect(live).toContain(shell[0]!.key);
    expect(target.querySelectorAll('[data-role="step-group"]')).toHaveLength(2);
    // Идущий поиск живёт в строке свёртки: крутилка и его шаблон, а не отдельная строка.
    const current = target.querySelectorAll('[data-role="step-group"]')[1]!;
    expect(current.querySelector('[data-role="step-spin"]')).not.toBeNull();
    expect(current.textContent).toContain("noise");

    run.stop();
    flushSync();
    expect(rowKeys(target)).toEqual(live);
    expect(target.querySelector('[data-role="step-spin"]')).toBeNull();
  });

  it("a_call_waiting_for_permission_stands_alone_above_its_request", () => {
    const asked = block("tool_call", { tool: "mcp__chrome__navigate_page", text: JSON.stringify({ url: "https://example.com" }) });
    const req = request("r1");
    const { target } = render([...step("Read", { file_path: "/srv/a.ts" }), ...step("Grep", { pattern: "x" }), asked, req]);
    const keys = rowKeys(target);

    expect(keys.slice(1)).toEqual([asked.key, req.key]);
  });
});
