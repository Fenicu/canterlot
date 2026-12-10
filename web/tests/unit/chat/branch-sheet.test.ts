import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, tick, unmount } from "svelte";
import BranchSheet from "#lib/screens/chat/BranchSheet.svelte";
import { ApiError } from "#lib/api/http.js";

const SOURCE = "00000000-0000-4000-8000-0000000000a1";
const INPUT = "00000000-0000-4000-8000-0000000000a2";
const FILE = "00000000-0000-4000-8000-0000000000f1";
const MACHINE = "00000000-0000-4000-8000-0000000000e1";

const preview = {
  conversation_id: SOURCE,
  input_id: INPUT,
  title: "Разбор очереди",
  machine_id: MACHINE,
  harness: "claude_code",
  model: "opus",
  effort: "high",
  permission_mode: "bypass",
  workdir: "/srv/demo",
  base: { commit: "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678", source: "message", branch: null },
  message: {
    text: "Исправь порядок",
    attachment_ids: [FILE],
    attachments: [{ attachment_id: FILE, name: "queue.log", mime: "text/plain", size: 12, sha256: "x", image: false }],
  },
  excerpt: "**Владелец:**\nпервый вопрос",
  excerpt_bytes: 40,
  truncated: true,
  start_path: "native",
  start_reason: null,
};

const mocks = vi.hoisted(() => ({
  branchPreview: vi.fn(),
  goto: vi.fn(async () => undefined),
  bodies: [] as unknown[],
}));

vi.mock("#lib/ui/Sheet.svelte", async () => ({ default: (await import("./support/SheetStub.svelte")).default }));
vi.mock("$app/navigation", () => ({ goto: mocks.goto }));
vi.mock("$app/paths", () => ({ resolve: (path: string) => path }));
vi.mock("#lib/api/client.js", () => ({
  branchPreview: mocks.branchPreview,
  recentWorkdirs: vi.fn(async () => ({ data: { workdirs: [] } })),
}));
vi.mock("#lib/api/config.js", () => ({ loadConfig: vi.fn(async () => ({ defaults: {} })) }));
vi.mock("#lib/app/browser.js", () => ({
  browserRuntime: async () => ({
    machines: {
      items: new Map([
        [
          MACHINE,
          {
            id: MACHINE,
            name: "workstation",
            availability: "ready",
            capabilities: ["pilot_v1", "session_tools_v1"],
            harnesses: [
              { id: "claude_code", title: "Claude Code", provider: "claude", permission_modes: ["bypass", "owner"], models: [{ id: "opus", title: "opus", efforts: ["low", "high"] }] },
              { id: "codex", title: "Codex", provider: "codex", permission_modes: ["bypass"], models: [{ id: "gpt-demo", title: "gpt-demo", efforts: ["medium"] }] },
            ],
          },
        ],
      ]),
    },
    list: { presets: [] },
    journal: {
      ops: new Map(),
      begin: async (kind: string, body: unknown, opts: { key: string }) => {
        mocks.bodies.push(body);
        return { key: opts.key, kind, body, state: "saving" };
      },
      run: async (op: { state: string; result?: unknown }) => {
        op.state = "committed";
        op.result = { conversation_id: "new-branch" };
      },
      discard() {},
    },
  }),
}));

let instance: ReturnType<typeof mount> | undefined;
const onclose = vi.fn();

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<T>((done, fail) => {
    resolve = done;
    reject = fail;
  });
  return { promise, resolve, reject };
}

async function settle(): Promise<void> {
  for (let i = 0; i < 6; i++) {
    await Promise.resolve();
    await tick();
  }
  flushSync();
}

async function open(): Promise<HTMLElement> {
  const target = document.createElement("div");
  document.body.appendChild(target);
  instance = mount(BranchSheet, { target, props: { conversationId: SOURCE, inputId: INPUT, onclose } });
  await settle();
  return target;
}

const button = (target: HTMLElement, text: string) =>
  [...target.querySelectorAll("button")].find((item) => item.textContent?.trim() === text)!;

function selectOf(target: HTMLElement, label: string): HTMLSelectElement {
  const node = [...target.querySelectorAll("label")].find((item) => item.textContent?.trim() === label)!;
  return target.querySelector<HTMLSelectElement>(`#${CSS.escape(node.htmlFor)}`)!;
}

function type(target: HTMLElement, value: string): void {
  const area = target.querySelector("textarea")!;
  area.value = value;
  area.dispatchEvent(new Event("input", { bubbles: true }));
  flushSync();
}

beforeEach(() => {
  mocks.branchPreview.mockResolvedValue({ data: preview });
  vi.stubGlobal("CSS", { escape: (value: string) => value });
  vi.stubGlobal("matchMedia", () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
});

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
  if (instance) void unmount(instance);
  instance = undefined;
  document.body.textContent = "";
  mocks.bodies.length = 0;
  mocks.goto.mockClear();
  mocks.branchPreview.mockReset();
  onclose.mockClear();
});

