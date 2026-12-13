/**
 * #242 (D8/O1): сводка вызова у OpenCode и Pi заканчивается служебным статусом воркера,
 * а карточки и строки веток читают из неё аргумент. Конверт доказан кодом адаптеров:
 * OpenCode дописывает `, {status}` к готовой сводке при завершении, Pi пишет только
 * `{name}, {status}` (и голое `interrupted` у незакрытого вызова). Настоящий текст,
 * который лишь заканчивается словом completed/interrupted, при этом сохраняется:
 * у субагента его берёт структурированный вход, у идущего вызова статус ещё не дописан.
 */
import { afterEach, describe, expect, it } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import { BlockModel, type BlockPage } from "#lib/stores/blocks.js";
import type { TimelineEntry } from "#lib/stores/timeline.js";
import { FeedFolds } from "#lib/timeline/folds.js";
import { RowsCache } from "#lib/timeline/rows.js";
import { subagentCopy, toolTitle } from "#lib/timeline/present.js";
import AnswerCard from "#lib/timeline/AnswerCard.svelte";

const NOW = Date.parse("2026-12-14T10:05:00Z");
const load = async (): Promise<BlockPage> => ({ content: "", offset: 0, next_offset: null, rev: 0, state: "final", total_bytes: 0 });

describe("toolTitle: конверт статуса воркера", () => {
  it("pi_settled_summary_is_name_and_status_without_argument", () => {
    expect(toolTitle({ toolName: "read", summary: "read, completed" }).argument).toBe("");
    expect(toolTitle({ toolName: "bash", summary: "bash, exit 1" }).argument).toBe("");
    expect(toolTitle({ toolName: "ask_user", summary: "ask_user, failed" }).argument).toBe("");
    expect(toolTitle({ toolName: "read", summary: "read, declined" }).argument).toBe("");
  });

  it("opencode_settled_suffix_is_stripped_once", () => {
    expect(toolTitle({ toolName: "subagent", summary: "subagent: Проверить ленту, completed" }).argument).toBe("Проверить ленту");
    expect(toolTitle({ toolName: "shell", summary: "shell: npm test, exit 0" }).argument).toBe("npm test");
    expect(toolTitle({ toolName: "read", summary: "read: src/a.ts, interrupted" }).argument).toBe("src/a.ts");
    expect(toolTitle({ toolName: "skill", summary: "skill, completed" }).argument).toBe("");
    // Описание, само заканчивающееся на статус, при завершении получает второй такой хвост:
    // снимается ровно один, служебный.
    expect(toolTitle({ toolName: "subagent", summary: "subagent: Задача, completed, completed" }).argument).toBe("Задача, completed");
  });

  it("pi_unfinished_call_summary_is_the_bare_status", () => {
    expect(toolTitle({ toolName: "read", summary: "interrupted", state: "final", text: '{"path":"a.ts"}' }).argument).toBe("");
    expect(toolTitle({ toolName: "read", summary: "interrupted", state: "final", text: "" }).argument).toBe("");
  });

  it("running_call_keeps_an_argument_ending_in_a_status_word", () => {
    // Пока вызов идёт, OpenCode ещё не дописал статус: хвост — часть настоящего аргумента.
    expect(toolTitle({ toolName: "subagent", summary: "subagent: Задача, completed", state: "streaming" }).argument).toBe("Задача, completed");
    expect(toolTitle({ toolName: "CronCreate", summary: "CronCreate: по будням, interrupted", state: "streaming" }).argument).toBe("по будням, interrupted");
  });

  it("unknown_summary_without_the_proven_envelope_is_preserved", () => {
    // Codex пишет аргумент без имени инструмента: ни префикса, ни статуса конверта нет.
    expect(toolTitle({ toolName: "spawn_agent", summary: "Check the tests, completed", state: "final", text: "Check the tests, completed" }).argument).toBe("Check the tests, completed");
    expect(toolTitle({ toolName: "spawn_agent", summary: "interrupted", state: "final", text: "interrupted" }).argument).toBe("interrupted");
    expect(toolTitle({ toolName: "image_generation", summary: "рыжий кот, completed", state: "final", text: "рыжий кот, completed" }).argument).toBe("рыжий кот, completed");
    // Неизвестный хвост — не служебный статус из доказанного набора.
    expect(toolTitle({ toolName: "read", summary: "read: src/a.ts, error" }).argument).toBe("src/a.ts, error");
    expect(toolTitle({ toolName: "Read", summary: "src/lib/timeline" }).argument).toBe("src/lib/timeline");
  });
});

