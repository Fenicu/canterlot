import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import { SvelteMap } from "svelte/reactivity";
import { BlockModel } from "#lib/stores/blocks.js";
import type { ChatStore } from "#lib/stores/chat.svelte.js";
import InfoSheet from "#lib/screens/chat/InfoSheet.svelte";

const mocks = vi.hoisted(() => ({
  getRun: vi.fn(),
  getProjectInstructions: vi.fn(),
  getProjectInstruction: vi.fn(),
  putProjectInstruction: vi.fn(),
  roots: [] as HTMLElement[]
}));

vi.mock("#lib/api/client.js", () => ({
  getRun: mocks.getRun,
  getProjectInstructions: mocks.getProjectInstructions,
  getProjectInstruction: mocks.getProjectInstruction,
  putProjectInstruction: mocks.putProjectInstruction
}));
vi.mock("#lib/screens/presets/InstructionsEditor.svelte", () => ({
  default: () => undefined
}));
vi.mock("#lib/ui/Sheet.svelte", async () => ({
  default: (await import("./support/SheetStub.svelte")).default
}));
vi.mock("#lib/export/image.js", () => ({
  renderAnswerPages: vi.fn(async (root: HTMLElement) => {
    mocks.roots.push(root.cloneNode(true) as HTMLElement);
    return [new Blob(["png"], { type: "image/png" })];
  })
}));

const RUN_ID = "run-1";
const SOURCE = [
  "До схемы.",
  "",
  '<box><title>График</title><svg width="100%" viewBox="0 0 90 60"><rect x="2" y="3" width={20} height={30} fill="#5080aa"/><text x={4} y={45}>ONLY_IN_SHAPE</text></svg><text>Вывод карточки.</text></box>',
  "",
  "После схемы."
].join("\n");

function makeBlock(): BlockModel {
  const block = new BlockModel("info-export-block", "text");
  block.body = SOURCE;
  block.text = SOURCE;
  block.parentId = null;
  block.agent = "main";
  block.mainAssistantText = true;
  block.state = "final";
  block.rev = 1;
  block.inputCommandId = RUN_ID;
  return block;
}

function makeChat(detail: Record<string, unknown> | null): ChatStore {
  return {
    id: "c",
    detail,
    timeline: { entries: [] },
    blocks: new SvelteMap<string, BlockModel>([[block.id, block]]),
    settings: { effective: null }
  } as unknown as ChatStore;
}

let block = makeBlock();

async function exportViaInfoSheet(detail: Record<string, unknown> | null): Promise<HTMLElement> {
  const chat = makeChat(detail);
  const target = document.createElement("div");
  document.body.appendChild(target);
  const instance = mount(InfoSheet, {
    target,
    props: { chat, runId: RUN_ID, onclose: () => undefined }
  });
  flushSync();
  const old = Object.getOwnPropertyDescriptor(navigator, "clipboard");
  const write = vi.fn().mockResolvedValue(undefined);
  Object.defineProperty(navigator, "clipboard", { configurable: true, value: { write } });
  try {
    await vi.waitFor(() => {
      const button = [...target.querySelectorAll("button")].find((el) => el.textContent?.includes("картинкой"));
      expect(button).toBeDefined();
    });
    const button = [...target.querySelectorAll("button")].find((el) => el.textContent?.includes("картинкой"));
    button!.click();
    await vi.waitFor(() => expect(write).toHaveBeenCalledTimes(1));
    expect(document.querySelector(".export-block")).toBeNull();
    const captured = mocks.roots.at(-1);
    expect(captured).toBeDefined();
    return captured!;
  } finally {
    if (old) Object.defineProperty(navigator, "clipboard", old);
    else Reflect.deleteProperty(navigator, "clipboard");
    await unmount(instance);
    target.remove();
  }
}

beforeEach(() => {
  block = makeBlock();
  mocks.roots.length = 0;
  mocks.getRun.mockResolvedValue({
    data: {
      run_id: RUN_ID,
      input_id: "input-1",
      started_at: "2026-12-15T10:00:00.000Z",
      finished_at: "2026-12-15T10:01:00.000Z",
      duration_ms: 60000,
      context: null,
      limit: null,
      parts: [],
      usage: []
    }
  });
  mocks.getProjectInstructions.mockResolvedValue({ data: { root: "/srv/repo", files: [] } });
  mocks.getProjectInstruction.mockResolvedValue({
    data: { path: "", content: "", digest: "", present: true, truncated: false }
  });
  mocks.putProjectInstruction.mockResolvedValue({ data: {} });
});

afterEach(() => {
  document.body.textContent = "";
  vi.clearAllMocks();
});

describe("InfoSheet wiring of trusted DIL export context", () => {
  it("passes_trusted_context_from_supported_primary_chat_to_projection", async () => {
    const detail = {
      harness: { id: "pi", title: "Pi", provider: "pi" },
      parent_id: null,
      side_of: null,
      spawn_depth: 0
    };
    const result = await exportViaInfoSheet(detail);
    const text = result.textContent ?? "";
    expect(text).toContain("До схемы.");
    expect(text).toContain("Вывод карточки.");
    expect(text).toContain("После схемы.");
    expect(text).toContain("Схема не показана. Исходник — в Markdown.");
    expect(text).not.toContain("ONLY_IN_SHAPE");
    expect(text).not.toMatch(/<svg|<box/);
  });

  it("keeps_plain_fallback_for_missing_unknown_or_foreign_chat_context", async () => {
    const base = {
      harness: { id: "pi", title: "Pi", provider: "pi" },
      parent_id: null,
      side_of: null,
      spawn_depth: 0
    };
    const details: Array<[string, Record<string, unknown> | null]> = [
      ["missing", null],
      ["unknown_harness", { ...base, harness: { id: "gemini-cli", title: "Gemini", provider: "gemini" } }],
      ["child", { ...base, parent_id: "parent-1" }],
      ["side", { ...base, side_of: "parent-1" }],
      ["delegate", { ...base, spawn_depth: 1 }]
    ];
    for (const [name, detail] of details) {
      const result = await exportViaInfoSheet(detail);
      const text = result.textContent ?? "";
      expect(text, name).not.toContain("Схема не показана");
      expect(text, name).toContain("ONLY_IN_SHAPE");
      expect(text, name).toContain("<box");
    }
  });
});
