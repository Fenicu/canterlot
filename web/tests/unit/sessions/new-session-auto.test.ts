import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, tick, unmount } from "svelte";
import NewSession from "#lib/screens/sessions/NewSession.svelte";
import SessionSettings from "#lib/screens/chat/SessionSettings.svelte";
import { ApiError, envelopeOf } from "#lib/api/http.js";

const MACHINE = "00000000-0000-4000-8000-0000000000e1";
const DEEPSEEK = "opencode-go/deepseek-v4.1-flash";

const decision = {
  policy_revision: 3,
  task_type: "bugfix",
  level: "medium",
  harness: "opencode",
  model: DEEPSEEK,
  effort: "medium",
  nudge: false,
  considered: [
    { harness: "codex", model: "gpt-demo", verdict: "limits_over", reason: "codex weekly 99% > 80%" },
    { harness: "opencode", model: DEEPSEEK, verdict: "chosen", reason: "" },
  ],
};

const refusal = () =>
  new ApiError(422, "no_executor_available", "Нет доступного исполнителя", "browser", "after_condition", "c1", {
    candidates: [{ harness: "codex", model: "gpt-demo", verdict: "limits_over", reason: "codex weekly 99% > 80%" }],
  });

const mocks = vi.hoisted(() => ({
  previewRouting: vi.fn(),
  bodies: [] as Record<string, unknown>[],
  run: vi.fn(),
  goto: vi.fn(async () => undefined),
}));

vi.mock("$app/state", () => ({ page: { url: new URL("https://chat.test/sessions/new") } }));
vi.mock("$app/navigation", () => ({ goto: mocks.goto }));
vi.mock("$app/paths", () => ({ resolve: (path: string) => path }));
vi.mock("#lib/api/client.js", () => ({
  recentWorkdirs: vi.fn(async () => ({ data: { workdirs: [] } })),
  suggestWorkdirs: vi.fn(async () => ({ data: { suggestions: [] } })),
  claudeHistories: vi.fn(async () => ({ data: { histories: [] } })),
  listPresets: vi.fn(async () => ({ data: [] })),
  getRoutingPolicy: vi.fn(async () => ({
    data: {
      policy: null,
      revision: 0,
      builtin: { task_types: { feature: { title: "Новая функция" }, bugfix: { title: "Исправление" } } },
    },
  })),
  previewRouting: mocks.previewRouting,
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
            home_dir: "/srv/demo",
            capabilities: ["pilot_v1"],
            harnesses: [
              { id: "claude_code", title: "Claude Code", provider: "claude", permission_modes: ["bypass", "ask"], models: [{ id: "opus", title: "opus", efforts: ["low", "high"] }, { id: "haiku", title: "haiku", efforts: ["low"] }] },
              { id: "opencode", title: "OpenCode", provider: "opencode", permission_modes: ["bypass", "read_only"], models: [{ id: DEEPSEEK, title: "DeepSeek", efforts: ["medium"] }] },
            ],
          },
        ],
      ]),
    },
    list: { presets: [], status: "live", items: new Map(), routingRevision: 0 },
    journal: {
      ops: new Map(),
      begin: async (kind: string, body: Record<string, unknown>, opts: { key: string }) => {
        mocks.bodies.push(body);
        return { key: opts.key, kind, body, state: "saving" };
      },
      run: mocks.run,
      discard() {},
    },
  }),
}));

let instance: ReturnType<typeof mount> | undefined;

async function settle(): Promise<void> {
  for (let i = 0; i < 4; i++) {
    await vi.advanceTimersByTimeAsync(400);
    await tick();
  }
  flushSync();
}

async function open(): Promise<HTMLElement> {
  const target = document.createElement("div");
  document.body.appendChild(target);
  instance = mount(NewSession, { target });
  await settle();
  return target;
}

const radio = (target: HTMLElement, value: string) =>
  target.querySelector<HTMLInputElement>(`input[type="radio"][value="${value}"]`)!;

