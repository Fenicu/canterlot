import { describe, expect, it } from "vitest";
import { BlockModel } from "#lib/stores/blocks.js";
import type { RequestItem } from "#lib/stores/requests.svelte.js";
import type { TimelineEntry } from "#lib/stores/timeline.js";
import { cardFold, cardLabel, cardNoise } from "#lib/timeline/cards/registry.js";
import { FeedFolds } from "#lib/timeline/folds.js";
import { blockLinks } from "#lib/timeline/rows.js";
import { foldSteps, type CardItem, type FoldContext } from "#lib/timeline/steps.js";

let seq = 0;

function entry(kind: BlockModel["kind"], opts: { tool?: string; parent?: string; state?: BlockModel["state"]; summary?: string; agent?: string } = {}): TimelineEntry {
  seq += 1;
  const block = new BlockModel(`b${seq}`, kind);
  block.toolName = opts.tool ?? null;
  block.parentId = opts.parent ?? null;
  block.summary = opts.summary ?? null;
  block.state = opts.state ?? "final";
  block.agent = opts.agent ?? "";
  block.text = kind === "reasoning" ? "мысль" : "";
  block.inputCommandId = "run";
  block.createdAt = seq * 1000;
  block.finishedAt = seq * 1000;
  return { kind: "block", key: `block:${block.id}`, seq: String(seq), block };
}

/** Законченный вызов с результатом. */
function step(tool = "Bash", opts: { failed?: boolean; agent?: string } = {}): TimelineEntry[] {
  const call = entry("tool_call", { tool, agent: opts.agent });
  const id = call.kind === "block" ? call.block.id : "";
  return [call, entry("tool_result", { parent: id, summary: opts.failed ? "error" : undefined, agent: opts.agent })];
}

/** Вызов чтения, результат которого несёт картинку (так его пишет адаптер Pi). */
function imageStep(tool = "read"): TimelineEntry[] {
  const call = entry("tool_call", { tool });
  const id = call.kind === "block" ? call.block.id : "";
  const answer = entry("tool_result", { parent: id });
  if (answer.kind === "block") {
    answer.block.media = [{ media_id: `media-${seq}`, mime: "image/jpeg", width: 320, height: 200, ready: true }];
  }
  return [call, answer];
}

/** Вызов без результата: пока ход идёт, он работает. */
function running(tool: string): TimelineEntry {
  return entry("tool_call", { tool });
}

function request(id: string): TimelineEntry {
  const item: RequestItem = { id, conversationId: "c", kind: "permission", state: "open", payload: { tool_name: "Bash" } };
  seq += 1;
  return { kind: "request", key: `request:${id}`, seq: String(seq), request: item };
}

const top = (list: TimelineEntry[]) => list.filter((item) => item.kind !== "block" || item.block.parentId === null);

function fold(list: TimelineEntry[], over: Partial<FoldContext> = {}, folds = new FeedFolds()): CardItem[] {
  const links = blockLinks(list);
  return foldSteps(top(list), { links, working: false, folds, noise: (block) => cardNoise(block, links.result(block.id)), label: cardLabel, fold: cardFold, ...over });
}

/** Форма списка: группа — `group:<число вызовов>`, строка — вид блока и инструмент. */
const shape = (items: CardItem[]) =>
  items.map((item) => {
    if (item.kind === "group") return `group:${item.entries.filter((e) => e.kind === "block" && e.block.kind !== "reasoning").length}`;
    if (item.entry.kind !== "block") return item.entry.kind;
    return item.entry.block.toolName ? `${item.entry.block.kind}:${item.entry.block.toolName}` : item.entry.block.kind;
  });

const groupOf = (item: CardItem | undefined) => (item?.kind === "group" ? item : null);

