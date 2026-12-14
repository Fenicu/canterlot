import { describe, expect, it } from "vitest";
import { modelLabel } from "#lib/format/labels.js";
import type { DraftStore } from "#lib/drafts/store.js";
import type { OpJournal } from "#lib/ops/journal.js";
import { summarizeRun } from "#lib/screens/chat/info.js";
import { ChatStore, type ChatApi, type HistoryBlock } from "#lib/stores/chat.svelte.js";
import { BlockModel } from "#lib/stores/blocks.js";
import type { ConnectionManager } from "#lib/sync/connection.js";
import {
  agentTitle,
  cleanToolOutput,
  subagentCopy,
  toolBackground,
  toolFailed,
  toolLabel,
  toolStatusText,
  toolTiming,
  toolTitle,
} from "#lib/timeline/present.js";
import { blockLinks, buildRows, shownInCard } from "#lib/timeline/rows.js";
import { FIRST_DIALOG, firstDialogBlock } from "../../../testing/fixtures/first-dialog";

const CONV = "01a19179-9c91-73e5-bfc8-f4cb774a303d";

function loaded(items = FIRST_DIALOG): ChatStore {
  const api: ChatApi = {
    conversationSnapshot: async () => ({ cursor: "0", data: {} }),
    history: async () => ({ items }),
    events: async () => ({ events: [], head: "0" }),
    markRead: async () => undefined,
  };
  const chat = new ChatStore(CONV, {
    api,
    ops: { ops: new Map(), settle() {}, onOrphanRefused: () => () => undefined } as unknown as OpJournal,
    drafts: {} as DraftStore,
    connection: { subscribe: () => ({ release() {}, status: "idle", cursor: "0" }) } as unknown as ConnectionManager,
    blockIO: {
      fetchContent: async () => ({ content: "", offset: 0, rev: 0, state: "streaming", total_bytes: 0 }),
      sha256Hex: async () => "",
    },
    clock: { now: () => 0 },
    probe: {},
  });
  chat.applier.applySnapshot({ history: { items } } as never, "0");
  return chat;
}

const calls = (chat: ChatStore, tool: string): BlockModel[] =>
  [...chat.blocks.values()].filter((block) => block.toolName === tool);

function pill(chat: ChatStore, call: BlockModel, working = false): string {
  const links = blockLinks(chat.timeline.entries);
  const result = links.result(call.id);
  const timing = toolTiming(call, result, working);
  return toolStatusText({ ...timing, error: false, now: Date.parse("2026-10-31T11:00:00Z") });
}

describe("first dialog: durations", () => {
  it("come_from_the_call_to_its_result", () => {
    const chat = loaded();
    expect(pill(chat, calls(chat, "ToolSearch")[0]!)).toBe("26 мс");
    expect(pill(chat, calls(chat, "AskUserQuestion")[0]!)).toBe("43 с");
    expect(pill(chat, calls(chat, "Bash")[0]!)).toBe("0,1 с");
  });

  it("a_command_that_started_in_the_background_says_so_and_a_blocked_one_does_not", () => {
    const chat = loaded();
    const links = blockLinks(chat.timeline.entries);
    const [blocked, launched] = calls(chat, "Bash").slice(-2);
    expect(toolBackground(links.result(launched!.id))).toBe(true);
    expect(toolBackground(links.result(blocked!.id))).toBe(false);
    expect(toolBackground(null)).toBe(false);
  });

  it("background_sleep_is_as_short_as_the_tool_call_really_was", () => {
    const chat = loaded();
    const launched = calls(chat, "Bash").at(-1)!;
    expect(launched.summary).toBe("Bash: sleep 90");
    expect(pill(chat, launched)).toBe("14 мс");
  });

  it("call_without_a_result_is_live_while_the_turn_runs_and_silent_after", () => {
    const call = firstDialogBlock((block) => block.tool_name === "Read");
    const chat = loaded(FIRST_DIALOG.filter((item) => item.kind === "block" && item.id === call.id));
    const only = calls(chat, "Read")[0]!;
    expect(toolTiming(only, null, true).running).toBe(true);
    expect(pill(chat, only, false)).toBe("");
  });

  it("call_that_keeps_its_own_time_shows_it_without_a_result", () => {
    const call = firstDialogBlock((block) => block.tool_name === "Read");
    const own: HistoryBlock = { ...call, finished_at: "2026-10-31T10:21:58.368Z" };
    const chat = loaded([own]);
    expect(pill(chat, calls(chat, "Read")[0]!)).toBe("2 с");
  });

  it("rule_allowed_call_has_no_true_start_and_shows_nothing", () => {
    const chat = loaded();
    const call = calls(chat, "Read")[0]!;
    call.approvedBy = "cli_policy";
    expect(pill(chat, call)).toBe("");
  });
});

