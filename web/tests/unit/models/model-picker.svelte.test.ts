import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, tick, unmount } from "svelte";
import ModelPicker from "#lib/models/ModelPicker.svelte";
import type { ModelOption } from "#lib/models/picker.js";
import { clearOwnerPreferences } from "#lib/pwa/signout.js";
import { mergeCatalog, modelOptions } from "#lib/screens/settings/spawnWhitelist.js";
import { page } from "../stubs/app-state.svelte.js";
import { followHistory } from "../stubs/app-navigation.js";

const option = (value: string, label: string, free?: boolean | null): ModelOption => ({ value, label, free });

// Четырнадцать моделей трёх провайдеров и заглушка выбора: список уже слишком длинный для select.
const MODELS: ModelOption[] = [
  option("openrouter/acme/swift-mini:free", "Acme Swift Mini (free)", true),
  option("openrouter/acme/swift-large", "Acme Swift Large", false),
  option("openrouter/borealis/coder", "Borealis Coder", null),
  option("openrouter/borealis/chat", "Borealis Chat"),
  ...Array.from({ length: 7 }, (_, n) => option(`openrouter/filler/m${n}`, `Filler ${n}`)),
  option("opencode-go/muse", "Muse"),
  option("opencode-go/spark", "Spark"),
  option("anthill/ant-1", "Ant One"),
];
const WITH_PLACEHOLDER = [option("", "Выбрать"), ...MODELS];

interface Props {
  label: string;
  harness: string;
  options: ModelOption[];
  value: string;
  disabled?: boolean;
  onchange?: (value: string) => void;
}

let instance: ReturnType<typeof mount> | undefined;
let unfollow: () => void;

function render(initial: Partial<Props> = {}) {
  const props = $state<Props>({ label: "Модель", harness: "opencode", options: WITH_PLACEHOLDER, value: "", ...initial });
  const target = document.createElement("div");
  document.body.replaceChildren(target);
  instance = mount(ModelPicker, { target, props });
  flushSync();
  return { target, props };
}

async function remove(): Promise<void> {
  if (instance) await unmount(instance);
  instance = undefined;
}

const sheet = () => document.querySelector<HTMLDialogElement>("dialog[open]");
const trigger = () => document.querySelector<HTMLButtonElement>('button[aria-haspopup="dialog"]')!;
const search = () => sheet()!.querySelector<HTMLInputElement>('input[type="search"]')!;
const rows = (root: ParentNode) => [...root.querySelectorAll<HTMLButtonElement>("button[data-model]")];
const ids = () => rows(sheet()!).map((row) => row.dataset.model);
const groups = () =>
  [...sheet()!.querySelectorAll("section")].map((section) => ({
    heading: section.querySelector("h3")?.textContent ?? "",
    ids: rows(section).map((row) => row.dataset.model),
  }));

async function open(): Promise<void> {
  trigger().click();
  flushSync();
  // Лист грузится куском при первом открытии: ждём, пока он смонтируется.
  await vi.waitFor(() => expect(sheet()).not.toBeNull());
  flushSync();
}

function type(text: string): void {
  search().value = text;
  search().dispatchEvent(new Event("input", { bubbles: true }));
  flushSync();
}

async function pick(id: string): Promise<void> {
  rows(sheet()!).find((row) => row.dataset.model === id)!.click();
  flushSync();
  await tick();
}

beforeEach(() => {
  // В jsdom у <dialog> нет модального режима и анимаций: хватает признака `open`.
  HTMLDialogElement.prototype.showModal = function () { this.setAttribute("open", ""); };
  HTMLDialogElement.prototype.close = function () { this.removeAttribute("open"); };
  Element.prototype.getAnimations = () => [];
  localStorage.clear();
  unfollow = followHistory();
  page.state = {};
});

afterEach(async () => {
  await remove();
  unfollow();
  history.replaceState(null, "");
  document.body.textContent = "";
});