describe("noise classification", () => {
  const call = (toolName: string) => ({ kind: "tool_call" as const, toolName });

  it("reads_searches_web_docs_skills_meta_and_unknown_tools_are_noise", () => {
    for (const name of [
      "Read",
      "Grep",
      "Glob",
      "WebSearch",
      "WebFetch",
      "mcp__plugin_context7_context7__query-docs",
      "Skill",
      "ToolSearch",
      "Monitor",
      "TaskStop",
      "TodoRead",
      "mcp__taiga__taiga_whoami",
      "mcp__chrome__navigate_page",
      "SomethingNew",
    ])
      expect(cardNoise(call(name)), name).toBe(true);
  });

  it("canterlot_cards_owner_facing_tools_edits_and_commands_are_significant", () => {
    for (const name of [
      "mcp__canterlot__memory_search",
      "mcp__canterlot__memory_get",
      "mcp__canterlot__memory_write",
      "mcp__canterlot__session_spawn",
      "mcp__canterlot__sessions_list",
      "mcp__canterlot__session_wait",
      "mcp__canterlot__alarm_set",
      "mcp__canterlot__plan_list",
      "mcp__canterlot__job_run",
      "mcp__canterlot__runners_list",
      "mcp__canterlot__canterlot_limits",
      "mcp__canterlot__share_file",
      "mcp__canterlot__canterlot_presets_list",
      "mcp__canterlot__route_preview",
      "AskUserQuestion",
      "TodoWrite",
      "Task",
      "Edit",
      "Write",
      "apply_patch",
      "Bash",
      "mcp__forgejo__list_runs",
      "mcp__meeting-pipeline__get_run",
      "mcp__taiga__taiga_userstory_get",
    ])
      expect(cardNoise(call(name)), name).toBe(false);
  });

  it("a_call_with_media_is_significant", () => {
    expect(cardNoise({ kind: "tool_call", toolName: "Read", media: [{}] })).toBe(false);
  });

  it("a_result_media_makes_a_read_significant", () => {
    expect(cardNoise(call("Read"), { media: [{}] })).toBe(false);
    expect(cardNoise(call("Read"), { media: [] })).toBe(true);
  });

  it("only_tool_calls_are_classified", () => {
    expect(cardNoise({ kind: "text", toolName: null })).toBe(false);
  });
});