let blockSerial = 0;

function callBlock(toolName: string, text: string, summary: string | null, state: BlockModel["state"] = "final"): BlockModel {
  blockSerial += 1;
  const block = new BlockModel(`b-${toolName}-${blockSerial}`, "tool_call");
  block.toolName = toolName;
  block.text = text;
  block.summary = summary;
  block.state = state;
  block.agent = "orchestrator";
  block.createdAt = NOW - 1000;
  block.startedAt = block.createdAt;
  block.finishedAt = state === "streaming" ? null : block.createdAt;
  return block;
}

function resultBlock(parent: string, text = "ok", summary: string | null = null): BlockModel {
  const block = new BlockModel(`r-${parent}`, "tool_result");
  block.parentId = parent;
  block.text = text;
  block.summary = summary;
  block.state = "final";
  block.agent = "orchestrator";
  block.createdAt = NOW - 500;
  block.startedAt = block.createdAt;
  block.finishedAt = block.createdAt;
  return block;
}

describe("subagentCopy: структурированную задачу не трогает статус конверта", () => {
  it("opencode_description_ending_in_completed_stays_whole", () => {
    const call = callBlock("subagent", JSON.stringify({ description: "Проверить ленту, completed", prompt: "Прочитай." }), "subagent: Проверить ленту, completed, completed");
    const result = resultBlock(call.id, "Готово");
    const copy = subagentCopy(call, [result], { result, working: false });
    expect(copy.detail).toBe("Готово · Проверить ленту, completed");
    expect(copy.state).toBe("done");
  });

  it("claude_description_ending_in_completed_stays_whole", () => {
    const call = callBlock("Agent", JSON.stringify({ description: "Собрать отчёт, completed", prompt: "Собери." }), "Agent: Собрать отчёт, completed");
    const result = resultBlock(call.id, "Report: ok.");
    expect(subagentCopy(call, [result], { result, working: false }).detail).toBe("Готово · Собрать отчёт, completed");
  });

  it("opencode_without_structured_text_falls_back_to_the_stripped_argument", () => {
    const call = callBlock("subagent", "", "subagent: Проверить ленту, failed");
    const result = resultBlock(call.id, "boom", "error");
    const copy = subagentCopy(call, [result], { result, working: false });
    expect(copy.detail).toBe("Ошибка · Проверить ленту");
  });

  it("codex_prompt_is_the_task_verbatim", () => {
    const call = callBlock("spawn_agent", "Check the tests, completed", "Check the tests, completed");
    const result = resultBlock(call.id, "");
    expect(subagentCopy(call, [result], { result, working: false }).detail).toBe("Готово · Check the tests, completed");
  });
});

let serial = 0;
let instance: ReturnType<typeof mount> | undefined;

function mk(kind: "tool_call" | "tool_result", opts: { tool?: string; text?: string; summary?: string; parent?: string; state?: BlockModel["state"] } = {}): TimelineEntry {
  serial += 1;
  const model = new BlockModel(`${kind === "tool_call" ? "c" : "r"}${serial}`, kind);
  model.toolName = opts.tool ?? null;
  model.parentId = opts.parent ?? null;
  model.summary = opts.summary ?? null;
  model.text = opts.text ?? "";
  model.state = opts.state ?? "final";
  model.agent = "orchestrator";
  model.inputCommandId = "run";
  model.createdSeq = String(serial * 2);
  model.createdAt = NOW - 60_000 + serial * 1000;
  model.startedAt = model.createdAt;
  model.finishedAt = model.state === "streaming" ? null : model.createdAt;
  return { kind: "block", key: `block:${model.id}`, seq: model.createdSeq, block: model };
}

