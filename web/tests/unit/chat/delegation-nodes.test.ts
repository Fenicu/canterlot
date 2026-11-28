import { describe, expect, it } from "vitest";
import { liveNodes } from "#lib/screens/chat/delegationNodes.js";
import { BlockModel } from "#lib/stores/blocks.js";
import type { ChatStore } from "#lib/stores/chat.svelte.js";

const T0 = Date.parse("2026-11-29T03:00:00.000Z");
const ID = "00000000-0000-0000-0000-000000000001";

function chat(harness: string, blocks: BlockModel[], facts: [string, string, string][]): ChatStore {
  return {
    detail: { harness: { id: harness } },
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

  it("untracked_harnesses_take_nothing_from_the_mirror", () => {
    expect(liveNodes(chat("opencode", [], [[ID, "agent", "running"]]))).toEqual([]);
  });
});
