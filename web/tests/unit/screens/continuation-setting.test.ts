import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";

const api = vi.hoisted(() => ({
  getContinuationSettings: vi.fn(),
  putContinuationSettings: vi.fn(),
}));
vi.mock("#lib/api/client.js", () => api);
const getContinuationSettings = api.getContinuationSettings;
const putContinuationSettings = api.putContinuationSettings;

import ContinuationSetting from "#lib/screens/settings/ContinuationSetting.svelte";

describe("settings/ContinuationSetting", () => {
  let instance: ReturnType<typeof mount> | undefined;

  afterEach(() => {
    if (instance) void unmount(instance);
    instance = undefined;
    document.body.textContent = "";
    vi.clearAllMocks();
  });

  it("loads_on_and_saves_the_off_choice", async () => {
    getContinuationSettings.mockResolvedValue({ data: { enabled: true } });
    putContinuationSettings.mockResolvedValue({ data: { enabled: false } });
    const target = document.createElement("div");
    document.body.appendChild(target);
    instance = mount(ContinuationSetting, { target });
    flushSync();
    await vi.waitFor(() => expect(target.querySelector('input[value="on"]')).not.toBeNull());

    target.querySelector<HTMLInputElement>('input[value="off"]')!.click();
    flushSync();
    await vi.waitFor(() => expect(putContinuationSettings).toHaveBeenCalledOnce());
    expect(putContinuationSettings.mock.calls[0]![0]).toEqual({ enabled: false });
    expect(typeof putContinuationSettings.mock.calls[0]![1]).toBe("string");
    await vi.waitFor(() =>
      expect(target.querySelector<HTMLInputElement>('input[value="off"]')!.checked).toBe(true),
    );
  });

  it("names_what_cancels_the_pending_continuation", async () => {
    getContinuationSettings.mockResolvedValue({ data: { enabled: true } });
    const target = document.createElement("div");
    document.body.appendChild(target);
    instance = mount(ContinuationSetting, { target });
    flushSync();
    await vi.waitFor(() => expect(target.textContent).toContain("через 1, 3 и 10 минут"));
    expect(target.textContent).toContain("Любое сообщение, прерывание или остановка отменяют ожидание");
  });
});