describe("fold by meaning", () => {
  it("consecutive_noise_folds_into_one_line_between_significant_rows", () => {
    const list = [entry("text"), ...step("Read"), ...step("ToolSearch"), ...step("mcp__chrome__navigate_page"), ...step("Bash"), ...step("Grep"), ...step("WebFetch"), entry("text")];
    const items = fold(list);
    expect(shape(items)).toEqual(["text", "group:3", "tool_call:Bash", "group:2", "text"]);
    expect(groupOf(items[1])?.tally).toBe("Чтение 1 · ToolSearch 1 · navigate_page 1");
  });

  it("significant_cards_never_fold_even_in_a_long_run", () => {
    const significant = ["mcp__canterlot__memory_search", "mcp__canterlot__plan_add", "mcp__canterlot__job_run", "Task", "TodoWrite", "Edit", "Bash"];
    const list = significant.flatMap((tool) => step(tool));
    expect(shape(fold(list))).toEqual(significant.map((tool) => `tool_call:${tool}`));
  });

  it("a_single_noise_step_is_its_own_row_and_never_a_one_step_group", () => {
    expect(shape(fold([entry("text"), ...step("ToolSearch"), entry("text")]))).toEqual(["text", "tool_call:ToolSearch", "text"]);
    // Рассуждение с одним вызовом — тоже не группа «1 шаг».
    expect(shape(fold([entry("reasoning"), ...step("ToolSearch"), ...step("Bash")]))).toEqual(["reasoning", "tool_call:ToolSearch", "tool_call:Bash"]);
  });

  it("a_result_only_image_breaks_the_explore_line_and_stays_visible", () => {
    const list = [entry("text"), ...step("Read"), ...step("Grep"), ...imageStep(), ...step("Read"), ...step("Glob"), entry("text")];
    expect(shape(fold(list))).toEqual(["text", "group:2", "tool_call:read", "group:2", "text"]);
  });

  it("finished_reasoning_joins_the_noise_run_and_streaming_reasoning_stands_alone", () => {
    const list = [...step("Read"), entry("reasoning"), ...step("Grep"), entry("reasoning", { state: "streaming" })];
    const items = fold(list, { working: true });
    expect(shape(items)).toEqual(["group:2", "reasoning"]);
    expect(groupOf(items[0])?.entries).toHaveLength(3);
  });

  it("only_reads_and_searches_make_an_explore_line", () => {
    const explore = fold([...step("Read"), ...step("Grep"), entry("reasoning"), ...step("Read"), entry("text")]);
    expect(groupOf(explore[0])?.explore).toBe(true);
    const mixed = fold([...step("Read"), ...step("ToolSearch"), entry("text")]);
    expect(groupOf(mixed[0])?.explore).toBe(false);
    expect(groupOf(mixed[0])?.label).toBe("2 шага");
  });

  it("a_failed_noise_step_is_counted_on_the_line", () => {
    const items = fold([...step("Read"), ...step("Read", { failed: true }), entry("text")]);
    expect(groupOf(items[0])?.failed).toBe(1);
  });

  it("the_running_noise_call_lives_inside_the_line_and_is_not_duplicated", () => {
    const current = running("ToolSearch");
    const items = fold([entry("text"), ...step("Read"), ...step("Grep"), current], { working: true });
    expect(shape(items)).toEqual(["text", "group:3"]);
    expect(groupOf(items[1])?.current?.id).toBe(current.kind === "block" ? current.block.id : "");
    expect(items.filter((item) => item.key === current.key)).toHaveLength(0);
  });

  it("a_lone_running_noise_call_is_one_plain_row", () => {
    const current = running("ToolSearch");
    const items = fold([entry("text"), entry("reasoning"), current], { working: true });
    expect(shape(items)).toEqual(["text", "reasoning", "tool_call:ToolSearch"]);
  });

  it("grouping_is_the_same_while_the_turn_runs_and_after_it", () => {
    const folds = new FeedFolds();
    const list = [entry("text"), ...step("Read"), ...step("Grep"), ...step("mcp__canterlot__memory_search"), ...step("Read"), ...step("WebSearch"), running("Read")];
    const live = fold(list, { working: true }, folds);
    const done = fold(list, { working: false }, folds);
    expect(done.map((item) => item.key)).toEqual(live.map((item) => item.key));
    expect(shape(done)).toEqual(["text", "group:2", "tool_call:mcp__canterlot__memory_search", "group:3"]);
    expect(groupOf(live.at(-1))?.current).not.toBeNull();
    expect(groupOf(done.at(-1))?.current).toBeNull();
  });

  it("a_call_waiting_for_the_owners_permission_keeps_its_own_row", () => {
    const asked = running("mcp__chrome__navigate_page");
    const items = fold([...step("Read"), ...step("Grep"), asked, request("r1")], { working: true });
    expect(shape(items)).toEqual(["group:2", "tool_call:mcp__chrome__navigate_page", "request"]);
    // Ход кончился, запрос решён: строка стоит там же.
    expect(shape(fold([...step("Read"), ...step("Grep"), asked, request("r1")]))).toEqual(["group:2", "tool_call:mcp__chrome__navigate_page", "request"]);
  });

  it("noise_of_different_agents_does_not_fold_together", () => {
    const list = [...step("Read"), ...step("Read", { agent: "subagent-1" }), ...step("Grep", { agent: "subagent-1" }), entry("text")];
    const items = fold(list);
    expect(shape(items)).toEqual(["tool_call:Read", "group:2", "text"]);
  });

  it("errors_text_and_significant_cards_split_a_run", () => {
    const list = [...step("Read"), ...step("Read"), entry("warning"), ...step("Read"), ...step("Read"), entry("text"), ...step("Read"), ...step("Read"), ...step("Edit"), ...step("Read"), ...step("Read")];
    expect(shape(fold(list))).toEqual(["group:2", "warning", "group:2", "text", "group:2", "tool_call:Edit", "group:2"]);
  });

  it("stays_keeps_a_noise_looking_row_visible", () => {
    const [call, result] = step("Read");
    const id = call!.kind === "block" ? call!.block.id : "";
    const items = fold([...step("Read"), call!, result!, ...step("Read")], { stays: (block) => block.id === id });
    expect(shape(items)).toEqual(["tool_call:Read", "tool_call:Read", "tool_call:Read"]);
  });

  it("group_keeps_its_name_when_it_grows_from_both_ends", () => {
    const folds = new FeedFolds();
    const older = step("Read");
    const middle = [...step("Read"), ...step("Grep"), ...step("Read")];
    const newer = step("Grep");
    const first = fold(middle, {}, folds)[0]?.key;
    expect(fold([...older, ...middle], {}, folds)[0]?.key).toBe(first);
    expect(fold([...older, ...middle, ...newer], {}, folds)[0]?.key).toBe(first);
  });

  it("a_split_group_gets_two_names", () => {
    const folds = new FeedFolds();
    const left = [...step("Read"), ...step("Read"), ...step("Read")];
    const right = [...step("Read"), ...step("Read"), ...step("Read")];
    fold([...left, ...right], {}, folds);
    const items = fold([...left, entry("text"), ...right], {}, folds);
    expect(new Set(items.map((item) => item.key)).size).toBe(3);
  });
});

