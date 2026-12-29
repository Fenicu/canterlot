import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, tick, unmount } from "svelte";
import RewindRow from "#lib/timeline/RewindRow.svelte";
import UserBubble from "#lib/timeline/UserBubble.svelte";
import { bindReturned } from "#lib/composer/returned.js";
import { RewindsModel, type RewindState } from "#lib/stores/rewinds.svelte.js";
import { freshInput, type InputView } from "#lib/stores/inputs.js";
import type { ChatStore } from "#lib/stores/chat.svelte.js";

const CONV = "00000000-0000-4000-8000-0000000000bb";
const INPUT = "00000000-0000-4000-8000-0000000000b1";
const REWIND = "00000000-0000-4000-8000-0000000000d1";
const FOREIGN = { attachment_id: "00000000-0000-4000-8000-0000000000f2", name: "source.log", mime: "text/plain", size: 1, sha256: "x", image: false, owned: false };

const mocks = vi.hoisted(() => ({ getRewind: vi.fn(), undoRewind: vi.fn(async () => ({ data: {} })) }));
vi.mock("#lib/api/client.js", () => ({ getRewind: mocks.getRewind, undoRewind: mocks.undoRewind }));
vi.mock("$app/paths", () => ({ resolve: (path: string) => path }));
vi.mock("#lib/ui/Sheet.svelte", () => ({ default: () => undefined }));
vi.mock("#lib/app/runtime.js", () => ({
  getRuntime: () => ({ journal: { ops: new Map(), retryNow() {} }, drafts: {} }),
}));

let instance: ReturnType<typeof mount> | undefined;
let unbind: (() => void) | undefined;
const take = vi.fn();

async function settle(): Promise<void> {
  for (let i = 0; i < 8; i++) {
    await Promise.resolve();
    await tick();
  }
  flushSync();
}

function words(): InputView {
  const input = freshInput("k1", "Исправь порядок\nв очереди", 0);
  input.id = INPUT;
  input.state = "accepted";
  input.feedSeq = "12";
  input.placement = "feed";
  return input;
}

function rewind(state: RewindState, rewoundBy: string | null = null) {
  const model = new RewindsModel().ingest(
    { id: REWIND, input_id: INPUT, from_seq: "12", state, excerpt_bytes: 2048, truncated: true, restore_text_bytes: 30, restore_attachments: [FOREIGN] },
    "20",
    0,
    rewoundBy,
  );
  return model;
}

async function row(state: RewindState, options: { inputs?: InputView[]; readonly?: boolean; open?: boolean } = {}): Promise<HTMLElement> {
  const target = document.createElement("div");
  document.body.appendChild(target);
  const inputs = new Map((options.inputs ?? [words()]).map((input) => [input.key, input]));
  instance = mount(RewindRow, {
    target,
    props: { rewind: rewind(state), chat: { id: CONV, inputs } as unknown as ChatStore, readonly: options.readonly ?? false, open: options.open ?? false },
  });
  await settle();
  return target;
}

const button = (target: HTMLElement, text: string) =>
  [...target.querySelectorAll("button")].find((item) => item.textContent?.trim() === text);

beforeEach(() => {
  mocks.getRewind.mockResolvedValue({
    data: { excerpt: "**Владелец:**\nпервый вопрос", restore_text: "Исправь порядок\nв очереди", restore_attachments: [FOREIGN] },
  });
  unbind = bindReturned(CONV, take);
  vi.stubGlobal("matchMedia", (query: string) => ({ matches: query.includes("reduce"), media: query, addEventListener() {}, removeEventListener() {} }));
});

afterEach(() => {
  unbind?.();
  vi.unstubAllGlobals();
  if (instance) void unmount(instance);
  instance = undefined;
  document.body.textContent = "";
  mocks.getRewind.mockReset();
  mocks.undoRewind.mockClear();
  take.mockClear();
});