describe("first dialog: orphan results", () => {
  const orphan = (block: HistoryBlock) => block.block_kind === "tool_result" && block.agent === "Explore";

  it("leave_the_main_feed_for_the_lane_of_the_subagent", () => {
    const chat = loaded();
    const main = buildRows(chat.timeline.entries).flatMap((row) => row.entries);
    const shown = main.flatMap((entry) => (entry.kind === "block" ? [entry.block.id] : []));
    expect(shown).not.toContain(firstDialogBlock(orphan).id);
    const agent = calls(chat, "Agent")[0]!;
    const lane = buildRows(chat.timeline.entries, { laneRoot: agent.id })
      .flatMap((row) => row.entries)
      .flatMap((entry) => (entry.kind === "block" ? [entry.block.id] : []));
    expect(lane).toContain(firstDialogBlock(orphan).id);
  });

  it("name_the_subagent_on_its_row", () => {
    const chat = loaded();
    const links = blockLinks(chat.timeline.entries);
    const agent = calls(chat, "Agent")[0]!;
    expect(subagentCopy(agent, links.children(agent.id), { result: null, working: false }).title).toBe("Субагент · Explore · Opus 5.5");
  });

  it("without_a_subagent_call_stay_visible", () => {
    const result = firstDialogBlock(orphan);
    const chat = loaded([{ ...result, agent: "orchestrator" }]);
    const rows = buildRows(chat.timeline.entries);
    expect(rows.some((row) => row.kind === "answer")).toBe(true);
  });
});

