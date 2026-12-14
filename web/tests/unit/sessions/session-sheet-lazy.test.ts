import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import SessionSheet from "#lib/screens/sessions/SessionSheet.svelte";
import type { ListRow } from "#lib/stores/list.svelte.js";

const api = vi.hoisted(() => ({
  getConversation: vi.fn(async () => ({ data: { crunch: { enabled: false } } })),
  setCrunch: vi.fn(async () => ({ data: {} })),
  patchConversation: vi.fn(async () => ({ data: {} })),
  patchSettings: vi.fn(async () => ({ data: {} })),
  setConversationGroups: vi.fn(async () => ({ data: { group_ids: [] } })),
  deleteConversation: vi.fn(async () => undefined),
  pinConversationInGroup: vi.fn(async () => ({ data: {} })),
  unpinConversationInGroup: vi.fn(async () => ({ data: {} })),
  setSnooze: vi.fn(async () => ({ data: {} })),
  clearSnooze: vi.fn(async () => ({ data: {} })),
  setNotificationsMuted: vi.fn(async () => ({ data: {} })),
  stop: vi.fn(async () => ({ data: { status: "stopping" } })),
}));
const loadLazy = vi.hoisted(() => vi.fn());

vi.mock("#lib/api/client.js", () => api);
vi.mock("#lib/pwa/lazy.js", () => ({ loadLazy }));

const row = {
  id: "conv-lazy",
  title: "Сессия",
  pinned: false,
  color: null,
  groups: [],
  group_pins: [],
  harness: { id: "opencode", title: "OpenCode", provider: "opencode" },
  model: "opus",
  effort: "medium",
  permission_mode: "owner",
  crunch: { enabled: false },
  notifications_muted: false,
  queue: { queued: 0, pause_reasons: [], hold_reasons: [] },
  machine: { id: "machine-1", name: "workstation" },
} as unknown as ListRow;

describe("sessions/SessionSheet: ленивый выбор модели", () => {
  let instance: ReturnType<typeof mount> | undefined;

  beforeEach(() => {
    loadLazy.mockClear();
  });

  afterEach(async () => {
    if (instance) await unmount(instance);
    instance = undefined;
    document.body.textContent = "";
    vi.clearAllMocks();
  });

  it("не грузит модель при открытии корня и переходе в группы, а грузит при входе в настройки", async () => {
    const target = document.createElement("div");
    document.body.appendChild(target);
    instance = mount(SessionSheet, {
      target,
      props: { item: row, groups: [], touch: false, onclose: () => undefined },
    });
    flushSync();
    expect(loadLazy).not.toHaveBeenCalled();

    target.querySelector<HTMLButtonElement>('[data-root-action="groups"]')!.click();
    flushSync();
    expect(loadLazy).not.toHaveBeenCalled();

    const back = [...target.querySelectorAll("button")].find((button) => button.getAttribute("aria-label") === "Назад")!;
    back.click();
    flushSync();
    expect(loadLazy).not.toHaveBeenCalled();

    target.querySelector<HTMLButtonElement>('[data-root-action="settings"]')!.click();
    flushSync();
    await vi.waitFor(() => expect(loadLazy).toHaveBeenCalledTimes(1));
    expect(loadLazy.mock.calls[0]![0]).toBeTypeOf("function");
  });
});
