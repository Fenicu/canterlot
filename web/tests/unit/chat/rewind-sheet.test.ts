import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, tick, unmount } from "svelte";
import RewindSheet from "#lib/screens/chat/RewindSheet.svelte";
import { bindReturned } from "#lib/composer/returned.js";
import { ApiError } from "#lib/api/http.js";

const CONV = "00000000-0000-4000-8000-0000000000a1";
const INPUT = "00000000-0000-4000-8000-0000000000a2";
const OWN = "00000000-0000-4000-8000-0000000000f1";
const FOREIGN = "00000000-0000-4000-8000-0000000000f2";

const file = (id: string, name: string, owned: boolean) => ({
  attachment_id: id,
  name,
  mime: "text/plain",
  size: 12,
  sha256: "x",
  image: false,
  owned,
});

const preview = {
  cut_input_id: INPUT,
  snapped: false,
  restore_text: "Исправь порядок",
  restore_attachments: [file(OWN, "queue.log", true), file(FOREIGN, "source.log", false)],
  hidden_items: 5,
  git: { commits: [{ sha: "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678", subject: "Починить очередь" }], files_count: 3, partial: true },
  excerpt_bytes: 40,
  truncated: false,
  head_seq: "70",
  available: true,
  unavailable_reason: null,
};

const mocks = vi.hoisted(() => ({
  rewindPreview: vi.fn(),
  createRewind: vi.fn(),
}));

vi.mock("#lib/ui/Sheet.svelte", async () => ({ default: (await import("./support/SheetStub.svelte")).default }));
vi.mock("#lib/api/client.js", () => ({
  rewindPreview: mocks.rewindPreview,
  createRewind: mocks.createRewind,
}));
vi.mock("#lib/app/browser.js", () => ({ browserRuntime: async () => ({ drafts: {} }) }));

let instance: ReturnType<typeof mount> | undefined;
let unbind: (() => void) | undefined;
const onclose = vi.fn();
const take = vi.fn();
let empty = true;

async function settle(): Promise<void> {
  for (let i = 0; i < 8; i++) {
    await Promise.resolve();
    await tick();
  }
  flushSync();
}

async function open(): Promise<HTMLElement> {
  const target = document.createElement("div");
  document.body.appendChild(target);
  instance = mount(RewindSheet, { target, props: { conversationId: CONV, inputId: INPUT, onclose } });
  await settle();
  return target;
}

const button = (target: HTMLElement, text: string) =>
  [...target.querySelectorAll("button")].find((item) => item.textContent?.trim() === text);

beforeEach(() => {
  empty = true;
  mocks.rewindPreview.mockResolvedValue({ data: preview });
  mocks.createRewind.mockResolvedValue({
    data: { restore_text: preview.restore_text, restore_attachments: preview.restore_attachments },
  });
  unbind = bindReturned(CONV, take, () => empty);
});

afterEach(() => {
  unbind?.();
  if (instance) void unmount(instance);
  instance = undefined;
  document.body.textContent = "";
  mocks.rewindPreview.mockReset();
  mocks.createRewind.mockReset();
  onclose.mockClear();
  take.mockClear();
});

describe("лист «Откатить сюда»", () => {
  it("называет, что скроется, что останется и что вернётся в поле ввода", async () => {
    const text = (await open()).textContent!;
    expect(mocks.rewindPreview).toHaveBeenCalledWith(CONV, INPUT);
    expect(text).toContain("Скроется 5 сообщений и ответов");
    expect(text).toContain("Git: 1 коммит · 3 файла · частично");
    expect(text).toContain("a1b2c3d Починить очередь");
    expect(text).toContain("Изменения в файлах и коммиты после этого сообщения останутся");
    expect(text).toContain("Запущенные сессии, задания и пуши тоже не отменяются");
    expect(text).toContain("Исправь порядок");
    expect(text).toContain("Из другой сессии, не приложатся: source.log");
  });

  it("«Откатить» шлёт сообщение с головой ленты и заполняет пустое поле только своими файлами", async () => {
    const target = await open();
    button(target, "Откатить")!.click();
    await settle();
    expect(mocks.createRewind).toHaveBeenCalledWith(CONV, { input_id: INPUT, expected_head_seq: "70" }, expect.any(String));
    expect(take).toHaveBeenCalledWith({ text: "Исправь порядок", attachments: [{ id: OWN, name: "queue.log", size: 12 }] });
    expect(onclose).toHaveBeenCalled();
  });

  it("занятое поле не трогает", async () => {
    empty = false;
    const target = await open();
    button(target, "Откатить")!.click();
    await settle();
    expect(take).not.toHaveBeenCalled();
    expect(onclose).toHaveBeenCalled();
  });

  it("причину недоступности называет словами и кнопки не даёт", async () => {
    mocks.rewindPreview.mockResolvedValue({ data: { ...preview, available: false, unavailable_reason: "turn_running" } });
    const target = await open();
    expect(target.textContent).toContain("Идёт ход: откатить можно между ходами");
    expect(button(target, "Откатить")).toBeUndefined();
  });

  it("после rewind_stale перечитывает сведения и остаётся открытым", async () => {
    mocks.createRewind.mockRejectedValueOnce(
      new ApiError(409, "invalid_state", "x", "browser", "never", "c", { reason: "rewind_stale" }),
    );
    const target = await open();
    mocks.rewindPreview.mockResolvedValue({ data: { ...preview, head_seq: "71", hidden_items: 6 } });
    button(target, "Откатить")!.click();
    await settle();
    expect(target.textContent).toContain("Скроется 6 сообщений и ответов");
    expect(target.textContent).toContain("Лента изменилась");
    expect(onclose).not.toHaveBeenCalled();
    button(target, "Откатить")!.click();
    await settle();
    expect(mocks.createRewind).toHaveBeenLastCalledWith(CONV, { input_id: INPUT, expected_head_seq: "71" }, expect.any(String));
  });
});
