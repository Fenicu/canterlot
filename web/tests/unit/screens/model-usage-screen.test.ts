import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import type {
  ModelUsageReport,
  ModelUsageRow,
} from "#lib/screens/model-usage/model.js";

const { default: ModelUsageScreen } = await import(
  "#lib/screens/model-usage/ModelUsageScreen.svelte"
);

const NOW = new Date(2026, 2, 2, 12, 30).getTime();
const ROW_A: ModelUsageRow = {
  model: "claude/claude-opus-4-5",
  input_tokens: "250",
  output_tokens: "20",
  cache_read_tokens: "40",
  cache_write_tokens: "10",
};
const ROW_B: ModelUsageRow = {
  model: "codex/gpt-5.5",
  input_tokens: "75",
  output_tokens: "100",
  cache_read_tokens: "0",
  cache_write_tokens: "0",
};
const REPORT: ModelUsageReport = { models: [ROW_A, ROW_B], has_undated_usage: false };

type Loader = (
  range: { from: string; to: string } | undefined,
  signal: AbortSignal,
) => Promise<ModelUsageReport>;

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

describe("screens/model-usage screen", () => {
  let instance: ReturnType<typeof mount> | undefined;

  afterEach(() => {
    if (instance) void unmount(instance);
    instance = undefined;
    document.body.textContent = "";
  });

  async function show(loader: Loader) {
    const target = document.createElement("div");
    document.body.appendChild(target);
    instance = mount(ModelUsageScreen, {
      target,
      props: { loadUsage: loader, now: () => NOW },
    });
    flushSync();
    // Дать эффекту загрузки и разрешённому промису осесть в DOM.
    await vi.waitFor(() => flushSync());
    return target;
  }

  function radio(target: HTMLElement, groupLabel: string, optionLabel: string): HTMLInputElement {
    const group = [...target.querySelectorAll('[role="radiogroup"]')].find(
      (node) => node.getAttribute("aria-label") === groupLabel,
    );
    expect(group, `radiogroup ${groupLabel}`).toBeTruthy();
    const input = [...group!.querySelectorAll("input")].find((node) =>
      node.closest("label")?.textContent?.trim().startsWith(optionLabel),
    );
    expect(input, `option ${optionLabel}`).toBeTruthy();
    return input as HTMLInputElement;
  }

  it("shows_input_output_and_total_together_and_cache_sorts_locally", async () => {
    const loader = vi.fn<Loader>(async () => REPORT);
    const target = await show(loader);
    await vi.waitFor(() => expect(target.textContent).toContain("375"));

    // Сводка: вход с кэшем и выход видны сразу, сумма отдельно и ниже по значимости.
    expect(target.textContent).toContain("Вход");
    expect(target.textContent).toContain("Выход");
    expect(target.textContent).toContain("120");
    expect(target.textContent).toContain("Всего токенов: 495");
    expect(target.textContent).toContain("2 модели");
    // Все время: загрузчик вызван без диапазона.
    expect(loader).toHaveBeenCalledTimes(1);
    expect(loader.mock.calls[0]?.[0]).toBeUndefined();

    // Кэш выключен локально: вход 325, выход прежний, сеть не дёргаем.
    const cacheSwitch = target.querySelector<HTMLInputElement>('[role="switch"]')!;
    cacheSwitch.click();
    flushSync();
    expect(target.textContent).toContain("325");
    expect(loader).toHaveBeenCalledTimes(1);

    // Сортировка нативным select локально поднимает вторую модель первой, без новой загрузки.
    const sortSelect = target.querySelector<HTMLSelectElement>("select")!;
    expect(sortSelect.getAttribute("aria-label") ?? target.querySelector("label[for]")?.textContent).toBeTruthy();
    sortSelect.value = "output";
    sortSelect.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();
    const names = [...target.querySelectorAll("[data-model-row]")].map((n) => n.getAttribute("data-model-row"));
    expect(names).toEqual([ROW_B.model, ROW_A.model]);
    expect(loader).toHaveBeenCalledTimes(1);
  });

  it("expands_a_row_with_exact_split_and_full_id", async () => {
    const target = await show(async () => REPORT);
    await vi.waitFor(() => expect(target.textContent).toContain("Opus 4.5"));

    const row = target.querySelector<HTMLButtonElement>('[data-row-head="claude/claude-opus-4-5"]')!;
    expect(row).toBeTruthy();
    expect(row.getAttribute("aria-expanded")).toBe("false");
    row.click();
    flushSync();
    expect(row.getAttribute("aria-expanded")).toBe("true");
    const detail = target.querySelector('[data-detail-for="claude/claude-opus-4-5"]');
    expect(detail?.textContent).toContain("Вход без кэша");
    expect(detail?.textContent).toContain("250");
    expect(detail?.textContent).toContain("Чтение кэша");
    expect(detail?.textContent).toContain("40");
    expect(detail?.textContent).toContain("Запись в кэш");
    expect(detail?.textContent).toContain("claude/claude-opus-4-5");
  });

  it("discloses_exact_summary_totals_only_when_the_summary_is_rounded", async () => {
    const huge: ModelUsageReport = {
      has_undated_usage: false,
      models: [
        { model: "x/big", input_tokens: "251166132", output_tokens: "69139609", cache_read_tokens: "0", cache_write_tokens: "0" },
      ],
    };
    const target = await show(async () => huge);
    await vi.waitFor(() => expect(target.textContent).toContain("251,2 млн"));
    const toggle = target.querySelector<HTMLButtonElement>("[data-summary-exact-toggle]")!;
    expect(toggle).toBeTruthy();
    expect(toggle.getAttribute("aria-expanded")).toBe("false");
    expect(target.querySelector("[data-summary-exact]")).toBeNull();
    // Нажатие (и Enter на кнопке) раскрывает точные итоги выбранного режима.
    toggle.click();
    flushSync();
    expect(toggle.getAttribute("aria-expanded")).toBe("true");
    const detail = target.querySelector("[data-summary-exact]")!;
    expect(detail.textContent).toContain("251 166 132");
    expect(detail.textContent).toContain("69 139 609");
    expect(detail.textContent).toContain("320 305 741");
    toggle.click();
    flushSync();
    expect(target.querySelector("[data-summary-exact]")).toBeNull();
  });

  it("has_no_exact_summary_disclosure_when_totals_are_already_exact", async () => {
    const target = await show(async () => REPORT);
    await vi.waitFor(() => expect(target.textContent).toContain("495"));
    expect(target.querySelector("[data-summary-exact-toggle]")).toBeNull();
  });

  it("does_not_let_a_stale_request_overwrite_a_newer_period", async () => {
    const first = deferred<ModelUsageReport>();
    const second = deferred<ModelUsageReport>();
    const signals: AbortSignal[] = [];
    let call = 0;
    const loader: Loader = (_range, signal) => {
      signals.push(signal);
      call += 1;
      return call === 1 ? first.promise : second.promise;
    };
    const target = await show(loader);

    radio(target, "Период", "Сегодня").click();
    flushSync();
    expect(signals[0]?.aborted).toBe(true);

    second.resolve({ models: [ROW_B], has_undated_usage: false });
    await vi.waitFor(() => expect(target.textContent).toContain("GPT-5.5"));
    first.resolve(REPORT);
    // Микрозадачи, а не таймер: ход загрузчика уложен двумя поворотами очереди.
    await Promise.resolve();
    await Promise.resolve();
    flushSync();
    expect(target.textContent).not.toContain("Opus 4.5");
    expect(target.textContent).toContain("GPT-5.5");
  });

  it("shows_error_with_retry_and_recovers", async () => {
    let attempt = 0;
    const loader: Loader = async () => {
      attempt += 1;
      if (attempt === 1) throw new Error("hub down");
      return REPORT;
    };
    const target = await show(loader);
    await vi.waitFor(() => expect(target.textContent).toContain("Повторить"));
    expect(target.querySelector('[role="alert"]')?.textContent).toContain("Не удалось");

    const retry = [...target.querySelectorAll("button")].find((b) => b.textContent?.trim() === "Повторить")!;
    retry.click();
    flushSync();
    await vi.waitFor(() => expect(target.textContent).toContain("495"));
  });

  it("shows_empty_period_and_honest_coverage_notes", async () => {
    const target = await show(async () => ({ models: [], has_undated_usage: true }));
    await vi.waitFor(() => expect(target.textContent).toContain("За всё время сохранённого расхода ещё нет"));
    expect(target.textContent).toContain("По сохранённым данным");
    expect(target.textContent).toContain("восстановить нельзя");

    radio(target, "Период", "Сегодня").click();
    flushSync();
    await vi.waitFor(() => expect(target.textContent).toContain("За этот период расхода ещё нет"));
  });

  it("reaches_error_state_on_invalid_or_duplicate_report_shape", async () => {
    const badCount = {
      models: [{ ...ROW_A, input_tokens: "01" }],
      has_undated_usage: false,
    } as unknown as ModelUsageReport;
    const target = await show(async () => badCount);
    await vi.waitFor(() => expect(target.querySelector('[role="alert"]')?.textContent).toContain("Не удалось"));
    expect(target.textContent).not.toContain("01");

    const duplicate = { models: [ROW_A, ROW_A], has_undated_usage: false };
    const loader: Loader = async () => duplicate as unknown as ModelUsageReport;
    const target2 = await show(loader);
    await vi.waitFor(() => expect(target2.querySelector('[role="alert"]')?.textContent).toContain("Не удалось"));
  });

  it("keeps_prototype_named_models_closed_until_expanded", async () => {
    const report: ModelUsageReport = {
      has_undated_usage: false,
      models: [
        { model: "constructor", input_tokens: "10", output_tokens: "5", cache_read_tokens: "0", cache_write_tokens: "0" },
        { model: "__proto__", input_tokens: "20", output_tokens: "5", cache_read_tokens: "0", cache_write_tokens: "0" },
      ],
    };
    const target = await show(async () => report);
    await vi.waitFor(() => expect(target.querySelectorAll("[data-model-row]").length).toBe(2));
    for (const row of target.querySelectorAll("button[data-row-head]")) {
      expect(row.getAttribute("aria-expanded")).toBe("false");
    }
    const proto = target.querySelector<HTMLButtonElement>('[data-row-head="__proto__"]')!;
    proto.click();
    flushSync();
    expect(proto.getAttribute("aria-expanded")).toBe("true");
    expect(target.querySelector('[data-detail-for="__proto__"]')).toBeTruthy();
  });

  it("aborts_the_inflight_request_on_unmount", async () => {
    const pending = deferred<ModelUsageReport>();
    let signalSeen: AbortSignal | undefined;
    const loader: Loader = (_range, signal) => {
      signalSeen = signal;
      return pending.promise;
    };
    await show(loader);
    expect(signalSeen).toBeTruthy();
    await unmount(instance!);
    instance = undefined;
    expect(signalSeen!.aborted).toBe(true);
    pending.resolve(REPORT);
  });

  it("requests_calendar_ranges_for_today_and_week", async () => {
    const ranges: unknown[] = [];
    const loader: Loader = async (range) => {
      ranges.push(range);
      return REPORT;
    };
    const target = await show(loader);
    await vi.waitFor(() => expect(target.textContent).toContain("495"));

    radio(target, "Период", "Сегодня").click();
    flushSync();
    await vi.waitFor(() => expect(ranges.length).toBe(2));
    expect(ranges[1]).toEqual({
      from: new Date(2026, 2, 2).toISOString(),
      to: new Date(2026, 2, 3).toISOString(),
    });

    radio(target, "Период", "7 дней").click();
    flushSync();
    await vi.waitFor(() => expect(ranges.length).toBe(3));
    expect(ranges[2]).toEqual({
      from: new Date(2026, 1, 24).toISOString(),
      to: new Date(2026, 2, 3).toISOString(),
    });
  });
});
