import { describe, expect, it } from "vitest";
import {
  BlockModel,
  BlockSync,
  applyBlockEvent,
  sha256Hex,
  type BlockIO,
} from "#lib/stores/blocks.js";
import type { HubEvent } from "#lib/sync/wire.js";

const BLOCK = "00000000-0000-4000-8000-0000000000b1";
const CONV = "00000000-0000-4000-8000-0000000000aa";

function ev(kind: string, payload: unknown, seq: string): HubEvent {
  return {
    v: 1,
    id: "00000000-0000-4000-8000-0000000000ee",
    correlation_id: "00000000-0000-4000-8000-0000000000ef",
    scope: `conversation:${CONV}`,
    scope_seq: seq,
    scope_seq_from: seq,
    committed_at: "2026-10-28T12:00:00.000Z",
    committed_at_from: "2026-10-28T12:00:00.000Z",
    conversation_id: CONV,
    execution_id: null,
    kind,
    payload,
  } as HubEvent;
}

function started(): HubEvent {
  return ev(
    "block_started",
    {
      block_id: BLOCK,
      rev: 0,
      kind: "text",
      input_command_id: null,
      parent_block_id: null,
      agent: "agent",
      model: "opus",
      tool_name: null,
      summary: null,
      approved_by: null,
    },
    "1",
  );
}

function delta(base: number, rev: number, append: string): HubEvent {
  return ev(
    "block_delta",
    { block_id: BLOCK, base_rev: base, rev, append },
    String(rev),
  );
}

function final(text: string, checksum: string, omitted: boolean): HubEvent {
  return ev(
    "block_final",
    {
      block_id: BLOCK,
      rev: 2,
      text,
      checksum,
      text_omitted: omitted,
      summary: null,
    },
    "2",
  );
}

function noTextFinal(checksum: string): HubEvent {
  return ev(
    "block_final",
    {
      block_id: BLOCK,
      rev: 2,
      checksum,
      text_omitted: true,
      summary: null,
    },
    "2",
  );
}

async function drive(
  blocks: Map<string, BlockModel>,
  events: HubEvent[],
  io: BlockIO,
): Promise<BlockSync> {
  const sync = new BlockSync(blocks, io);
  for (const event of events) sync.handle(applyBlockEvent(blocks, event));
  await sync.settled;
  return sync;
}

