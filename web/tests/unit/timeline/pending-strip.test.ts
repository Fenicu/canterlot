import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, tick, unmount } from "svelte";
import PendingStrip from "#lib/timeline/PendingStrip.svelte";
import { bindReturned } from "#lib/composer/returned.js";
import type { ChatStore } from "#lib/stores/chat.svelte.js";

vi.mock("#lib/ui/Sheet.svelte", async () => ({ default: (await import("../chat/support/SheetStub.svelte")).default }));
vi.mock("#lib/app/runtime.js", () => ({
  getRuntime: () => ({ journal: { ops: new Map() }, drafts: {} }),
}));

function job(id: string, state: string, text: string) {
  return {
    id,
    conversation_id: "conv-1",
    run_at: "2026-10-30T12:00:00.000Z",
    content: [{ type: "text", text }],
    attachment_ids: state === "failed" ? ["att-1"] : [],
    state,
    input_id: null,
    attempts: 1,
  };
}

function chatWith(scheduled: ReturnType<typeof job>[]): ChatStore {
  return {
    id: "conv-1",
    scheduled,
    inputs: new Map(),
    strip: () => [],
  } as unknown as ChatStore;
}

describe("timeline/PendingStrip", () => {
  let instance: ReturnType<typeof mount> | undefined;

  afterEach(() => {
    if (instance) void unmount(instance);
    instance = undefined;
    document.body.textContent = "";
  });

  function render(chat: ChatStore, phone = false): HTMLElement {
    const target = document.createElement("div");
    document.body.appendChild(target);
    instance = mount(PendingStrip, { target, props: { chat, phone } });
    flushSync();
    return target;
  }

  const manyQueued = () =>
    ["первое", "второе", "третье", "четвёртое", "пятое"].map((text, index) => ({
      key: `k${index}`,
      id: `input-${index}`,
      text,
      attachments: [],
      state: "queued",
      revision: 1,
      cancelRequested: false,
    }));

  function phoneChat(over: Record<string, unknown> = {}): ChatStore {
    return {
      id: "conv-1",
      scheduled: [],
      inputs: new Map(),
      strip: () => manyQueued(),
      queue: { run_slot: "free" },
      activity: null,
      detail: null,
      ...over,
    } as unknown as ChatStore;
  }

  it("only_pending_jobs_promise_a_future_send", () => {
    const target = render(
      chatWith([
        job("a", "pending", "ждёт"),
        job("b", "fired", "ушло"),
        job("c", "cancelled", "отменено"),
      ]),
    );

    expect(target.textContent).toContain("ждёт");
    expect(target.textContent).not.toContain("ушло");
    expect(target.textContent).not.toContain("отменено");
    // Изменить, отменить и «⋯»: на телефоне две первые живут в меню.
    expect(target.querySelectorAll("button")).toHaveLength(3);
    expect(target.querySelector('[aria-label^="Действия с сообщением"]')).not.toBeNull();
  });

  it("failed_job_is_named_and_its_text_can_be_taken_back", () => {
    const chat = chatWith([job("d", "failed", "не ушло")]);
    const target = render(chat);
    expect(target.textContent).toContain("Не отправлено");
    expect(target.textContent).toContain("не ушло");

    const take = vi.fn();
    const stop = bindReturned("conv-1", take);
    target.querySelector("button")?.click();
    stop();

    expect(take).toHaveBeenCalledWith({
      text: "не ушло",
      attachments: [{ id: "att-1" }],
    });
    expect(chat.scheduled).toEqual([]);
  });

  it("hold_card_request_opens_the_editor_of_a_hidden_queued_message", async () => {
    const queued = ["первое", "второе", "третье", "четвёртое"].map((text, index) => ({
      key: `k${index}`,
      id: `input-${index}`,
      text,
      attachments: [],
      state: "queued",
      revision: 1,
      cancelRequested: false,
    }));
    const target = render({
      id: "conv-1",
      scheduled: [],
      inputs: new Map(),
      strip: () => queued,
      queue: { run_slot: "free" },
      activity: null,
      detail: null,
      stripEdit: { inputId: "input-3" },
    } as unknown as ChatStore);
    await Promise.resolve();
    flushSync();
    expect(target.querySelector("textarea")?.value).toBe("четвёртое");
  });

  it("phone_queue_lives_inside_one_sheet_without_inline_collapse", () => {
    const target = render(phoneChat(), true);
    // Полоса не рисуется в колонку чата: очередь только внутри листа.
    expect(target.querySelector(":scope > .strip")).toBeNull();
    const sheet = target.querySelector<HTMLElement>('section[aria-label="Очередь сообщений"]')!;
    expect(sheet).not.toBeNull();
    expect(sheet.dataset.open).toBe("false");
    // Граничного «Ещё» и второй свёртки внутри ограниченного листа нет: видны все пять.
    for (const text of ["первое", "второе", "третье", "четвёртое", "пятое"]) {
      expect(sheet.textContent).toContain(text);
    }
    expect(sheet.textContent).not.toContain("Ещё");
    expect(sheet.textContent).not.toContain("Свернуть");
  });

  it("phone_strip_edit_opens_the_sheet_and_focuses_the_hidden_editor", async () => {
    const target = render(phoneChat({ stripEdit: { inputId: "input-3" } }), true);
    await tick();
    flushSync();
    await tick();
    flushSync();
    const sheet = target.querySelector<HTMLElement>('section[aria-label="Очередь сообщений"]')!;
    expect(sheet.dataset.open).toBe("true");
    const editor = target.querySelector<HTMLTextAreaElement>("textarea")!;
    expect(editor.value).toBe("четвёртое");
    await vi.waitFor(() => expect(document.activeElement).toBe(editor));
  });

  it("phone_empty_queue_names_itself_instead_of_a_blank_sheet", () => {
    const target = render(phoneChat({ strip: () => [], scheduled: [] }), true);
    const sheet = target.querySelector<HTMLElement>('section[aria-label="Очередь сообщений"]')!;
    expect(sheet).not.toBeNull();
    expect(sheet.textContent).toContain("Очередь пуста");
  });

  it("desktop_still_collapses_above_three_with_more_button", () => {
    const target = render(phoneChat());
    expect(target.querySelector(":scope > .strip")).not.toBeNull();
    expect(target.querySelector('section[aria-label="Очередь сообщений"]')).toBeNull();
    expect(target.textContent).toContain("Ещё 3 в очереди");
  });
});
