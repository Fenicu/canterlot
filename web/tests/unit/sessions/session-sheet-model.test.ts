import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import { patchSettings } from "#lib/api/client.js";
import SessionSheet from "#lib/screens/sessions/SessionSheet.svelte";
import type { ListRow } from "#lib/stores/list.svelte.js";
import type { MachineRecord } from "#lib/stores/machines.svelte.js";

vi.mock("#lib/api/client.js", () => ({
  getConversation: vi.fn(async () => ({ data: { crunch: { enabled: false } } })),
  setCrunch: vi.fn(),
  patchConversation: vi.fn(),
  patchSettings: vi.fn(async () => ({ data: {} })),
  setConversationGroups: vi.fn(),
  deleteConversation: vi.fn(),
  pinConversationInGroup: vi.fn(),
  unpinConversationInGroup: vi.fn(),
  setSnooze: vi.fn(),
  clearSnooze: vi.fn(),
  setNotificationsMuted: vi.fn(),
  stop: vi.fn(),
}));

const row = {
  id: "conv-1",
  title: "Сессия",
  pinned: false,
  color: null,
  groups: [],
  harness: { id: "opencode", title: "OpenCode", provider: "opencode" },
  model: "openrouter/acme/m0",
  effort: "default",
  permission_mode: "owner",
  crunch: { enabled: false },
  notifications_muted: false,
} as unknown as ListRow;

const machine = {
  harnesses: [
    {
      id: "opencode",
      title: "OpenCode",
      provider: "opencode",
      permission_modes: ["owner"],
      models: Array.from({ length: 13 }, (_, n) => ({ id: `openrouter/acme/m${n}`, title: `Acme ${n}`, efforts: ["default"] })),
    },
  ],
} as unknown as MachineRecord;

describe("sessions/SessionSheet: длинный каталог моделей", () => {
  let instance: ReturnType<typeof mount> | undefined;

  beforeEach(() => {
    // В jsdom у <dialog> нет модального режима и анимаций: хватает признака `open`.
    HTMLDialogElement.prototype.showModal = function () { this.setAttribute("open", ""); };
    HTMLDialogElement.prototype.close = function () { this.removeAttribute("open"); };
    Element.prototype.getAnimations = () => [];
    localStorage.clear();
  });

  afterEach(async () => {
    if (instance) await unmount(instance);
    instance = undefined;
    document.body.textContent = "";
    vi.clearAllMocks();
  });

  it("выбирает модель в листе с поиском и сразу сохраняет", async () => {
    const target = document.createElement("div");
    document.body.appendChild(target);
    instance = mount(SessionSheet, { target, props: { item: row, groups: [], machine, touch: false, onclose: () => undefined } });
    flushSync();
    // В корне списка модель ещё не нужна: грузим её только входом в настройки сессии.
    expect(target.querySelector('button[aria-label^="Модель"]')).toBeNull();
    const settings = [...target.querySelectorAll<HTMLButtonElement>("button")].find(
      (button) => button.getAttribute("aria-label") === "Настройки сессии" || button.textContent?.includes("Настройки сессии"),
    );
    expect(settings).not.toBeUndefined();
    settings!.click();
    flushSync();
    // Модельный выбор грузится куском вместе с подстраницей настроек: ждём, пока кнопка появится.
    const trigger = await vi.waitFor(() => {
      const found = target.querySelector<HTMLButtonElement>('button[aria-label="Модель: Acme 0"]');
      expect(found).not.toBeNull();
      return found!;
    });
    trigger.click();
    flushSync();
    // Лист длинного списка грузится куском: ждём, пока строка модели появится.
    const option = await vi.waitFor(() => {
      const row = document.querySelector<HTMLButtonElement>('button[data-model="openrouter/acme/m7"]');
      expect(row).not.toBeNull();
      return row!;
    });
    option.click();
    flushSync();
    await vi.waitFor(() => expect(patchSettings).toHaveBeenCalledTimes(1));
    expect(vi.mocked(patchSettings).mock.calls[0]!.slice(0, 2)).toEqual(["conv-1", { model: "openrouter/acme/m7" }]);
  });
});