describe("first dialog: names", () => {
  it("main_agent_is_shown_as_the_harness", () => {
    const claude = { title: "Claude Code", provider: "claude" };
    expect(agentTitle("orchestrator", claude)).toBe("Claude");
    expect(agentTitle("orchestrator", { title: "Codex", provider: "codex" })).toBe("Codex");
    expect(agentTitle("orchestrator", { title: "OpenCode", provider: "opencode" })).toBe("OpenCode");
    expect(agentTitle("orchestrator", { title: "Pi", provider: "pi" })).toBe("Pi");
    expect(agentTitle("orchestrator", null)).toBe("Агент");
    expect(agentTitle("reviewer", claude)).toBe("Reviewer");
  });

  it("subagent_row_takes_the_name_from_its_own_blocks_and_never_the_internal_label", () => {
    const chat = loaded();
    const agent = calls(chat, "Agent")[0]!;
    const handBack = [...chat.blocks.values()].find((block) => block.parentId === agent.id)!;
    expect(subagentCopy(agent, [handBack], { result: null, working: false }).title).toBe("Субагент · Opus 5.5");
    const explore = [...chat.blocks.values()].find((block) => block.agent === "Explore")!;
    const copy = subagentCopy(agent, [handBack, explore], { result: null, working: true });
    expect(copy.title).toBe("Субагент · Explore · Opus 5.5");
    expect(copy.detail).toBe("Работает · Find note.txt in check dir");
    expect(copy.state).toBe("running");
  });

  it("finished_subagent_says_done_with_the_real_duration", () => {
    const chat = loaded();
    const links = blockLinks(chat.timeline.entries);
    const agent = calls(chat, "Agent")[0]!;
    const result = links.result(agent.id);
    expect(result?.agent).toBe("orchestrator");
    const copy = subagentCopy(agent, links.children(agent.id), { result, working: false });
    expect(copy.detail).toBe("Готово · Find note.txt in check dir");
    expect(copy.state).toBe("done");
    expect(toolStatusText({ ...toolTiming(agent, result, false), error: false, now: 0 })).toBe("3 с");
  });

  it("a_step_of_the_subagent_is_not_its_result", () => {
    const chat = loaded(FIRST_DIALOG.filter((item) => !(item.kind === "block" && item.block_kind === "tool_result" && item.agent === "orchestrator" && item.created_seq === "167")));
    const links = blockLinks(chat.timeline.entries);
    const agent = calls(chat, "Agent")[0]!;
    expect(links.result(agent.id)).toBeNull();
    const copy = subagentCopy(agent, links.children(agent.id), { result: null, working: true });
    expect(copy.state).toBe("running");
  });

  it("failed_subagent_says_so_and_a_lost_one_does_not_claim_success", () => {
    const chat = loaded();
    const links = blockLinks(chat.timeline.entries);
    const agent = calls(chat, "Agent")[0]!;
    const result = links.result(agent.id)!;
    result.summary = "error";
    const failed = subagentCopy(agent, links.children(agent.id), { result, working: false });
    expect(failed.detail).toBe("Ошибка · Find note.txt in check dir");
    expect(failed.state).toBe("error");
    const lost = subagentCopy(agent, [], { result: null, working: false });
    expect(lost.detail).toBe("Прервано · Find note.txt in check dir");
    expect(lost.state).toBe("stopped");
  });

  it("answer_sheet_names_the_harness_and_the_model_for_people", () => {
    const part = { agent: "orchestrator", model: "claude-opus-5-5", kind: "main" };
    const info = summarizeRun({ parts: [part] } as never, { title: "Claude Code", provider: "claude" });
    expect(info.parts[0]).toEqual({ title: "Основной ответ", sub: "Claude", model: "Opus 5.5" });
  });

  it("model_ids_read_as_product_names", () => {
    expect(modelLabel("claude-opus-5-5")).toBe("Opus 5.5");
    expect(modelLabel("claude-haiku-5-5")).toBe("Haiku 5.5");
    expect(modelLabel("claude-opus-4-6")).toBe("Opus 4.6");
    expect(modelLabel("claude-sonnet-4-5-20250929")).toBe("Sonnet 4.5");
    expect(modelLabel("opus[1m]")).toBe("Opus 1M");
    expect(modelLabel("openai/gpt-5.6")).toBe("gpt-5.6");
  });
});

describe("first dialog: tool titles", () => {
  it("name_and_argument_appear_once", () => {
    expect(toolTitle({ toolName: "Bash", summary: "Bash: sleep 90" })).toEqual({ name: "Bash", server: "", argument: "sleep 90" });
    expect(toolTitle({ toolName: "Read", summary: "Read: /tmp/canterlot-check/note.txt" }).argument).toBe("/tmp/canterlot-check/note.txt");
    expect(toolTitle({ toolName: "ToolSearch", summary: "ToolSearch" }).argument).toBe("");
    expect(toolTitle({ toolName: "AskUserQuestion", summary: null }).argument).toBe("");
    expect(toolTitle({ toolName: "Read", summary: "src/lib/timeline" }).argument).toBe("src/lib/timeline");
    // Pi/OpenCode без аргумента: после имени остаётся только служебный статус воркера.
    expect(toolTitle({ toolName: "todo", summary: "todo, completed" }).argument).toBe("");
  });

  it("a_generated_image_row_is_named_in_russian", () => {
    expect(toolTitle({ toolName: "image_generation", summary: "рыжий кот" })).toEqual({ name: "Картинка", server: "", argument: "рыжий кот" });
  });

  it("mcp_names_lose_the_technical_prefix", () => {
    const own = "mcp__canterlot__canterlot_limits";
    expect(toolTitle({ toolName: own, summary: own })).toEqual({ name: "canterlot_limits", server: "", argument: "" });
    expect(toolTitle({ toolName: "mcp__remnawave__users_get_users", summary: "mcp__remnawave__users_get_users" }))
      .toEqual({ name: "users_get_users", server: "remnawave", argument: "" });
    expect(toolTitle({ toolName: "mcp__plugin_context7_context7__query-docs", summary: null }).server).toBe("context7");
  });
});