describe("block verification", () => {
  it("does_not_hash_the_body_the_hub_already_sent", async () => {
    const blocks = new Map<string, BlockModel>();
    let hashes = 0;
    await drive(
      blocks,
      [started(), delta(0, 1, "черновик"), final("черновик", "00", false)],
      {
        sha256Hex: () => {
          hashes++;
          return Promise.resolve("00");
        },
        fetchContent: () => {
          throw new Error("no_refetch");
        },
      },
    );
    expect(hashes).toBe(0);
    expect(blocks.get(BLOCK)!.state).toBe("final");
    expect(blocks.get(BLOCK)!.text).toBe("черновик");
  });

  it("late_incomplete_does_not_downgrade_a_final_block", async () => {
    const blocks = new Map<string, BlockModel>();
    await drive(
      blocks,
      [
        started(),
        delta(0, 1, "готово"),
        final("готово", "00", false),
        ev(
          "block_incomplete",
          { block_id: BLOCK, rev: 2, reason: "interrupted" },
          "3",
        ),
      ],
      {
        sha256Hex: () => Promise.resolve("00"),
        fetchContent: () => {
          throw new Error("no_refetch");
        },
      },
    );
    expect(blocks.get(BLOCK)!.state).toBe("final");
  });

  it("still_verifies_the_accumulated_body_when_the_hub_omitted_the_text", async () => {
    const blocks = new Map<string, BlockModel>();
    const text = "накоплено";
    const checksum = await sha256Hex(text);
    await drive(
      blocks,
      [started(), delta(0, 1, text), final("", checksum, true)],
      {
        sha256Hex,
        fetchContent: () => {
          throw new Error("no_refetch");
        },
      },
    );
    expect(blocks.get(BLOCK)!.state).toBe("final");
    expect(blocks.get(BLOCK)!.text).toBe(text);
  });

  it("keeps_the_assembled_text_when_the_final_event_has_no_text_field", async () => {
    const blocks = new Map<string, BlockModel>();
    const text = "собранный потоком ответ";
    const checksum = await sha256Hex(text);
    let fetched = 0;
    await drive(
      blocks,
      [started(), delta(0, 1, text), noTextFinal(checksum)],
      {
        sha256Hex,
        fetchContent: () => {
          fetched++;
          throw new Error("no_refetch");
        },
      },
    );
    expect(fetched).toBe(0);
    expect(blocks.get(BLOCK)!.state).toBe("final");
    expect(blocks.get(BLOCK)!.text).toBe(text);
  });

  it("a_replayed_omitted_final_does_not_reverify_a_block_that_is_already_final", async () => {
    const blocks = new Map<string, BlockModel>();
    const text = "готово";
    const checksum = await sha256Hex(text);
    const io: BlockIO = {
      sha256Hex,
      fetchContent: () => {
        throw new Error("no_refetch");
      },
    };
    await drive(
      blocks,
      [started(), delta(0, 1, text), final(text, checksum, false)],
      io,
    );
    let fetched = 0;
    let hashes = 0;
    const sync = await drive(blocks, [noTextFinal("не тот")], {
      sha256Hex: () => {
        hashes++;
        return Promise.resolve("00");
      },
      fetchContent: () => {
        fetched++;
        throw new Error("no_refetch");
      },
    });
    expect(fetched).toBe(0);
    expect(hashes).toBe(0);
    expect(sync.diagnostics).toEqual([]);
    expect(blocks.get(BLOCK)!.checksum).toBe(checksum);
    expect(blocks.get(BLOCK)!.text).toBe(text);
  });

  it("refetches_the_block_when_the_omitted_final_checksum_does_not_match", async () => {    const blocks = new Map<string, BlockModel>();
    const assembled = "черновик";
    const stored = "готовый ответ";
    const checksum = await sha256Hex(stored);
    let fetched = 0;
    const sync = await drive(
      blocks,
      [started(), delta(0, 1, assembled), noTextFinal(checksum)],
      {
        sha256Hex,
        fetchContent: () => {
          fetched++;
          return Promise.resolve({
            content: stored,
            offset: 0,
            next_offset: null,
            rev: 2,
            state: "final",
            total_bytes: stored.length,
            checksum,
          });
        },
      },
    );
    expect(fetched).toBe(1);
    expect(blocks.get(BLOCK)!.state).toBe("final");
    expect(blocks.get(BLOCK)!.text).toBe(stored);
    expect(
      sync.diagnostics.some(
        (item) =>
          item.type === "diag" && item.kind === "block_checksum_mismatch",
      ),
    ).toBe(true);
  });

  it("a_verified_refetch_from_the_start_clears_a_known_revision_gap", async () => {
    const blocks = new Map<string, BlockModel>();
    const stored = "готовый ответ";
    const checksum = await sha256Hex(stored);
    const sync = new BlockSync(blocks, {
      sha256Hex,
      fetchContent: () => Promise.resolve({
        content: stored, offset: 0, next_offset: null, rev: 2, state: "final",
        total_bytes: stored.length, checksum,
      }),
    });
    for (const event of [started(), delta(0, 1, "черновик")])
      sync.handle(applyBlockEvent(blocks, event));
    blocks.get(BLOCK)!.revisionGap = true;
    sync.handle(applyBlockEvent(blocks, noTextFinal(checksum)));
    await sync.settled;
    const block = blocks.get(BLOCK)!;
    expect(block.state).toBe("final");
    expect(block.text).toBe(stored);
    expect(block.revisionGap).toBe(false);
  });

  it("a_checksum_verified_omitted_final_clears_a_known_revision_gap", async () => {
    const blocks = new Map<string, BlockModel>();
    const text = "накоплено целиком";
    const checksum = await sha256Hex(text);
    const sync = new BlockSync(blocks, {
      sha256Hex,
      fetchContent: () => { throw new Error("no_refetch"); },
    });
    for (const event of [started(), delta(0, 1, text)])
      sync.handle(applyBlockEvent(blocks, event));
    blocks.get(BLOCK)!.revisionGap = true;
    sync.handle(applyBlockEvent(blocks, noTextFinal(checksum)));
    await sync.settled;
    const block = blocks.get(BLOCK)!;
    expect(block.state).toBe("final");
    expect(block.revisionGap).toBe(false);
  });

  it("assembles_every_page_before_publishing_a_refetched_final", async () => {
    const blocks = new Map<string, BlockModel>();
    const text = "a".repeat(307_200);
    const checksum = await sha256Hex(text);
    await drive(
      blocks,
      [started(), delta(0, 1, "черновик"), noTextFinal(checksum)],
      {
        sha256Hex,
        fetchContent: (_blockId, offset) => {
          const end = offset === 0 ? 262_144 : text.length;
          return Promise.resolve({
            content: text.slice(offset, end),
            offset,
            next_offset: end < text.length ? end : null,
            rev: 2,
            state: "final",
            total_bytes: text.length,
            checksum,
          });
        },
      },
    );
    const block = blocks.get(BLOCK)!;
    expect(block.state).toBe("final");
    expect(block.body).toHaveLength(307_200);
    expect(block.bytes).toBe(307_200);
    expect(block.truncated).toBe(false);
  });
});
