import { describe, expect, it } from "vitest";
import { hasMirroredSubagent, liveNodes, recoveredNodes } from "#lib/screens/chat/delegationNodes.js";
import { BlockModel } from "#lib/stores/blocks.js";
import type { ChatStore } from "#lib/stores/chat.svelte.js";

const T0 = Date.parse("2026-11-29T03:00:00.000Z");
const ID = "00000000-0000-0000-0000-000000000001";

function chat(harness: string, blocks: BlockModel[], facts: [string, string, string][]): ChatStore {
  return {
    detail: { harness: { id: harness } },
    requests: { items: new Map() },
    spawnQueue: [],
    execution: { state: "running", live: true },
    blocks: new Map(blocks.map((block) => [block.id, block])),
    backgroundFacts: new Map(
      facts.map(([blockId, kind, state]) => [blockId, { kind, state, endedAt: null, description: "Рельеф земли", startedAt: T0 }]),
    ),
  } as unknown as ChatStore;
}

describe("chat/delegationNodes", () => {
  it("a_subagent_whose_call_block_is_not_loaded_comes_from_the_background_mirror", () => {
    expect(liveNodes(chat("claude_code", [], [[ID, "agent", "running"], ["00000000-0000-0000-0000-000000000002", "bash", "running"]]))).toEqual([
      {
        block_id: ID,
        parent_block_id: null,
        started_at: new Date(T0).toISOString(),
        finished_at: null,
        state: "running",
        tool_name: "Agent",
        task: "Рельеф земли",
        subagent: null,
      },
    ]);
  });

  it("a_loaded_call_block_is_not_duplicated_by_the_mirror", () => {
    const call = new BlockModel(ID, "tool_call");
    call.toolName = "Agent";
    call.createdSeq = "1";
    call.state = "final";
    const nodes = liveNodes(chat("claude_code", [call], [[ID, "agent", "running"]]));
    expect(nodes.map((node) => [node.block_id, node.state])).toEqual([[ID, "running"]]);
  });

  it("opencode_launch_is_not_a_result_even_after_reload_from_an_old_hub", () => {
    const call = new BlockModel(ID, "tool_call");
    call.toolName = "subagent";
    call.state = "final";
    const result = new BlockModel("launch", "tool_result");
    result.parentId = ID;
    result.state = "final";
    const current = chat("opencode", [call, result], []);
    const [launch] = liveNodes(current);
    expect(launch).toMatchObject({ state: "unknown", finished_at: null });
    const old = { ...launch!, state: "done" };
    expect(recoveredNodes(chat("opencode", [], []), [old])[0]?.state).toBe("unknown");
    expect(recoveredNodes(chat("opencode", [], [[ID, "agent", "failed"]]), [old])[0]?.state).toBe("failed");
    expect(liveNodes(chat("opencode", [call], [[ID, "agent", "completed"]]))[0]?.state).toBe("done");
    expect(liveNodes(chat("opencode", [call], [[ID, "agent", "stopped"]]))[0]?.state).toBe("unknown");
    expect(hasMirroredSubagent(current)).toBe(true);
  });

  it("pi_script_lineage_and_unrelated_shell_output_do_not_create_agents", () => {
    const script = new BlockModel("script", "tool_call");
    script.toolName = "codemode";
    const nested = new BlockModel("nested", "tool_call");
    nested.toolName = "Bash";
    nested.parentId = script.id;
    expect(liveNodes(chat("pi", [script, nested], [[ID, "agent", "running"]]))).toEqual([]);
  });

  it("missing_harness_and_legacy_sweeps_are_not_terminal_evidence", () => {
    const call = new BlockModel(ID, "tool_call");
    call.toolName = "Agent";
    call.state = "final";
    const [node] = liveNodes(chat("", [call], []));
    expect(node?.state).toBe("unknown");
    const sweep = chat("claude_code", [call], [[ID, "agent", "stopped"]]);
    expect(recoveredNodes(sweep, [{ ...node!, state: "stopped" }])[0]?.state).toBe("unknown");
    const result = new BlockModel("end", "tool_result");
    result.parentId = ID;
    result.summary = "interrupted";
    result.state = "final";
    sweep.blocks.set(result.id, result);
    expect(recoveredNodes(sweep, [{ ...node!, state: "stopped" }])[0]?.state).toBe("stopped");
  });

  it("a_new_turn_does_not_restart_an_unanswered_call_or_overwrite_a_terminal_snapshot", () => {
    const call = new BlockModel(ID, "tool_call");
    call.toolName = "spawn_agent";
    call.state = "final";
    const current = chat("codex", [call], []);
    const [node] = liveNodes(current);
    expect(node?.state).toBe("unknown");
    expect(recoveredNodes(current, [{ ...node!, state: "done" }])[0]?.state).toBe("done");
    const result = new BlockModel("r", "tool_result");
    result.parentId = ID;
    result.state = "final";
    result.summary = "error";
    expect(recoveredNodes(chat("codex", [call, result], []), [{ ...node!, state: "running" }])[0]?.state).toBe("failed");
  });
});