describe("first dialog: row labels", () => {
  it("file_rows_lead_with_the_name", () => {
    expect(toolLabel(toolTitle({ toolName: "Read", summary: "Read: /tmp/canterlot-check/note.txt" }))).toEqual({ text: "note.txt", dir: "/tmp/canterlot-check" });
    expect(toolLabel(toolTitle({ toolName: "Read", summary: "Read: note.txt" }))).toEqual({ text: "note.txt", dir: "" });
  });

  it("old_command_summaries_lose_the_heredoc_and_other_lines", () => {
    expect(toolLabel(toolTitle({ toolName: "Bash", summary: "Bash: cat > a <<'EOF'\nтело" })).text).toBe("cat > a");
    expect(toolLabel(toolTitle({ toolName: "Bash", summary: "Bash: ls\nrm x" })).text).toBe("ls");
  });
});

describe("first dialog: reasoning", () => {
  it("empty_rows_are_not_in_the_card_and_text_rows_stay", () => {
    const chat = loaded();
    const reasoning = [...chat.blocks.values()].filter((block) => block.kind === "reasoning");
    expect(reasoning.filter(shownInCard)).toHaveLength(2);
    expect(reasoning).toHaveLength(5);
  });
});

describe("first dialog: failed tool", () => {
  it("is_recognised_by_the_old_wrapper_and_by_the_new_mark", () => {
    const chat = loaded();
    const links = blockLinks(chat.timeline.entries);
    const blocked = links.result(calls(chat, "Bash").at(-2)!.id)!;
    expect(toolFailed(blocked)).toBe(true);
    expect(toolFailed(links.result(calls(chat, "Bash").at(-1)!.id))).toBe(false);
    expect(toolFailed(null)).toBe(false);
    blocked.summary = "error";
    blocked.body = "File does not exist.";
    blocked.text = blocked.body;
    expect(toolFailed(blocked)).toBe(true);
  });

  it("output_loses_the_wrapper", () => {
    expect(cleanToolOutput("<tool_use_error>Blocked: standalone sleep 90.</tool_use_error>")).toBe("Blocked: standalone sleep 90.");
    expect(cleanToolOutput("plain <b>text</b>")).toBe("plain <b>text</b>");
  });
});

describe("background subagent and command", () => {
  const launched = (call: BlockModel): BlockModel => {
    const result = new BlockModel("launch", "tool_result");
    result.parentId = call.id;
    result.summary = "async_launched";
    result.state = "final";
    result.createdAt = 1;
    result.finishedAt = 1;
    return result;
  };
  const agentCall = (): BlockModel => {
    const call = new BlockModel("call", "tool_call");
    call.toolName = "Agent";
    call.state = "final";
    call.startedAt = 1000;
    call.finishedAt = 1000;
    call.createdAt = 1000;
    return call;
  };
  const running = { state: "running", kind: "agent", endedAt: null };

  it("launch_result_is_not_the_result_of_the_call", () => {
    const call = agentCall();
    const timing = toolTiming(call, launched(call), false, running);
    expect(timing).toMatchObject({ running: true, finishedAt: null });
    const copy = subagentCopy(call, [], { result: launched(call), working: false, background: running });
    expect(copy.state).toBe("running");
    expect(copy.detail.startsWith("Работает")).toBe(true);
  });

  it("launch_result_without_a_task_is_still_not_done", () => {
    const call = agentCall();
    expect(toolTiming(call, launched(call), true).running).toBe(true);
    expect(subagentCopy(call, [], { result: launched(call), working: false }).state).toBe("stopped");
  });

  it("subagent_ends_by_its_task_with_the_real_duration", () => {
    const call = agentCall();
    const end = (state: string) => ({ state, kind: "agent", endedAt: 4000 });
    for (const [state, word, want] of [
      ["completed", "Готово", "done"],
      ["failed", "Ошибка", "error"],
      ["stopped", "Прервано", "stopped"],
    ] as const) {
      const copy = subagentCopy(call, [], { result: launched(call), working: false, background: end(state) });
      expect(copy.state).toBe(want);
      expect(copy.detail.startsWith(word)).toBe(true);
    }
    expect(toolTiming(call, launched(call), false, end("completed"))).toMatchObject({
      running: false,
      finishedAt: 4000,
    });
  });
});