describe("выбор модели", () => {
  it("список не длиннее двенадцати остаётся обычным select", () => {
    const { target, props } = render({ options: [option("", "Выбрать"), ...MODELS.slice(0, 12)] });
    const select = target.querySelector("select")!;
    expect(trigger()).toBeNull();
    expect([...select.options].map((item) => item.value)).toEqual(["", ...MODELS.slice(0, 12).map((item) => item.value)]);
    select.value = MODELS[2]!.value;
    select.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();
    expect(props.value).toBe(MODELS[2]!.value);
  });

  it("длинный список открывается листом с поиском в фокусе", async () => {
    const { target } = render({ value: "openrouter/borealis/coder" });
    expect(target.querySelector("select")).toBeNull();
    expect(trigger().textContent).toContain("Borealis Coder");
    expect(trigger().getAttribute("aria-label")).toBe("Модель: Borealis Coder");
    expect(sheet()).toBeNull();
    await open();
    expect(sheet()!.getAttribute("aria-labelledby")).toBeTruthy();
    expect(document.activeElement).toBe(search());
    expect(ids()).not.toContain("");
  });

  it("без выбранной модели кнопка показывает заглушку", () => {
    render();
    expect(trigger().textContent).toContain("Выбрать");
  });

  it("группирует по провайдеру: провайдер текущей модели первым, остальные по алфавиту", async () => {
    render({ value: "opencode-go/spark" });
    await open();
    expect(groups().map((group) => group.heading)).toEqual(["opencode-go", "anthill", "openrouter"]);
    expect(groups()[0]!.ids).toEqual(["opencode-go/muse", "opencode-go/spark"]);
    const current = rows(sheet()!).filter((row) => row.getAttribute("aria-current") === "true");
    expect(current.map((row) => row.dataset.model)).toEqual(["opencode-go/spark"]);
  });

  it("большой провайдер делится по вендору в заголовках групп", async () => {
    const big = [
      ...Array.from({ length: 11 }, (_, n) => option(`openrouter/anthropic/m${n}`, `Anthropic ${n}`)),
      ...Array.from({ length: 11 }, (_, n) => option(`openrouter/google/g${n}`, `Google ${n}`)),
    ];
    render({ options: [option("", "Выбрать"), ...big], value: "openrouter/google/g0" });
    await open();
    expect(groups().map((group) => group.heading)).toEqual([
      "openrouter · google",
      "openrouter · anthropic",
    ]);
    expect(groups()[0]!.ids).toHaveLength(11);
  });

  it("ищет по названию и идентификатору все слова без учёта регистра", async () => {
    render();
    await open();
    type("SWIFT acme");
    expect(ids()).toEqual(["openrouter/acme/swift-mini:free", "openrouter/acme/swift-large"]);
    type("  swift   :free ");
    expect(ids()).toEqual(["openrouter/acme/swift-mini:free"]);
    // Слово из названия и слово из идентификатора.
    type("coder openrouter/");
    expect(ids()).toEqual(["openrouter/borealis/coder"]);
    type("swift нет-такой");
    expect(ids()).toEqual([]);
    expect(sheet()!.textContent).toContain("Ничего не нашлось");
  });

  it("метка «бесплатно» только у free === true", async () => {
    render();
    await open();
    const tagged = rows(sheet()!).filter((row) => row.textContent?.includes("бесплатно"));
    expect(tagged.map((row) => row.dataset.model)).toEqual(["openrouter/acme/swift-mini:free"]);
  });

  it("выбор ставит значение и закрывает лист", async () => {
    const onchange = vi.fn();
    const { props } = render({ onchange });
    await open();
    await pick("openrouter/borealis/chat");
    expect(props.value).toBe("openrouter/borealis/chat");
    expect(onchange).toHaveBeenCalledWith("openrouter/borealis/chat");
    expect(sheet()).toBeNull();
    expect(trigger().textContent).toContain("Borealis Chat");
  });

  it("Escape закрывает лист, а Enter в поиске не отправляет форму", async () => {
    const { props } = render();
    await open();
    const enter = new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true });
    search().dispatchEvent(enter);
    expect(enter.defaultPrevented).toBe(true);
    search().dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    flushSync();
    expect(sheet()).toBeNull();
    expect(props.value).toBe("");
  });

  it("недавние идут первыми, переживают перезагрузку и прячутся при поиске", async () => {
    render();
    await open();
    await pick("openrouter/borealis/chat");
    await open();
    await pick("anthill/ant-1");
    await remove();

    render({ value: "anthill/ant-1" });
    await open();
    expect(groups()[0]).toEqual({ heading: "Недавние", ids: ["anthill/ant-1", "openrouter/borealis/chat"] });
    type("ant");
    expect(groups().map((group) => group.heading)).not.toContain("Недавние");
    type("");
    expect(groups()[0]!.heading).toBe("Недавние");
  });

  it("недавних не больше шести, только своего харнесса и только из каталога", async () => {
    const chosen = MODELS.slice(0, 7).map((item) => item.value);
    render();
    for (const id of chosen) {
      await open();
      await pick(id);
    }
    await open();
    expect(groups()[0]!.ids).toEqual(chosen.slice(1).reverse());
    await remove();

    render({ options: WITH_PLACEHOLDER.filter((item) => item.value !== chosen[6]) });
    await open();
    expect(groups()[0]!.ids).toEqual(chosen.slice(1, 6).reverse());
    await remove();

    render({ harness: "pi" });
    await open();
    expect(groups().map((group) => group.heading)).not.toContain("Недавние");
  });

  it("выход из учётной записи забывает недавние", async () => {
    render();
    await open();
    await pick("anthill/ant-1");
    await remove();
    clearOwnerPreferences(localStorage);
    render();
    await open();
    expect(groups().map((group) => group.heading)).not.toContain("Недавние");
  });

  it("модель вне каталога остаётся текущим значением", async () => {
    const { props } = render({ value: "openrouter/gone/model" });
    expect(trigger().textContent).toContain("openrouter/gone/model");
    await open();
    const current = rows(sheet()!).find((row) => row.getAttribute("aria-current") === "true");
    expect(current?.dataset.model).toBe("openrouter/gone/model");
    expect(props.value).toBe("openrouter/gone/model");
    await remove();

    const short = render({ options: MODELS.slice(0, 3), value: "openrouter/gone/model" });
    const select = short.target.querySelector("select")!;
    expect(select.value).toBe("openrouter/gone/model");
    expect(select.options).toHaveLength(4);
  });

  it("отключённый выбор не открывается", () => {
    render({ disabled: true });
    expect(trigger().getAttribute("aria-disabled")).toBe("true");
    trigger().click();
    flushSync();
    expect(sheet()).toBeNull();
  });

  it("общий каталог машин сохраняет признак от той машины, что его знает", () => {
    const machine = (free?: boolean) => ({
      harnesses: [{ id: "opencode", title: "OpenCode", models: [{ id: "openrouter/acme/zero", title: "Zero", free }] }],
    });
    const options = modelOptions(mergeCatalog([machine(), machine(true)]), "opencode");
    expect(options.find((item) => item.value === "openrouter/acme/zero")?.free).toBe(true);
  });
});
