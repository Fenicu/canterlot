import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import { ApiError } from "#lib/api/http.js";
import SessionSheet from "#lib/screens/sessions/SessionSheet.svelte";
import type { ListRow } from "#lib/stores/list.svelte.js";
import type { MachineRecord } from "#lib/stores/machines.svelte.js";
import { followHistory } from "../stubs/app-navigation.js";

const api = vi.hoisted(() => ({
  getConversation: vi.fn(),
  setCrunch: vi.fn(),
  patchConversation: vi.fn(),
  patchSettings: vi.fn(),
  setConversationGroups: vi.fn(),
  deleteConversation: vi.fn(),
  pinConversationInGroup: vi.fn(),
  unpinConversationInGroup: vi.fn(),
  setSnooze: vi.fn(),
  clearSnooze: vi.fn(),
  setNotificationsMuted: vi.fn(),
  stop: vi.fn(),
}));

vi.mock("#lib/api/client.js", () => api);

let counter = 0;

function makeRow(overrides: Partial<ListRow> = {}): ListRow {
  counter += 1;
  return {
    id: `conv-${counter}`,
    title: "Сессия",
    pinned: false,
    color: null,
    groups: [],
    group_pins: [],
    parent_id: null,
    archived: false,
    accepted: false,
    machine: { id: "machine-1", name: "workstation" },
    harness: { id: "claude", title: "Claude", provider: "anthropic" },
    model: "opus",
    effort: "medium",
    permission_mode: "owner",
    crunch: { enabled: false },
    notifications_muted: false,
    queue: { queued: 0, pause_reasons: [], hold_reasons: [] },
    ...overrides,
  } as unknown as ListRow;
}

function text(node: Element | null): string {
  return (node?.textContent ?? "").replace(/\s+/g, " ").trim();
}

function findButton(root: ParentNode, name: string | RegExp): HTMLButtonElement {
  const match = [...root.querySelectorAll<HTMLButtonElement>("button")].find((button) => {
    const label = button.getAttribute("aria-label") || text(button);
    return typeof name === "string" ? label === name || text(button) === name : name.test(label);
  });
  if (!match) throw new Error(`Кнопка не найдена: ${String(name)}`);
  return match;
}

function findSwitch(root: ParentNode, label: string): HTMLInputElement {
  const wrapper = [...root.querySelectorAll("label")].find((item) => text(item).includes(label));
  const input = wrapper?.querySelector<HTMLInputElement>('input[role="switch"]');
  if (!input) throw new Error(`Переключатель не найден: ${label}`);
  return input;
}

function openDetail(root: ParentNode, action: string) {
  const trigger = root.querySelector<HTMLButtonElement>(`[data-root-action="${action}"]`);
  if (!trigger) throw new Error(`Строка меню не найдена: ${action}`);
  trigger.click();
  flushSync();
  return trigger;
}