describe("строка отката", () => {
  it("называет сообщение и пересланные файлы; пока pending, даёт вернуть", async () => {
    const target = await row("pending");
    expect(target.textContent).toContain("Откат к сообщению «Исправь порядок в очереди»");
    expect(target.textContent).toContain("Из другой сессии, не приложатся: source.log");
    expect(mocks.getRewind).not.toHaveBeenCalled();
    button(target, "Вернуть")!.click();
    await settle();
    expect(mocks.undoRewind).toHaveBeenCalledWith(CONV, REWIND, expect.any(String));
  });

  it("после отправки истории вернуть нельзя", async () => {
    for (const state of ["dispatched", "seeded"] as const) {
      const target = await row(state);
      expect(target.textContent).toContain("Откат вступил в силу");
      expect(button(target, "Вернуть")).toBeUndefined();
      expect(button(target, "Вставить текст сообщения")).toBeDefined();
      void unmount(instance!);
      instance = undefined;
      target.remove();
    }
  });

  it("«Вставить текст сообщения» кладёт текст в поле ввода", async () => {
    const target = await row("undone");
    expect(target.textContent).toContain("Откат отменён");
    button(target, "Вставить текст сообщения")!.click();
    await settle();
    expect(take).toHaveBeenCalledWith({ text: "Исправь порядок\nв очереди", attachments: [] });
  });

  it("раскрытая история показывает то, что получил агент, и её размер", async () => {
    const target = await row("seeded", { open: true });
    expect(target.textContent).toContain("История для агента · 2");
    expect(target.textContent).toContain("начало опущено");
    expect(target.textContent).toContain("первый вопрос");
  });

  it("без загруженного сообщения берёт его текст у отката", async () => {
    const target = await row("seeded", { inputs: [] });
    expect(mocks.getRewind).toHaveBeenCalledWith(CONV, REWIND);
    expect(target.textContent).toContain("Откат к сообщению «Исправь порядок в очереди»");
  });

  it("внутри свёрнутого откаченного действий нет", async () => {
    const target = await row("pending", { readonly: true });
    expect(button(target, "Вернуть")).toBeUndefined();
    expect(button(target, "Вставить текст сообщения")).toBeUndefined();
  });
});

describe("пузырь владельца и откат", () => {
  async function bubble(input: InputView, onRewind?: (id: string) => void): Promise<HTMLElement> {
    const target = document.createElement("div");
    document.body.appendChild(target);
    instance = mount(UserBubble, {
      target,
      props: { input, chat: { id: CONV, activity: null, queue: { run_slot: "free" } } as unknown as ChatStore, onRewind, onBranch: () => undefined },
    });
    await settle();
    return target;
  }
  const labelled = (target: HTMLElement, label: string) => target.querySelector<HTMLButtonElement>(`button[aria-label="${label}"]`);

  it("пункт меню стоит рядом с веткой и зовёт действие с номером сообщения", async () => {
    const onRewind = vi.fn();
    const target = await bubble(words(), onRewind);
    expect(labelled(target, "Откатить сюда")).toBeNull();
    const opener = labelled(target, "Действия с сообщением")!;
    opener.click();
    await settle();
    const items = [...target.querySelectorAll<HTMLButtonElement>('[role="menuitem"]')];
    expect(items.slice(0, 2).map(item => item.textContent?.trim())).toEqual(["Откатить сюда", "Ветка отсюда"]);
    expect(document.activeElement).toBe(items[0]);
    items[0]!.click();
    expect(onRewind).toHaveBeenCalledWith(INPUT);
    expect(document.activeElement).toBe(opener);
  });

  it("откаченное сообщение только для чтения", async () => {
    const input = words();
    input.rewoundBy = REWIND;
    const target = await bubble(input, vi.fn());
    expect(labelled(target, "Откатить сюда")).toBeNull();
    expect(labelled(target, "Ветка отсюда")).toBeNull();
    expect(target.querySelectorAll("button")).toHaveLength(0);
  });
});