function selectOf(target: HTMLElement, label: string): HTMLSelectElement | null {
  const node = [...target.querySelectorAll("label")].find((item) => item.textContent?.trim() === label);
  return node ? target.querySelector<HTMLSelectElement>(`#${CSS.escape(node.htmlFor)}`) : null;
}

async function choose(select: HTMLSelectElement, value: string): Promise<void> {
  select.value = value;
  select.dispatchEvent(new Event("change", { bubbles: true }));
  await settle();
}

async function pick(target: HTMLElement, harness: string): Promise<void> {
  radio(target, harness).click();
  await settle();
}

const button = (target: HTMLElement, text: string) =>
  [...target.querySelectorAll("button")].find((item) => item.textContent?.trim() === text)!;

const preview = (target: HTMLElement) => target.querySelector<HTMLElement>('[data-role="auto-preview"]');

function expandWhy(surface: HTMLElement): HTMLDetailsElement {
  const why = surface.querySelector("details")!;
  expect(why.open).toBe(false);
  expect(why.querySelector("summary")!.textContent?.trim()).toBe("почему");
  why.open = true;
  return why;
}

const goReason = (reason: string, verdict = "account_refused") => ({
  harness: "opencode",
  model: DEEPSEEK,
  verdict,
  reason: `account selection refused: ${reason}`,
});

beforeEach(() => {
  vi.useFakeTimers();
  mocks.bodies.length = 0;
  mocks.previewRouting.mockReset();
  mocks.previewRouting.mockResolvedValue({
    data: { decision, considered: decision.considered, machine: { stale: true }, guard: { stale: true, blocked: false, violations: [] } },
  });
  mocks.run.mockReset();
  mocks.run.mockImplementation(async (op: { state: string; result?: unknown }) => {
    op.state = "committed";
    op.result = { conversation_id: "new-one" };
  });
});

afterEach(() => {
  if (instance) unmount(instance);
  instance = undefined;
  document.body.replaceChildren();
  vi.useRealTimers();
});