describe("browser folding", () => {
  const blockList = (entries: TimelineEntry[]) =>
    entries.flatMap((entry) => (entry.kind === "block" && entry.block.kind === "tool_call" ? [entry.block] : []));

  it("three_browser_reads_fold_into_one_browser_line", async () => {
    const list = [entry("text"), ...step("mcp__agent-f__read_page"), ...step("mcp__agent-f__snapshot"), ...step("mcp__agent-f__find"), entry("text")];
    const items = fold(list);
    expect(shape(items)).toEqual(["text", "group:3", "text"]);
    expect(groupOf(items[1])?.browser).toBe(true);
    expect(groupOf(items[1])?.explore).toBe(false);
    const { browserCounts } = await import("#lib/timeline/cards/defs/browser.js");
    expect(browserCounts(blockList(groupOf(items[1])!.entries))).toEqual({ pages: 2, searches: 1, actions: 0 });
  });

  it("a_browser_action_between_reads_splits_the_line", () => {
    const list = [...step("mcp__agent-f__read_page"), ...step("mcp__agent-f__read_page"), ...step("mcp__agent-f__click"), ...step("mcp__agent-f__read_page")];
    expect(shape(fold(list))).toEqual(["group:2", "tool_call:mcp__agent-f__click", "tool_call:mcp__agent-f__read_page"]);
  });
});

describe("cut", () => {
  const rows = (count: number, from = 0) => Array.from({ length: count }, (_, index) => ({ key: `k${from + index}` }));

  it("is_decided_once_and_rows_added_later_stay_visible", () => {
    const folds = new FeedFolds();
    const first = folds.view("card", rows(70, 100), false);
    expect(first.hidden).toBe(30);
    expect(first.seam).toBe("k150");
    const grown = folds.view("card", [...rows(30, 70), ...rows(70, 100), ...rows(5, 170)], false);
    expect(grown.hidden).toBe(30);
    expect(grown.shown.map((row) => row.key)).toContain("k70");
    expect(grown.shown.map((row) => row.key)).toContain("k174");
  });

  it("never_cuts_a_list_first_seen_short_or_live", () => {
    const folds = new FeedFolds();
    folds.view("short", rows(40), false);
    expect(folds.view("short", rows(200), false).hidden).toBe(0);
    folds.view("live", rows(70), true);
    expect(folds.view("live", rows(70), false).hidden).toBe(0);
  });

  it("is_gone_after_reveal", () => {
    const folds = new FeedFolds();
    folds.view("card", rows(70), false);
    folds.reveal("card");
    expect(folds.view("card", rows(70), false).hidden).toBe(0);
  });
});