function pair(tool: string, input: Record<string, unknown> | string, summary: string | null, output = "ok", state: BlockModel["state"] = "final"): TimelineEntry[] {
  const text = typeof input === "string" ? input : JSON.stringify(input);
  const call = mk("tool_call", { tool, text, summary: summary ?? undefined, state });
  if (state === "streaming") return [call];
  const callBlock = (call as Extract<TimelineEntry, { kind: "block" }>).block;
  return [call, mk("tool_result", { parent: callBlock.id, text: output })];
}

function render(all: TimelineEntry[]): HTMLElement {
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

const textOf = (target: HTMLElement) => target.textContent?.replace(/\s+/g, " ").trim() ?? "";

describe("лента: статус сводки не становится аргументом (D8/O1)", () => {
  afterEach(() => {
    if (instance) void unmount(instance);
    instance = undefined;
    document.body.textContent = "";
  });

  it("opencode_settled_subagent_row_drops_the_completed_suffix", () => {
    const target = render(pair("subagent", { description: "Проверить ленту", prompt: "Прочитай карточки ленты." }, "subagent: Проверить ленту, completed", "Готово"));
    expect(textOf(target)).toContain("Готово · Проверить ленту");
    expect(textOf(target)).not.toContain("completed");
  });

  it("opencode_description_ending_in_completed_survives_settled", () => {
    const target = render(pair("subagent", { description: "Проверить ленту, completed", prompt: "Прочитай." }, "subagent: Проверить ленту, completed, completed", "Готово"));
    expect(textOf(target)).toContain("Готово · Проверить ленту, completed");
    expect(textOf(target)).not.toContain("completed, completed");
  });

  it("claude_settled_subagent_row_keeps_its_description", () => {
    const target = render(pair("Agent", { description: "Собрать отчёт, completed", subagent_type: "Explore", prompt: "Собери." }, "Agent: Собрать отчёт, completed", "Report: ok."));
    expect(textOf(target)).toContain("Готово · Собрать отчёт, completed");
  });

  it("codex_spawn_prompt_ending_in_completed_survives_settled", () => {
    const target = render(pair("spawn_agent", "Check the tests, completed", "Check the tests, completed", ""));
    expect(textOf(target)).toContain("Готово · Check the tests, completed");
  });

  it("pi_settled_generic_block_does_not_show_the_status_as_argument", () => {
    const target = render(pair("codemode", { code: "text(1);" }, "codemode, completed", "1"));
    const generic = target.querySelector<HTMLElement>(".tool");
    expect(generic?.textContent).toContain("codemode");
    expect(generic?.textContent?.replace(/\s+/g, " ")).not.toContain("completed");
    expect(textOf(target)).not.toContain("completed");
  });

  it("pi_running_block_has_no_argument_until_the_status_arrives", () => {
    const call = mk("tool_call", { tool: "read", text: "", state: "streaming" });
    const target = render([call]);
    expect(textOf(target)).toContain("read");
    expect(textOf(target)).not.toContain("completed");
  });

  it("opencode_running_subagent_keeps_a_description_ending_in_completed", () => {
    const target = render(pair("subagent", "", "subagent: Проверить ленту, completed", "", "streaming"));
    expect(textOf(target)).toContain("Проверить ленту, completed");
  });

  it("claude_running_generic_block_keeps_a_description_ending_in_interrupted", () => {
    const target = render(pair("CronCreate", "", "CronCreate: по будням в 9:00, interrupted", "", "streaming"));
    const generic = target.querySelector<HTMLElement>(".tool");
    expect(generic?.textContent?.replace(/\s+/g, " ")).toContain("по будням в 9:00, interrupted");
  });
});