describe("sessions/new «Авто»", () => {
  it("requires a harness before choosing a model or effort and never submits the empty form", async () => {
    const target = await open();
    const create = button(target, "Создать");
    expect(selectOf(target, "Модель")!.disabled).toBe(true);
    expect(selectOf(target, "Усилие")!.disabled).toBe(true);
    expect(selectOf(target, "Инструкции")!.disabled).toBe(false);
    expect(create.disabled).toBe(true);
    expect(document.getElementById(create.getAttribute("aria-describedby")!)?.textContent).toBe("Выберите агента");
    create.click();
    await settle();
    expect(mocks.bodies).toEqual([]);

    await pick(target, "claude_code");
    expect(selectOf(target, "Модель")!.disabled).toBe(false);
    expect(selectOf(target, "Модель")!.value).toBe("opus");
    expect(selectOf(target, "Усилие")!.disabled).toBe(false);
    expect(target.textContent).not.toContain("Выберите агента");
    await choose(selectOf(target, "Усилие")!, "high");
    expect(button(target, "Создать").disabled).toBe(false);
    expect(mocks.bodies).toEqual([]);
  });

  it("auto_swaps_the_pickers_for_the_policy_preview", async () => {
    const target = await open();
    const harnesses = [...target.querySelectorAll<HTMLInputElement>('input[type="radio"]')].map((item) => item.value);
    expect(harnesses).toEqual(["auto", "claude_code", "opencode"]);

    await pick(target, "auto");

    expect(selectOf(target, "Модель")).toBeNull();
    expect(selectOf(target, "Усилие")).toBeNull();
    const types = selectOf(target, "Тип задачи")!;
    expect([...types.options].map((option) => option.textContent?.trim())).toEqual(["Исправление", "Новая функция"]);
    expect([...selectOf(target, "Уровень")!.options].map((option) => option.value)).toEqual(["low", "medium", "high", "xhigh"]);
    // Режим разрешений остаётся выбором владельца: все режимы агентов машины.
    expect([...selectOf(target, "Режим разрешений")!.options].map((option) => option.value)).toEqual(["bypass", "ask", "read_only"]);
    expect(mocks.previewRouting).toHaveBeenLastCalledWith({
      task_type: "bugfix",
      level: "medium",
      workdir: "/srv/demo",
      machine_id: MACHINE,
      permission_mode: "bypass",
    });
    expect(preview(target)!.textContent).toContain("DeepSeek");
    const why = preview(target)!.querySelector("details")!;
    expect(why.open).toBe(false);
    expect(why.querySelector("summary")!.textContent?.trim()).toBe("почему");
    expect(why.textContent).toMatch(/неделя 99\s%/);

    await choose(selectOf(target, "Уровень")!, "high");
    expect(mocks.previewRouting).toHaveBeenLastCalledWith(expect.objectContaining({ level: "high" }));
  });

  it("auto_creates_with_the_route_instead_of_an_executor", async () => {
    const target = await open();
    await pick(target, "auto");
    await choose(selectOf(target, "Тип задачи")!, "feature");

    button(target, "Создать").click();
    await settle();

    expect(mocks.bodies).toHaveLength(1);
    expect(mocks.bodies[0]).toMatchObject({
      machine_id: MACHINE,
      workdir: "/srv/demo",
      route: { task_type: "feature", level: "medium" },
      permission_mode: "bypass",
      start: true,
    });
    for (const key of ["harness", "model", "effort"]) expect(mocks.bodies[0]).not.toHaveProperty(key);
    expect(mocks.goto).toHaveBeenCalledWith("/c/new-one");
  });

  it("auto_shows_a_refusal_in_words", async () => {
    mocks.previewRouting.mockRejectedValue(refusal());
    mocks.run.mockRejectedValue(refusal());
    const target = await open();
    await pick(target, "auto");

    expect(preview(target)!.textContent).toContain("Сейчас ни один исполнитель не подходит");
    expect(preview(target)!.querySelector("details")!.textContent).toMatch(/неделя 99\s%/);

    button(target, "Создать").click();
    await settle();

    const alerts = [...target.querySelectorAll('[role="alert"]')].map((item) => item.textContent ?? "");
    expect(alerts.some((text) => text.startsWith("Нет доступного исполнителя") && /неделя 99\s%/.test(text))).toBe(true);
  });

  it.each([
    ["NoPositiveAutoScore", "account_refused", "аккаунт не подошёл", "Для автовыбора не хватает запаса лимита"],
    ["NoEligibleAccount", "policy_refused", "запрещено правами", "Нет подходящей подписки Go"],
    ["ExplicitAccountNotFound", "account_refused", "аккаунт не подошёл", "Указанная подписка Go не найдена"],
    ["AmbiguousIdentity", "account_refused", "аккаунт не подошёл", "Не удалось однозначно определить подписку Go"],
    ["MixedBilling", "account_refused", "аккаунт не подошёл", "В автовыборе нельзя смешивать платные и бесплатные подписки Go"],
    ["FutureReason RAW_GO_DETAIL_536", "account_refused", "аккаунт не подошёл", "Не удалось выбрать подписку Go"],
  ])("localizes a Go candidate in an expanded 422 refusal (%s)", async (reason, verdict, label, explanation) => {
    const candidate = goReason(reason, verdict);
    const error = envelopeOf({ error: {
      code: "no_executor_available",
      message: "Нет доступного исполнителя",
      scope: "browser",
      retry: "after_condition",
      correlation_id: MACHINE,
      details: { candidates: [candidate], nearest_reset: null },
    } })!;
    mocks.previewRouting.mockRejectedValue(
      new ApiError(422, error.code, error.message, error.scope, error.retry, error.correlation_id, error.details),
    );
    const target = await open();
    await pick(target, "auto");

    const surface = preview(target)!;
    expect(surface.textContent).toContain("Сейчас ни один исполнитель не подходит");
    const row = expandWhy(surface).querySelector("li")!;
    expect(row.querySelector(".verdict")!.textContent).toBe(label);
    expect(row.querySelector(".why")!.textContent).toBe(explanation);
    expect(surface.textContent).not.toMatch(/account_refused|policy_refused|account selection refused|RAW_GO_DETAIL_536/);
    expect(surface.textContent).not.toContain(reason);
    expect(surface.querySelector('[data-role="auto-go-trace"]')).toBeNull();
    expect(surface.textContent).not.toMatch(/оценка|вне снимка|Подписка Go|0\s*%/);
  });

  it("explains a refused Go candidate when an alternative is selected", async () => {
    const considered = [
      goReason("NoPositiveAutoScore", "limits_over"),
      decision.considered[0],
      { harness: "codex", model: "gpt-demo", verdict: "future_ordinary_verdict", reason: "ordinary routing detail" },
      { harness: "claude_code", model: "haiku", verdict: "chosen", reason: "" },
    ];
    const alternative = { ...decision, harness: "claude_code", model: "haiku", effort: "low", considered };
    mocks.previewRouting.mockResolvedValue({
      data: { decision: alternative, considered, machine: { stale: false }, guard: { blocked: false } },
    });
    const target = await open();
    await pick(target, "auto");

    const surface = preview(target)!;
    expect(surface.querySelector("strong")!.textContent).toMatch(/haiku/i);
    const rows = [...expandWhy(surface).querySelectorAll("li")];
    expect(rows[1]!.textContent).toMatch(/выше порога.*неделя 99\s%.*при пороге 80\s%/);
    expect(rows[2]!.textContent).toMatch(/future_ordinary_verdict.*ordinary routing detail/);
    expect(rows[3]!.textContent).toContain("выбран");
    expect(rows[0]!.querySelector(".verdict")!.textContent).toBe("выше порога");
    expect(rows[0]!.querySelector(".why")!.textContent).toBe("Для автовыбора не хватает запаса лимита");
    expect(rows[0]!.textContent).not.toMatch(/account selection refused|NoPositiveAutoScore/);
  });

  it("auto_names_the_thresholds_of_a_busy_machine", async () => {
    mocks.run.mockRejectedValue(
      new ApiError(409, "machine_busy", "busy", "browser", "after_condition", "c2", { violations: ["disk 12 GB free < 30 GB"] }),
    );
    const target = await open();
    await pick(target, "auto");

    button(target, "Создать").click();
    await settle();

    expect(target.textContent).toMatch(/Машине не хватает ресурсов.*свободно 12\sГБ/);
  });

  it("a_manual_harness_brings_the_pickers_back_with_the_earlier_choice", async () => {
    const target = await open();
    await pick(target, "claude_code");
    await choose(selectOf(target, "Модель")!, "haiku");

    await pick(target, "auto");
    expect(selectOf(target, "Модель")).toBeNull();
    await pick(target, "claude_code");

    expect(selectOf(target, "Модель")!.value).toBe("haiku");
    expect(preview(target)).toBeNull();
  });
});

describe("chat/settings route", () => {
  function chat(model: string) {
    return {
      id: "c1",
      detail: {
        model,
        effort: "medium",
        harness: { id: "opencode", title: "OpenCode", provider: "opencode" },
        routing: decision,
      },
      settings: null,
      execution: null,
      crunch: { enabled: false, resume_text: null },
    };
  }

  async function settings(model: string): Promise<string> {
    const target = document.createElement("div");
    document.body.appendChild(target);
    instance = mount(SessionSettings, { target, props: { chat: chat(model) as never } });
    await settle();
    return target.querySelector('[data-role="session-route"]')?.textContent?.trim() ?? "";
  }

  it("names_the_route_that_chose_the_model", async () => {
    expect(await settings(DEEPSEEK)).toBe("Модель выбрана маршрутом «Исправление»");
  });

  it("stays_silent_after_the_owner_changes_the_model", async () => {
    expect(await settings("opus")).toBe("");
  });
});
