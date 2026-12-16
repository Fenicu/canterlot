import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { flushSync, mount, tick, unmount } from "svelte";
import GroupManager from "#lib/screens/sessions/GroupManager.svelte";
import { ApiError } from "#lib/api/http.js";

const patch = vi.hoisted(() => vi.fn());
vi.mock("#lib/api/client.js", () => ({ patchGroup: patch }));

const closed = vi.fn();
let instance: ReturnType<typeof mount>;
let field: HTMLInputElement;

beforeEach(() => {
  HTMLDialogElement.prototype.showModal = function () { this.open = true; };
  HTMLDialogElement.prototype.close = function () { this.open = false; };
  Element.prototype.getAnimations = () => [];
  patch.mockReset().mockResolvedValue({});
  closed.mockReset();
  instance = mount(GroupManager, {
    target: document.body,
    props: {
      groups: [{ id: "a", name: "Первая", position: 0 }, { id: "b", name: "Вторая", position: 1 }],
      onclose: closed,
    },
  });
  flushSync();
  field = document.querySelector<HTMLInputElement>('[aria-label="Название Первая"]')!;
});

afterEach(async () => {
  vi.useRealTimers();
  await unmount(instance);
  document.body.replaceChildren();
});

function type(value: string) {
  field.focus();
  field.value = value;
  field.dispatchEvent(new Event("input", { bubbles: true }));
  flushSync();
}

function press(label: string) {
  const button = [...document.querySelectorAll("button")].find((item) => item.textContent?.trim() === label)!;
  button.focus();
  button.click();
  flushSync();
}

it("waits for blur, keeps the failed edit and retries the same write once", async () => {
  const pending = Promise.withResolvers<void>();
  patch.mockReturnValueOnce(pending.promise);
  type("Новая");
  press("Готово");
  await tick();
  expect(patch).toHaveBeenCalledExactlyOnceWith("a", { name: "Новая" }, expect.any(String));
  expect(closed).not.toHaveBeenCalled();
  pending.reject(new ApiError(503, "db_unavailable", "Unavailable", "hub_db", "safe_same_key", "test"));
  await vi.waitFor(() => expect(document.querySelector('[role="alert"]')?.textContent).toContain("База данных"));
  expect(document.activeElement?.textContent?.trim()).toBe("Повторить");
  expect(field.value).toBe("Новая");
  expect(document.querySelector<HTMLInputElement>('[aria-label="Название Вторая"]')?.value).toBe("Вторая");
  expect(closed).not.toHaveBeenCalled();
  const retry = Promise.withResolvers<void>();
  patch.mockReturnValueOnce(retry.promise);
  press("Повторить");
  press("Готово");
  await tick();
  expect(closed).not.toHaveBeenCalled();
  expect(patch).toHaveBeenCalledTimes(2);
  retry.resolve();
  await vi.waitFor(() => expect(closed).toHaveBeenCalledOnce());
  expect(field.value).toBe("Новая");
  expect(document.querySelector('[role="alert"]')).toBeNull();
  expect(patch.mock.calls).toEqual([["a", { name: "Новая" }, expect.any(String)], patch.mock.calls[0]]);
});

it("serializes Enter and blur without letting an old completion discard a newer edit", async () => {
  const first = Promise.withResolvers<void>();
  patch.mockReturnValueOnce(first.promise);
  type("Один");
  field.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
  press("Готово");
  type("Два");
  await tick();
  expect(patch).toHaveBeenCalledTimes(1);
  press("Готово");
  await tick();
  expect(patch).toHaveBeenCalledTimes(1);
  first.reject(new Error("Unavailable"));
  await vi.waitFor(() => expect(closed).toHaveBeenCalledOnce());
  expect(field.value).toBe("Два");
  expect(patch.mock.calls.map(([id, body]) => [id, body])).toEqual([
    ["a", { name: "Один" }], ["a", { name: "Два" }],
  ]);
  expect(document.querySelector('[role="alert"]')).toBeNull();
});

it("does not close over an edit started while Done is pending", async () => {
  const first = Promise.withResolvers<void>();
  patch.mockReturnValueOnce(first.promise);
  type("Новая");
  press("Готово");
  field = document.querySelector<HTMLInputElement>('[aria-label="Название Вторая"]')!;
  type("Другая");
  vi.useFakeTimers();
  first.resolve();
  await vi.advanceTimersByTimeAsync(0);
  expect(closed).not.toHaveBeenCalled();
  expect(field.value).toBe("Другая");
  expect(patch).toHaveBeenCalledTimes(1);
  press("Готово");
  await vi.advanceTimersByTimeAsync(0);
  expect(patch).toHaveBeenCalledTimes(2);
  expect(patch).toHaveBeenLastCalledWith("b", { name: "Другая" }, expect.any(String));
  expect(closed).toHaveBeenCalledOnce();
});

it("does not close a second time after explicit dismissal during a pending write", async () => {
  const pending = Promise.withResolvers<void>();
  patch.mockReturnValueOnce(pending.promise);
  type("Три");
  press("Готово");
  await tick();
  document.querySelector("dialog")!.dispatchEvent(new Event("cancel", { cancelable: true }));
  expect(closed).toHaveBeenCalledOnce();
  vi.useFakeTimers();
  pending.resolve();
  await vi.advanceTimersByTimeAsync(0);
  expect(document.querySelector("dialog")!.open).toBe(false);
  expect(closed).toHaveBeenCalledOnce();
  expect(patch).toHaveBeenCalledTimes(1);
});
