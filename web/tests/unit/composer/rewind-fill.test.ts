import { describe, expect, it, vi } from "vitest";
import { ComposerModel, type ComposerDeps } from "#lib/composer/model.svelte.js";
import { bindReturned, fillComposerIfEmpty } from "#lib/composer/returned.js";
import type { DraftStore } from "#lib/drafts/store.js";
import type { Upload, UploadManager } from "#lib/uploads/manager.js";

const returned = { text: "сделай иначе", attachments: [{ id: "att-1", name: "a.log", size: 3 }] };

function composer(uploadsList: Upload[] = []) {
  const restore = vi.fn();
  const model = new ComposerModel({
    conversationId: "conv-1",
    drafts: { set: vi.fn() } as unknown as DraftStore,
    uploads: { list: () => uploadsList, restore } as unknown as UploadManager,
  } as unknown as ComposerDeps);
  return { model, restore };
}

function drafts(stored: { text: string; attachments: unknown[] } | null) {
  return {
    load: vi.fn(async () => stored),
    prepend: vi.fn(async () => undefined),
  } as unknown as DraftStore;
}

describe("поле ввода после отката", () => {
  it("пустое получает текст и вложения", async () => {
    const { model, restore } = composer();
    const stop = bindReturned("conv-1", (value) => model.takeBack(value), () => model.empty);

    expect(await fillComposerIfEmpty("conv-1", returned, drafts(null))).toBe(true);
    stop();

    expect(model.text).toBe("сделай иначе");
    expect(restore).toHaveBeenCalledWith("conv-1", returned.attachments);
  });

  it("с набранным текстом не трогается", async () => {
    const { model, restore } = composer();
    model.text = "уже пишу другое";
    const stop = bindReturned("conv-1", (value) => model.takeBack(value), () => model.empty);

    expect(await fillComposerIfEmpty("conv-1", returned, drafts(null))).toBe(false);
    stop();

    expect(model.text).toBe("уже пишу другое");
    expect(restore).not.toHaveBeenCalled();
  });

  it("с приложенным файлом не трогается", async () => {
    const { model } = composer([{ id: "u1", phase: "ready" } as Upload]);
    expect(model.empty).toBe(false);
  });

  it("одни вложения не добавляют к набранному пустую строку", () => {
    const { model } = composer();
    model.text = "набрано";
    model.takeBack({ text: "", attachments: returned.attachments });
    expect(model.text).toBe("набрано");
  });

  it("без открытого поля решает черновик", async () => {
    const empty = drafts(null);
    expect(await fillComposerIfEmpty("conv-2", returned, empty)).toBe(true);
    expect(empty.prepend).toHaveBeenCalledWith("conv-2", returned.text, returned.attachments);

    const busy = drafts({ text: "черновик", attachments: [] });
    expect(await fillComposerIfEmpty("conv-2", returned, busy)).toBe(false);
    expect(busy.prepend).not.toHaveBeenCalled();
  });
});
