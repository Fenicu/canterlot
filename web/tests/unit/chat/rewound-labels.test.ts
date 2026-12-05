import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import OwnerMessages from "#lib/screens/chat/OwnerMessages.svelte";
import SearchView from "#lib/search/SearchView.svelte";
import { SearchStore } from "#lib/search/store.svelte.js";
import type { ChatStore } from "#lib/stores/chat.svelte.js";
import type { components } from "#lib/api/generated/openapi.js";

type OwnerInput = components["schemas"]["OwnerInputView"];
type Hit = components["schemas"]["Hit"];

const REWIND = "00000000-0000-4000-8000-0000000000d1";

describe("отметки откаченных записей", () => {
  let instance: ReturnType<typeof mount> | undefined;

  beforeEach(() => {
    class QuietObserver {
      observe(): void {}
      unobserve(): void {}
      disconnect(): void {}
    }
    vi.stubGlobal("ResizeObserver", QuietObserver);
    vi.stubGlobal("IntersectionObserver", QuietObserver);
  });

  afterEach(() => {
    if (instance) void unmount(instance);
    instance = undefined;
    document.body.textContent = "";
    vi.unstubAllGlobals();
  });

  it("список сообщений владельца подписывает только откаченное", async () => {
    const items: OwnerInput[] = [
      { id: "00000000-0000-4000-8000-000000000001", seq: "2", created_at: "2026-11-25T10:02:00Z", preview: "видимое", attachments_count: 0 },
      { id: "00000000-0000-4000-8000-000000000002", seq: "3", created_at: "2026-11-25T10:03:00Z", preview: "скрытое", attachments_count: 0, rewound_by: REWIND },
    ];
    const target = document.createElement("div");
    document.body.appendChild(target);
    const chat = {
      id: "00000000-0000-4000-8000-0000000000a1",
      ownSends: 0,
      ownerMessages: vi.fn().mockResolvedValue({ items, next_before: null }),
    } as unknown as ChatStore;
    instance = mount(OwnerMessages, { target, props: { chat, onpick: vi.fn() } });
    flushSync();

    await vi.waitFor(() => expect(target.querySelectorAll("[data-owner-rewound]")).toHaveLength(1));
    const labels = target.querySelectorAll("[data-owner-rewound]");
    expect(labels).toHaveLength(1);
    expect(labels[0]?.textContent).toBe("откачено");
    expect(labels[0]?.closest("button")?.textContent).toContain("скрытое");
  });

  it("результаты поиска подписывают только откаченное", async () => {
    const common = {
      conversation_id: "00000000-0000-4000-8000-0000000000a1",
      conversation_title: "Сессия",
      created_at: "2026-11-25T10:03:00Z",
      harness: "codex",
      model: "test-model",
      archived: false,
      origin_kind: null,
      snippet: [{ text: "совпадение", hit: true }],
    } satisfies Partial<Hit>;
    const hits: Hit[] = [
      { ...common, kind: "message", input_id: "00000000-0000-4000-8000-000000000001", block_id: null, seq: 2, jump_seq: 2 },
      { ...common, kind: "answer", input_id: null, block_id: "00000000-0000-4000-8000-000000000002", seq: 3, jump_seq: 3, rewound_by: REWIND },
    ];
    const target = document.createElement("div");
    document.body.appendChild(target);
    const store = new SearchStore(
      async () => ({ hits, next_cursor: null, total: 2, total_capped: false }),
      { q: "совпадение", period: "all", kind: "all", session: null },
    );
    instance = mount(SearchView, { target, props: { store, onpick: vi.fn() } });
    flushSync();

    await vi.waitFor(() => expect(target.querySelectorAll("[data-search-rewound]")).toHaveLength(1));
    const labels = target.querySelectorAll("[data-search-rewound]");
    expect(labels).toHaveLength(1);
    expect(labels[0]?.textContent).toBe("откачено");
    expect(labels[0]?.closest("button")?.textContent).toContain("ответ");
  });
});