describe("sessions/SessionSheet: компактный список действий и подстраницы", () => {
  let instance: ReturnType<typeof mount> | undefined;
  let unfollow: (() => void) | undefined;

  beforeEach(() => {
    unfollow = followHistory();
    HTMLDialogElement.prototype.showModal = function () {
      this.setAttribute("open", "");
    };
    HTMLDialogElement.prototype.close = function () {
      this.removeAttribute("open");
    };
    Element.prototype.getAnimations = () => [];
    localStorage.clear();
    api.getConversation.mockResolvedValue({
      data: { crunch: { enabled: false, resume_text: "мой текст" }, execution: null, activity: { state: "idle" } },
    });
    api.setCrunch.mockResolvedValue({ data: {} });
    api.patchConversation.mockResolvedValue({ data: {} });
    api.patchSettings.mockResolvedValue({ data: {} });
    api.setConversationGroups.mockResolvedValue({ data: { group_ids: [] } });
    api.deleteConversation.mockResolvedValue(undefined);
    api.pinConversationInGroup.mockResolvedValue({ data: {} });
    api.unpinConversationInGroup.mockResolvedValue({ data: {} });
    api.setSnooze.mockResolvedValue({ data: {} });
    api.clearSnooze.mockResolvedValue({ data: {} });
    api.setNotificationsMuted.mockResolvedValue({ data: {} });
    api.stop.mockResolvedValue({ data: { status: "stopping" } });
  });

  afterEach(async () => {
    if (instance) await unmount(instance);
    instance = undefined;
    unfollow?.();
    unfollow = undefined;
    document.body.textContent = "";
    vi.clearAllMocks();
  });

  function mountSheet(extra: Record<string, unknown> = {}) {
    const target = document.createElement("div");
    document.body.appendChild(target);
    const onclose = vi.fn();
    const ongroups = vi.fn();
    const ontrashed = vi.fn();
    const props = {
      item: makeRow(),
      groups: [],
      machine: null,
      touch: false,
      onclose,
      ongroups,
      ontrashed,
      ...extra,
    };
    instance = mount(SessionSheet, { target, props });
    flushSync();
    return { target, onclose, ongroups, ontrashed, props };
  }

  it("показывает один компактный список действий, а форма и сохранение ждут первого нажатия", () => {
    const row = makeRow({
      title: "Панель проекта",
      color: "blue",
      groups: ["g1"],
      notifications_muted: true,
    });
    const { target } = mountSheet({
      item: row,
      groups: [{ id: "g1", name: "Работа" }],
    });
    const dialog = target.querySelector('[role="dialog"]')!;
    expect(dialog).not.toBeNull();
    expect(text(dialog.querySelector("h3"))).toBe("Панель проекта");
    expect(dialog.querySelector("[data-color-dot]")?.getAttribute("data-color")).toBe("blue");
    expect(findButton(dialog, "Переименовать")).toBeTruthy();

    const order = ["pin", "snooze", "notifications", "groups", "color", "settings"]
      .map((key) => dialog.querySelector(`[data-row="${key}"]`))
      .filter(Boolean);
    expect(order).toHaveLength(6);
    for (let i = 1; i < order.length; i += 1) {
      expect(order[i - 1]!.compareDocumentPosition(order[i]!) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    }
    expect(text(dialog.querySelector('[data-row="snooze"]'))).toContain("Отложить");
    expect(findSwitch(dialog, "Закрепить").checked).toBe(false);
    expect(findSwitch(dialog, "Уведомления").checked).toBe(false);
    expect(text(dialog.querySelector('[data-row="groups"]'))).toContain("Работа");
    expect(dialog.querySelector('[data-root-action="color"]')).not.toBeNull();
    expect(text(dialog.querySelector('[data-root-action="settings"]'))).toContain("Настройки сессии");

    // В корне нет старой раскрытой формы, настроек и палитры.
    expect(dialog.querySelector('input[aria-label="Название"]')).toBeNull();
    expect(dialog.querySelector("#sheet-effort")).toBeNull();
    expect(dialog.querySelector("#sheet-permission")).toBeNull();
    expect(dialog.querySelector('[role="radiogroup"][aria-label="Цвет"]')).toBeNull();
    expect(dialog.querySelectorAll('input[role="switch"]')).toHaveLength(2);

    // Архив нейтральный, корзина — последняя и красная.
    const archive = findButton(dialog, "В архив");
    const trash = findButton(dialog, "Переместить в корзину");
    expect(archive.compareDocumentPosition(trash) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(trash.className).toContain("remove");

    expect(api.patchConversation).not.toHaveBeenCalled();
    expect(api.patchSettings).not.toHaveBeenCalled();
    expect(api.setConversationGroups).not.toHaveBeenCalled();
    expect(api.setCrunch).not.toHaveBeenCalled();
    expect(api.setNotificationsMuted).not.toHaveBeenCalled();
    expect(api.setSnooze).not.toHaveBeenCalled();
  });

  it("правит название только по карандашу: Enter и blur сохраняют один раз, пустое имя не уходит", async () => {
    const row = makeRow({ title: "Старое имя" });
    const { target } = mountSheet({ item: row });
    const pencil = findButton(target, "Переименовать");
    pencil.click();
    flushSync();
    let input = target.querySelector<HTMLInputElement>('input[aria-label="Название"]')!;
    expect(input).not.toBeNull();
    await vi.waitFor(() => expect(document.activeElement).toBe(input));

    // Пустое имя возвращает сохранённое и не отправляет запрос.
    input.value = "   ";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    input.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
    flushSync();
    expect(target.querySelector('input[aria-label="Название"]')).toBeNull();
    expect(text(target.querySelector("h3"))).toBe("Старое имя");
    await Promise.resolve();
    expect(api.patchConversation).not.toHaveBeenCalled();

    // Enter сохраняет один раз, последующий blur не повторяет запрос.
    findButton(target, "Переименовать").click();
    flushSync();
    input = target.querySelector<HTMLInputElement>('input[aria-label="Название"]')!;
    input.value = "  Новое имя  ";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    flushSync();
    input.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
    input.dispatchEvent(new FocusEvent("blur", { bubbles: true }));
    flushSync();
    await vi.waitFor(() => expect(api.patchConversation).toHaveBeenCalledTimes(1));
    expect(api.patchConversation.mock.calls[0]!.slice(0, 2)).toEqual([row.id, { title: "Новое имя" }]);
    expect(text(target.querySelector("h3"))).toBe("Новое имя");

    // Отдельный blur тоже сохраняет ровно один раз.
    findButton(target, "Переименовать").click();
    flushSync();
    input = target.querySelector<HTMLInputElement>('input[aria-label="Название"]')!;
    input.value = "Третье имя";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    flushSync();
    input.dispatchEvent(new FocusEvent("blur", { bubbles: true }));
    flushSync();
    await vi.waitFor(() => expect(api.patchConversation).toHaveBeenCalledTimes(2));
    expect(api.patchConversation.mock.calls[1]!.slice(0, 2)).toEqual([row.id, { title: "Третье имя" }]);
  });


  it("отменяет правку названия по Escape внутри меню и возвращает фокус на карандаш без сохранения", async () => {
    const row = makeRow({ title: "Прежнее имя" });
    const { target, onclose } = mountSheet({ item: row });
    findButton(target, "Переименовать").click();
    flushSync();
    const input = target.querySelector<HTMLInputElement>('input[aria-label="Название"]')!;
    await vi.waitFor(() => expect(document.activeElement).toBe(input));
    input.value = "Не сохранять";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    flushSync();
    input.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    flushSync();
    const pencil = findButton(target, "Переименовать");
    await vi.waitFor(() => expect(document.activeElement).toBe(pencil));
    expect(target.querySelector('[role="dialog"]')!.contains(document.activeElement)).toBe(true);
    expect(text(target.querySelector("h3"))).toBe("Прежнее имя");
    expect(api.patchConversation).not.toHaveBeenCalled();
    expect(onclose).not.toHaveBeenCalled();

    // Следующий Escape уже закрывает корень.
    pencil.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    flushSync();
    expect(onclose).toHaveBeenCalledTimes(1);
    expect(api.patchConversation).not.toHaveBeenCalled();
  });

  it("возвращает прежнее название и показывает ошибку, если переименование не сохранилось", async () => {
    const row = makeRow({ title: "Прежнее" });
    api.patchConversation.mockRejectedValueOnce(new Error("Отказ переименования"));
    const { target } = mountSheet({ item: row });
    findButton(target, "Переименовать").click();
    flushSync();
    const input = target.querySelector<HTMLInputElement>('input[aria-label="Название"]')!;
    input.value = "Новое";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    flushSync();
    input.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
    flushSync();
    await vi.waitFor(() => expect(text(target.querySelector('[role="alert"]'))).toBe("Отказ переименования"));
    expect(text(target.querySelector("h3"))).toBe("Прежнее");
  });

  it("открывает подстраницы в том же окне, возвращает фокус к строке и не пишет при переходах", async () => {
    const row = makeRow({ title: "Проект", groups: ["g1"] });
    const { target, onclose } = mountSheet({
      item: row,
      groups: [{ id: "g1", name: "Работа" }],
    });
    const dialog = target.querySelector('[role="dialog"]')!;
    const trigger = openDetail(dialog, "groups");
    expect(text(dialog.querySelector("h3"))).toBe("Группы");
    expect(dialog.querySelectorAll('[role="dialog"]')).toHaveLength(0);
    expect(text(dialog)).not.toContain("Закрепить");
    await vi.waitFor(() => expect(document.activeElement).toBe(findButton(dialog, "Назад")));

    findButton(dialog, "Назад").click();
    flushSync();
    await vi.waitFor(() => expect(document.activeElement).toBe(dialog.querySelector('[data-root-action="groups"]')));
    expect(document.activeElement).not.toBe(trigger);
    expect(target.querySelectorAll('[role="dialog"]')).toHaveLength(1);

    // Escape на подстранице возвращает в корень и не закрывает окно.
    const colorTrigger = openDetail(dialog, "color");
    await vi.waitFor(() => expect(text(dialog.querySelector("h3"))).toBe("Цвет"));
    (document.activeElement ?? document.body).dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    flushSync();
    await vi.waitFor(() => expect(document.activeElement).toBe(dialog.querySelector('[data-root-action="color"]')));
    expect(onclose).not.toHaveBeenCalled();
    expect(colorTrigger.isConnected).toBe(false);

    // Escape в корне по-прежнему закрывает окно.
    (document.activeElement ?? document.body).dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    flushSync();
    expect(onclose).toHaveBeenCalledTimes(1);

    expect(api.patchConversation).not.toHaveBeenCalled();
    expect(api.patchSettings).not.toHaveBeenCalled();
    expect(api.setConversationGroups).not.toHaveBeenCalled();
    expect(api.setCrunch).not.toHaveBeenCalled();
  });

  it("закрепляет глобально и в группе, откатывает отказ", async () => {
    const row = makeRow({ pinned: false });
    const first = mountSheet({ item: row });
    const pin = findSwitch(first.target, "Закрепить");
    pin.click();
    flushSync();
    await vi.waitFor(() => expect(api.patchConversation).toHaveBeenCalledTimes(1));
    expect(api.patchConversation.mock.calls[0]!.slice(0, 2)).toEqual([row.id, { pinned: true }]);
    expect(pin.checked).toBe(true);

    api.patchConversation.mockRejectedValueOnce(new Error("Отказ закрепления"));
    pin.click();
    flushSync();
    await vi.waitFor(() => expect(text(first.target.querySelector('[role="alert"]'))).toBe("Отказ закрепления"));
    expect(pin.checked).toBe(true);
    expect(api.patchSettings).not.toHaveBeenCalled();

    await unmount(instance!);
    instance = undefined;
    first.target.remove();
    api.patchConversation.mockClear();

    const grouped = makeRow({
      groups: ["g1"],
      group_pins: [],
    });
    const second = mountSheet({
      item: grouped,
      group: { id: "g1", name: "Работа" },
    });
    const groupPin = findSwitch(second.target, "Закрепить в группе «Работа»");
    expect(groupPin.checked).toBe(false);
    groupPin.click();
    flushSync();
    await vi.waitFor(() => expect(api.pinConversationInGroup).toHaveBeenCalledTimes(1));
    expect(api.pinConversationInGroup.mock.calls[0]!.slice(0, 2)).toEqual([grouped.id, "g1"]);
    expect(api.patchConversation).not.toHaveBeenCalled();
    expect(findSwitch(second.target, "Открепить в группе «Работа»").checked).toBe(true);

    findSwitch(second.target, "Открепить в группе «Работа»").click();
    flushSync();
    await vi.waitFor(() => expect(api.unpinConversationInGroup).toHaveBeenCalledTimes(1));
    expect(api.unpinConversationInGroup.mock.calls[0]!.slice(0, 2)).toEqual([grouped.id, "g1"]);
  });

  it("переключает уведомления в обратную сторону: включено = не заглушено, ждёт и откатывается", async () => {
    let release: (() => void) | undefined;
    const pending = new Promise<void>((resolve) => {
      release = resolve;
    });
    const row = makeRow({ notifications_muted: true });
    const { target, onclose } = mountSheet({ item: row });
    const toggle = findSwitch(target, "Уведомления");
    expect(toggle.checked).toBe(false);

    api.setNotificationsMuted.mockImplementationOnce(() => pending.then(() => ({ data: {} })));
    toggle.click();
    flushSync();
    await vi.waitFor(() => expect(api.setNotificationsMuted).toHaveBeenCalledTimes(1));
    expect(api.setNotificationsMuted.mock.calls[0]!.slice(0, 2)).toEqual([row.id, { muted: false }]);
    expect(toggle.checked).toBe(true);
    expect(toggle.disabled).toBe(true);
    // Повторное нажатие, пока запрос в полёте, не отправляет второй запрос.
    toggle.click();
    toggle.dispatchEvent(new MouseEvent("click", { bubbles: true }));
    flushSync();
    await Promise.resolve();
    expect(api.setNotificationsMuted).toHaveBeenCalledTimes(1);

    release?.();
    await vi.waitFor(() => expect(toggle.disabled).toBe(false));
    expect(toggle.checked).toBe(true);
    expect(onclose).not.toHaveBeenCalled();
    expect(target.querySelector('[role="alert"]')).toBeNull();

    await unmount(instance!);
    instance = undefined;
    target.remove();

    const unmuted = makeRow({ notifications_muted: false });
    api.setNotificationsMuted.mockRejectedValueOnce(new Error("Отказ уведомлений"));
    const failed = mountSheet({ item: unmuted });
    const enabled = findSwitch(failed.target, "Уведомления");
    expect(enabled.checked).toBe(true);
    enabled.click();
    flushSync();
    await vi.waitFor(() => expect(text(failed.target.querySelector('[role="alert"]'))).toBe("Отказ уведомлений"));
    expect(enabled.checked).toBe(true);
    expect(enabled.disabled).toBe(false);
    expect(api.setNotificationsMuted.mock.calls.at(-1)!.slice(0, 2)).toEqual([unmuted.id, { muted: true }]);
  });

  it("открывает отложить подстраницей, сохраняет пресеты, сброс лимита и своё время", async () => {
    const resetAt = new Date(Date.now() + 2 * 60 * 60_000).toISOString();
    const row = makeRow({
      queue: {
        queued: 0,
        pause_reasons: [{ reason: "limit_reached", resets_at: resetAt }],
        hold_reasons: [],
      },
    });
    const { target, onclose } = mountSheet({ item: row });
    const trigger = openDetail(target, "snooze");
    expect(trigger).not.toBeNull();
    await vi.waitFor(() => expect([...target.querySelectorAll('[role="menuitem"]')].map(text)).toEqual([
      "1 час",
      "3 часа",
      "До утра",
      "До сброса лимита",
      "Выбрать время…",
    ]));
    findButton(target, "Выбрать время…").click();
    flushSync();
    const input = target.querySelector<HTMLInputElement>('input[type="datetime-local"]')!;
    expect(input).not.toBeNull();
    expect(input.getAttribute("aria-label")).toBe("Время возврата");
    const at = new Date(input.value);
    expect(Number.isFinite(at.getTime())).toBe(true);
    findButton(target, "Отложить").click();
    flushSync();
    await vi.waitFor(() => expect(api.setSnooze).toHaveBeenCalledTimes(1));
    expect(api.setSnooze.mock.calls[0]![0]).toBe(row.id);
    expect(api.setSnooze.mock.calls[0]![1]).toEqual({ until: at.toISOString() });
    await vi.waitFor(() => expect(onclose).toHaveBeenCalledTimes(1));
  });

  it("показывает ошибку отложить и не закрывает окно", async () => {
    const row = makeRow();
    api.setSnooze.mockRejectedValueOnce(new Error("Отказ отложить"));
    const { target, onclose } = mountSheet({ item: row });
    openDetail(target, "snooze");
    await vi.waitFor(() => expect(findButton(target, "1 час")).not.toBeNull());
    findButton(target, "1 час").click();
    flushSync();
    await vi.waitFor(() => expect(text(target.querySelector('[role="alert"]'))).toBe("Отказ отложить"));
    expect(onclose).not.toHaveBeenCalled();
    expect(text(target.querySelector("h3"))).toBe("Отложить");
  });

  it("для отложенной сессии предлагает Вернуть и сразу снимает отложение", async () => {
    const row = makeRow({ snoozed_until: new Date(Date.now() + 60 * 60_000).toISOString() });
    const { target, onclose } = mountSheet({ item: row });
    const action = target.querySelector<HTMLButtonElement>('[data-root-action="snooze"]')!;
    expect(text(action)).toContain("Вернуть");
    action.click();
    flushSync();
    await vi.waitFor(() => expect(api.clearSnooze).toHaveBeenCalledTimes(1));
    expect(api.clearSnooze.mock.calls[0]![0]).toBe(row.id);
    await vi.waitFor(() => expect(onclose).toHaveBeenCalledTimes(1));
  });

  it("сохраняет группы в подстранице, показывает пустое состояние и откатывает отказ", async () => {
    const row = makeRow({ groups: ["g1"] });
    const { target, ongroups } = mountSheet({
      item: row,
      groups: [
        { id: "g1", name: "Работа" },
        { id: "g2", name: "Личное" },
      ],
    });
    const summary = target.querySelector('[data-root-action="groups"]')!;
    expect(text(summary)).toContain("Работа");
    expect(text(summary)).not.toContain("Личное");

    openDetail(target, "groups");
    const label = [...target.querySelectorAll("label")].find((item) => text(item).includes("Личное"))!;
    const chip = label.querySelector<HTMLInputElement>('input[type="checkbox"]')!;
    chip.checked = true;
    chip.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();
    await vi.waitFor(() => expect(api.setConversationGroups).toHaveBeenCalledTimes(1));
    expect(api.setConversationGroups.mock.calls[0]!.slice(0, 2)).toEqual([row.id, { group_ids: ["g1", "g2"] }]);
    expect(label.className).toContain("on");

    api.setConversationGroups.mockRejectedValueOnce(new Error("Отказ групп"));
    chip.checked = false;
    chip.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();
    await vi.waitFor(() => expect(text(target.querySelector('[role="alert"]'))).toBe("Отказ групп"));
    expect(chip.checked).toBe(true);

    findButton(target, "Изменить список").click();
    expect(ongroups).toHaveBeenCalledTimes(1);

    await unmount(instance!);
    instance = undefined;
    target.remove();

    const empty = mountSheet({ item: makeRow(), groups: [] });
    expect(text(empty.target.querySelector('[data-root-action="groups"]'))).toContain("Нет групп");
    openDetail(empty.target, "groups");
    expect(text(empty.target)).toContain("Групп пока нет");
    expect(findButton(empty.target, "Изменить список")).toBeTruthy();
  });

  it("открывает палитру подстраницей, сохраняет цвет и очищает его", async () => {
    const row = makeRow({ color: "blue" });
    const { target } = mountSheet({ item: row });
    expect(target.querySelector("[data-color-dot]")?.getAttribute("data-color")).toBe("blue");
    openDetail(target, "color");
    const labels = [...target.querySelectorAll<HTMLInputElement>('[role="radiogroup"] input[type="radio"]')]
      .map((input) => input.getAttribute("aria-label"));
    expect(labels).toEqual(["Бирюзовый", "Синий", "Янтарный", "Зелёный", "Красный", "Серый"]);
    expect(target.querySelector<HTMLInputElement>('input[type="radio"][aria-label="Синий"]')!.checked).toBe(true);

    const red = target.querySelector<HTMLInputElement>('input[type="radio"][aria-label="Красный"]')!;
    red.checked = true;
    red.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();
    await vi.waitFor(() => expect(api.patchConversation).toHaveBeenCalledTimes(1));
    expect(api.patchConversation.mock.calls[0]!.slice(0, 2)).toEqual([row.id, { color: "danger" }]);

    const clear = findButton(target, "Без цвета");
    clear.click();
    flushSync();
    await vi.waitFor(() => expect(api.patchConversation).toHaveBeenCalledTimes(2));
    expect(api.patchConversation.mock.calls[1]!.slice(0, 2)).toEqual([row.id, { color: null }]);
    expect(clear.getAttribute("aria-pressed")).toBe("true");

    api.patchConversation.mockRejectedValueOnce(new Error("Отказ цвета"));
    const blue = target.querySelector<HTMLInputElement>('input[type="radio"][aria-label="Синий"]')!;
    blue.checked = true;
    blue.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();
    await vi.waitFor(() => expect(text(target.querySelector('[role="alert"]'))).toBe("Отказ цвета"));
    expect(blue.checked).toBe(false);
  });

  it("сохраняет настройки сессии в подстранице и откатывает ошибку усилия", async () => {
    const row = makeRow({ model: "opus", effort: "medium", permission_mode: "owner" });
    const machine = {
      harnesses: [
        {
          id: "claude",
          title: "Claude",
          provider: "anthropic",
          models: [{ id: "opus", title: "Opus", efforts: ["low", "medium", "high"] }],
          permission_modes: ["owner", "ask"],
        },
      ],
    } as unknown as MachineRecord;
    const { target } = mountSheet({ item: row, machine });
    openDetail(target, "settings");
    const effort = target.querySelector<HTMLSelectElement>("#sheet-effort")!;
    expect(effort).not.toBeNull();
    expect(target.querySelector("#sheet-permission")).not.toBeNull();
    expect(text(target)).toContain("Claude Code");
    expect(findSwitch(target, "Автопродолжение после лимитов")).toBeTruthy();

    effort.value = "high";
    effort.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();
    await vi.waitFor(() => expect(api.patchSettings).toHaveBeenCalledTimes(1));
    expect(api.patchSettings.mock.calls[0]!.slice(0, 2)).toEqual([row.id, { effort: "high" }]);

    api.patchSettings.mockRejectedValueOnce(new Error("Отказ настроек"));
    effort.value = "low";
    effort.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();
    await vi.waitFor(() => expect(text(target.querySelector('[role="alert"]'))).toBe("Отказ настроек"));
    expect(effort.value).toBe("high");
  });

  it("сохраняет текст продолжения один раз и не трогает настройки при возврате", async () => {
    const row = makeRow({ crunch: { enabled: true } });
    api.getConversation.mockResolvedValueOnce({
      data: { crunch: { enabled: true, resume_text: "Старый текст" }, execution: null, activity: { state: "idle" } },
    });
    const { target } = mountSheet({ item: row });
    openDetail(target, "settings");
    const field = await vi.waitFor(() => {
      const found = target.querySelector<HTMLTextAreaElement>("#sheet-resume");
      expect(found).not.toBeNull();
      return found!;
    });
    expect(field.value).toBe("Старый текст");
    field.value = "Новый текст";
    field.dispatchEvent(new Event("input", { bubbles: true }));
    flushSync();
    field.dispatchEvent(new FocusEvent("blur", { bubbles: true }));
    flushSync();
    await vi.waitFor(() => expect(api.setCrunch).toHaveBeenCalledTimes(1));
    expect(api.setCrunch.mock.calls[0]!.slice(0, 2)).toEqual([
      row.id,
      { enabled: true, resume_text: "Новый текст" },
    ]);

    findButton(target, "Назад").click();
    flushSync();
    expect(api.patchSettings).not.toHaveBeenCalled();
    expect(api.setCrunch).toHaveBeenCalledTimes(1);
  });

  it("архивирует с причинами и принудительно, возвращает из архива, а корзина спрашивает подтверждение", async () => {
    const row = makeRow({ archived: false, crunch: { enabled: true } });
    const { target, onclose } = mountSheet({ item: row });
    api.patchConversation.mockRejectedValueOnce(
      new ApiError(
        409,
        "archive_active",
        "Сессия ещё работает",
        "delivery",
        "explicit_new_operation",
        "00000000-0000-4000-8000-0000000000e3",
        { reasons: ["crunch"] },
      ),
    );
    findButton(target, "В архив").click();
    flushSync();
    await vi.waitFor(() => expect(text(target)).toContain("Сначала подтвердите: кранч"));
    expect(onclose).not.toHaveBeenCalled();
    expect(api.patchConversation.mock.calls[0]!.slice(0, 2)).toEqual([row.id, { archived: true, force: undefined }]);

    api.patchConversation.mockResolvedValueOnce({ data: {} });
    findButton(target, "Всё равно архивировать").click();
    flushSync();
    await vi.waitFor(() => expect(onclose).toHaveBeenCalledTimes(1));
    expect(api.patchConversation.mock.calls[1]!.slice(0, 2)).toEqual([row.id, { archived: true, force: true }]);

    await unmount(instance!);
    instance = undefined;
    target.remove();

    const archived = makeRow({ archived: true });
    const restored = mountSheet({ item: archived });
    findButton(restored.target, "Вернуть из архива").click();
    flushSync();
    await vi.waitFor(() => expect(api.patchConversation).toHaveBeenCalledTimes(3));
    expect(api.patchConversation.mock.calls[2]!.slice(0, 2)).toEqual([archived.id, { archived: false }]);

    await unmount(instance!);
    instance = undefined;
    restored.target.remove();

    // Идущий ход не даёт открыть подтверждение удаления.
    const busy = makeRow();
    api.getConversation.mockResolvedValue({
      data: {
        crunch: { enabled: false },
        execution: { state: "running" },
        activity: { state: "working", evidence: { phase: "tools", tool_name: "Bash" }, since: new Date().toISOString() },
      },
    });
    const denied = mountSheet({ item: busy });
    findButton(denied.target, "Переместить в корзину").click();
    flushSync();
    await vi.waitFor(() => expect(text(denied.target.querySelector('[role="alert"]'))).toContain("Сначала остановите работу"));
    expect(api.deleteConversation).not.toHaveBeenCalled();

    await unmount(instance!);
    instance = undefined;
    denied.target.remove();

    // Спокойная сессия: подтверждение, затем удаление и тост возврата.
    api.getConversation.mockResolvedValue({
      data: { crunch: { enabled: false }, execution: null, activity: { state: "idle" } },
    });
    const removable = makeRow({ title: "Удаляемая" });
    const safe = mountSheet({ item: removable });
    findButton(safe.target, "Переместить в корзину").click();
    flushSync();
    const confirm = await vi.waitFor(() => {
      const dialog = document.querySelector<HTMLDialogElement>("dialog[open]");
      expect(dialog).not.toBeNull();
      return dialog!;
    });
    expect(text(confirm)).toContain("Переместить сессию в корзину?");
    expect(text(confirm)).toContain("Удаляемая");
    findButton(confirm, "Отмена").click();
    flushSync();
    await vi.waitFor(() => expect(document.querySelector("dialog[open]")).toBeNull());
    expect(api.deleteConversation).not.toHaveBeenCalled();

    findButton(safe.target, "Переместить в корзину").click();
    flushSync();
    const confirmAgain = await vi.waitFor(() => {
      const dialog = document.querySelector<HTMLDialogElement>("dialog[open]");
      expect(dialog).not.toBeNull();
      return dialog!;
    });
    findButton(confirmAgain, "В корзину").click();
    flushSync();
    await vi.waitFor(() => expect(api.deleteConversation).toHaveBeenCalledTimes(1));
    expect(api.deleteConversation.mock.calls[0]![0]).toBe(removable.id);
    await vi.waitFor(() => expect(safe.ontrashed).toHaveBeenCalledWith(removable.id));
    expect(safe.onclose).toHaveBeenCalled();
  });
});