describe("лист «Ветка отсюда»", () => {
  it("показывает источник, базу, историю и берёт настройки источника", async () => {
    const target = await open();
    expect(mocks.branchPreview).toHaveBeenCalledWith(SOURCE, INPUT);
    expect(target.textContent).toContain("Разбор очереди");
    expect(target.textContent).toContain("Код на момент этого сообщения · a1b2c3d");
    expect(target.textContent).toContain("Незакоммиченные правки исходной сессии не переносятся");
    expect(target.textContent).toContain("начало опущено");
    expect(target.querySelector("textarea")!.value).toBe("Исправь порядок");
    expect(selectOf(target, "Модель").value).toBe("opus");
    expect(selectOf(target, "Усилие").value).toBe("high");
    expect(selectOf(target, "Режим разрешений").value).toBe("bypass");
    expect(target.querySelector<HTMLInputElement>('input[type="radio"]:checked')!.value).toBe("claude_code");
  });

  it("для каталога не под git говорит, что ветка работает там же", async () => {
    mocks.branchPreview.mockResolvedValueOnce({
      data: { ...preview, base: { commit: null, source: "no_git", branch: null } },
    });
    const target = await open();
    expect(target.textContent).toContain(
      "Каталог не под git: ветка будет работать в том же каталоге, что и исходная сессия",
    );
    // Правки не «не переносятся»: ветка видит тот же каталог целиком.
    expect(target.textContent).not.toContain("Незакоммиченные правки исходной сессии не переносятся");
    expect(button(target, "Создать ветку").disabled).toBe(false);
  });

  it("отправляет branch_from с правленным текстом и выбранным агентом", async () => {
    const target = await open();
    type(target, "переформулированный вопрос");
    const codex = target.querySelector<HTMLInputElement>('input[value="codex"]')!;
    codex.click();
    await settle();
    button(target, "Создать ветку").click();
    await settle();
    expect(mocks.bodies).toHaveLength(1);
    expect(mocks.bodies[0]).toMatchObject({
      machine_id: MACHINE,
      workdir: "/srv/demo",
      harness: "codex",
      model: "gpt-demo",
      effort: "medium",
      permission_mode: "bypass",
      start: true,
      branch_from: {
        conversation_id: SOURCE,
        input_id: INPUT,
        text: "переформулированный вопрос",
        attachment_ids: [FILE],
      },
    });
    expect(onclose).toHaveBeenCalled();
    expect(mocks.goto).toHaveBeenCalledWith("/c/new-branch");
  });

  it("на время пересчёта и после сбоя не выдаёт прежний путь за текущий", async () => {
    const target = await open();
    type(target, "не потеряй меня");
    expect(target.textContent).toContain("Контекст агента переносится целиком");

    const failed = deferred<{ data: typeof preview }>();
    mocks.branchPreview.mockReturnValueOnce(failed.promise);
    vi.useFakeTimers();
    target.querySelector<HTMLInputElement>('input[value="codex"]')!.click();
    flushSync();
    // Пара другая, а ответа ещё нет: прежняя причина не относится к выбранному агенту.
    expect(target.textContent).toContain("Пересчитываю путь старта");
    expect(target.textContent).not.toContain("Контекст агента переносится целиком");
    expect(target.textContent).not.toContain("Другой агент получает историю текстом");
    expect(target.querySelector("textarea")!.value).toBe("не потеряй меня");
    // Путь пересчитывает хаб при создании: ожидание и сбой не блокируют отправку.
    expect(button(target, "Создать ветку").disabled).toBe(false);

    await vi.advanceTimersByTimeAsync(250);
    failed.reject(new ApiError(503, "internal", "x", "browser", "never", "c"));
    await settle();
    expect(target.textContent).toContain("Не удалось проверить путь старта");
    expect(target.textContent).not.toContain("Другой агент получает историю текстом");
    expect(target.querySelector("textarea")!.value).toBe("не потеряй меня");
    expect(button(target, "Создать ветку").disabled).toBe(false);

    // Следующая удачная смена пары возвращает путь, а не оставляет отказ навсегда.
    mocks.branchPreview.mockResolvedValueOnce({ data: preview });
    target.querySelector<HTMLInputElement>('input[value="claude_code"]')!.click();
    flushSync();
    expect(target.textContent).toContain("Пересчитываю путь старта");
    await vi.advanceTimersByTimeAsync(250);
    await settle();
    expect(target.textContent).toContain("Контекст агента переносится целиком");
    expect(target.textContent).not.toContain("Не удалось проверить путь старта");
  });

  it("пустое сообщение без вложений не отправляется", async () => {
    const target = await open();
    type(target, "  ");
    expect(button(target, "Создать ветку").disabled).toBe(false);
    target.querySelector<HTMLButtonElement>('button[aria-label="Убрать вложение queue.log"]')!.click();
    flushSync();
    expect(button(target, "Создать ветку").disabled).toBe(true);
    expect(target.textContent).toContain("Напишите сообщение или оставьте вложение");
    button(target, "Создать ветку").click();
    expect(mocks.bodies).toHaveLength(0);
  });

  it("ошибка предпросмотра названа словами и повторяется", async () => {
    mocks.branchPreview.mockRejectedValueOnce(
      new ApiError(409, "invalid_state", "x", "browser", "never", "c", { reason: "branch_input_not_delivered" }),
    );
    const target = await open();
    expect(target.querySelector('[role="alert"]')).not.toBeNull();
    expect(button(target, "Создать ветку")).toBeUndefined();
    button(target, "Повторить").click();
    await settle();
    expect(target.querySelector("textarea")).not.toBeNull();
  });
});
