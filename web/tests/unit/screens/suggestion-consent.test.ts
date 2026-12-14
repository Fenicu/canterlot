import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";

const api = vi.hoisted(() => ({
  getSuggestionConsent: vi.fn(),
  putSuggestionConsent: vi.fn(),
  getPromptSuggestionSettings: vi.fn(),
  putPromptSuggestionSettings: vi.fn(),
}));
vi.mock("#lib/api/client.js", () => api);
const getSuggestionConsent = api.getSuggestionConsent;
const putSuggestionConsent = api.putSuggestionConsent;
const getPromptSuggestionSettings = api.getPromptSuggestionSettings;
const putPromptSuggestionSettings = api.putPromptSuggestionSettings;

import type { ErrorCode, ErrorScope } from "#lib/api/http.js";
import { ApiError, NetworkError } from "#lib/api/http.js";
import SuggestionConsentSetting from "#lib/screens/settings/SuggestionConsentSetting.svelte";
import PromptSuggestionSetting from "#lib/screens/settings/PromptSuggestionSetting.svelte";
import {
  confirmsWrite,
  readConsent,
  SUGGESTION_HARNESSES,
  type Consent,
} from "#lib/screens/settings/suggestionConsent.js";

type Harness = "pi" | "codex" | "opencode";

/** Ответ хаба в форме #183; поля меняются только явно. */
function view(harness: string, patch: Record<string, unknown> = {}) {
  return {
    harness,
    enabled: false,
    revision: 0,
    notice_version: null,
    required_notice_version: 2,
    ...patch,
  };
}

const consentResponse = (harness: string, patch: Record<string, unknown> = {}) => ({ data: view(harness, patch) });

function respondByHarness(responses: Partial<Record<Harness, () => unknown>>) {
  getSuggestionConsent.mockImplementation(async (harness: Harness) => {
    const response = responses[harness];
    if (!response) return consentResponse(harness);
    return response();
  });
}

function apiError(status: number, code: ErrorCode) {
  return new ApiError(status, code, code, "domain" as ErrorScope, "never", `c-${code}`);
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => { resolve = done; });
  return { promise, resolve };
}

function harnessRow(target: HTMLElement, harness: Harness): HTMLElement {
  const row = target.querySelector<HTMLElement>(`[data-harness="${harness}"]`);
  if (!row) throw new Error(`row ${harness} is missing`);
  return row;
}

function switchOf(row: HTMLElement): HTMLButtonElement {
  const found = row.querySelector<HTMLButtonElement>('button[role="switch"]');
  if (!found) throw new Error("switch is missing");
  return found;
}

function stateOf(row: HTMLElement): string {
  return (row.querySelector(".state")?.textContent ?? "").trim();
}

function button(row: HTMLElement, text: string): HTMLButtonElement {
  const found = [...row.querySelectorAll<HTMLButtonElement>("button")].find(
    (item) => (item.textContent ?? "").trim() === text,
  );
  if (!found) throw new Error(`button «${text}» is missing`);
  return found;
}

describe("settings/SuggestionConsentSetting", () => {
  let instance: ReturnType<typeof mount> | undefined;

  function render(): HTMLElement {
    const target = document.createElement("div");
    document.body.appendChild(target);
    instance = mount(SuggestionConsentSetting, { target });
    flushSync();
    return target;
  }

  async function ready(target: HTMLElement, harness: Harness = "pi"): Promise<HTMLButtonElement> {
    await vi.waitFor(() => {
      const control = harnessRow(target, harness).querySelector('button[role="switch"]');
      expect(control).not.toBeNull();
      expect(control!.getAttribute("aria-disabled")).toBe("false");
    });
    return switchOf(harnessRow(target, harness));
  }

  async function confirm(target: HTMLElement, harness: Harness, action: string) {
    const row = harnessRow(target, harness);
    switchOf(row).click();
    flushSync();
    button(row, action).click();
  }

  afterEach(() => {
    if (instance) void unmount(instance);
    instance = undefined;
    document.body.textContent = "";
    vi.clearAllMocks();
    getSuggestionConsent.mockReset();
    putSuggestionConsent.mockReset();
    getPromptSuggestionSettings.mockReset();
    putPromptSuggestionSettings.mockReset();
  });

  it("loads_the_three_allowlisted_harnesses_separately_and_never_the_claude_setting", async () => {
    respondByHarness({});
    const target = render();
    await vi.waitFor(() => expect(getSuggestionConsent).toHaveBeenCalledTimes(3));

    expect(getSuggestionConsent.mock.calls.map((call) => call[0]).sort()).toEqual(["codex", "opencode", "pi"]);
    expect(SUGGESTION_HARNESSES.map((entry) => entry.id)).toEqual(["pi", "codex", "opencode"]);
    for (const harness of ["pi", "codex", "opencode"] as const) {
      const control = await ready(target, harness);
      expect(control.getAttribute("aria-checked")).toBe("false");
      expect(stateOf(harnessRow(target, harness))).toBe("Выключено");
    }
    expect(getPromptSuggestionSettings).not.toHaveBeenCalled();
    expect(putPromptSuggestionSettings).not.toHaveBeenCalled();
    expect(putSuggestionConsent).not.toHaveBeenCalled();
  });

  it("shows_unknown_not_off_when_the_reply_has_a_foreign_harness", async () => {
    respondByHarness({ pi: () => consentResponse("codex") });
    const target = render();
    await ready(target, "codex");

    const pi = harnessRow(target, "pi");
    await vi.waitFor(() => expect(pi.textContent).toContain("неожиданный ответ"));
    expect(stateOf(pi)).toBe("Неизвестно");
    expect(pi.querySelector('button[role="switch"]')).toBeNull();
    expect(pi.textContent).not.toContain("Выключено");
    await ready(target, "codex");
  });

  it("treats_an_enabled_record_without_a_notice_version_as_unknown", async () => {
    respondByHarness({ pi: () => consentResponse("pi", { enabled: true, revision: 2, notice_version: null }) });
    const target = render();
    const pi = harnessRow(target, "pi");
    await vi.waitFor(() => expect(pi.textContent).toContain("неожиданный ответ"));
    expect(stateOf(pi)).toBe("Неизвестно");
    expect(pi.querySelector('button[role="switch"]')).toBeNull();
  });

  it("refuses_an_unknown_notice_version_without_claiming_off", async () => {
    respondByHarness({ pi: () => consentResponse("pi", { required_notice_version: 3 }) });
    const target = render();
    const pi = harnessRow(target, "pi");
    await vi.waitFor(() => expect(pi.textContent).toContain("не знает действующей версии"));
    expect(stateOf(pi)).toBe("Неизвестно");
    expect(pi.querySelector('button[role="switch"]')).toBeNull();
    expect(putSuggestionConsent).not.toHaveBeenCalled();
  });

  it("shows_the_unknown_state_after_a_failed_load_and_recovers_on_a_manual_check", async () => {
    let reads = 0;
    respondByHarness({
      pi: () => {
        reads += 1;
        if (reads === 1) throw new NetworkError("offline");
        return consentResponse("pi");
      },
    });
    const target = render();
    const pi = harnessRow(target, "pi");
    await vi.waitFor(() => expect(pi.textContent).toContain("нет связи с хабом"));
    expect(stateOf(pi)).toBe("Неизвестно");
    expect(pi.querySelector('button[role="switch"]')).toBeNull();

    button(pi, "Проверить состояние").click();
    flushSync();
    await ready(target);
    expect(stateOf(pi)).toBe("Выключено");
  });

  it("names_an_old_hub_without_claiming_off", async () => {
    respondByHarness({ pi: () => { throw apiError(404, "not_found"); } });
    const target = render();
    const pi = harnessRow(target, "pi");
    await vi.waitFor(() => expect(pi.textContent).toContain("не поддерживает отдельное разрешение"));
    expect(stateOf(pi)).toBe("Неизвестно");
    expect(pi.querySelector('button[role="switch"]')).toBeNull();
  });

  it("shows_the_cost_warning_and_sends_nothing_before_the_explicit_action", async () => {
    respondByHarness({});
    const target = render();
    const control = await ready(target);
    const pi = harnessRow(target, "pi");

    control.click();
    flushSync();

    expect(control.getAttribute("aria-checked")).toBe("false");
    expect(putSuggestionConsent).not.toHaveBeenCalled();
    const group = pi.querySelector('[role="group"]');
    expect(group).not.toBeNull();
    expect(group!.getAttribute("aria-label")).toBe("Включение подсказок для Pi");

    const terms = [...group!.querySelectorAll("li")].map((item) => item.textContent ?? "");
    expect(terms).toHaveLength(5);
    expect(terms[0]).toContain("отдельного запроса к модели");
    expect(terms[0]).toContain("отдельной платы нет");
    expect(terms[1]).toContain("обычные токены этого хода");
    expect(terms[1]).toContain("остаток подписки может уменьшиться");
    expect(terms[2]).toContain("Исходный ответ целиком сохраняется в истории");
    expect(terms[2]).toContain("строкой подсказки");
    expect(terms[3]).toContain("только по явному действию «Подставить»");
    expect(terms[3]).toContain("сама она не отправляется");
    expect(terms[4]).toContain("появляется в новом чате");
    expect(terms[4]).toContain("может не примениться");
    expect(terms[4]).toContain("сразу запрещает показ и подстановку");
    expect(terms[4]).toContain("может остаться в истории сессии");
    expect(terms[4]).toContain("даже после возобновления");
    expect(terms[4]).toContain("нужен новый чат");
    expect(terms[4]).not.toContain("до перезапуска");
    expect(terms.join(" ")).not.toContain("дополнительную квоту");
    expect(terms.join(" ")).not.toContain("повторить запрос сам");
    expect(group!.textContent).toContain("в черновик она попадает только по кнопке «Подставить»");
    expect(group!.textContent).toContain("Ответ может быть без подсказки");

    button(pi, "Отмена").click();
    flushSync();
    expect(pi.querySelector('[role="group"]')).toBeNull();
    expect(putSuggestionConsent).not.toHaveBeenCalled();
    expect(control.getAttribute("aria-checked")).toBe("false");
    expect(document.activeElement).toBe(control);
    expect(switchOf(pi).getAttribute("aria-label")).toBe("Подсказки для Pi");
  });

  it("enables_only_after_confirmation_with_the_seen_revision_and_notice_version", async () => {
    respondByHarness({ pi: () => consentResponse("pi", { revision: 3 }) });
    putSuggestionConsent.mockResolvedValue(
      consentResponse("pi", { enabled: true, revision: 4, notice_version: 2 }),
    );
    const target = render();
    const pi = harnessRow(target, "pi");
    await ready(target);

    await confirm(target, "pi", "Включить подсказки для Pi");
    await vi.waitFor(() => expect(putSuggestionConsent).toHaveBeenCalledOnce());

    expect(putSuggestionConsent.mock.calls[0]![0]).toBe("pi");
    expect(putSuggestionConsent.mock.calls[0]![1]).toEqual({
      enabled: true,
      expected_revision: 3,
      notice_version: 2,
    });
    expect(typeof putSuggestionConsent.mock.calls[0]![2]).toBe("string");
    expect(putSuggestionConsent.mock.calls[0]![2]).not.toBe("");
    expect(putPromptSuggestionSettings).not.toHaveBeenCalled();
    await vi.waitFor(() => expect(switchOf(pi).getAttribute("aria-checked")).toBe("true"));
    expect(stateOf(pi)).toBe("Включено");
    expect(pi.textContent).toContain("появляется в новом чате");
    expect(pi.textContent).toContain("в уже существующей сессии она может не примениться");
    expect(pi.textContent).toContain("Выключение сразу запрещает показ и подстановку");
    expect(pi.textContent).toContain("может остаться в истории сессии");
  });

  it("disables_without_a_confirmation_and_uses_a_fresh_key_per_action", async () => {
    respondByHarness({
      codex: () => consentResponse("codex", { enabled: true, revision: 7, notice_version: 2 }),
    });
    putSuggestionConsent
      .mockResolvedValueOnce(consentResponse("codex", { enabled: false, revision: 8, notice_version: 2 }))
      .mockResolvedValueOnce(consentResponse("codex", { enabled: true, revision: 9, notice_version: 2 }));
    const target = render();
    await ready(target, "codex");
    const codex = harnessRow(target, "codex");

    switchOf(codex).click();
    await vi.waitFor(() => expect(putSuggestionConsent).toHaveBeenCalledOnce());
    expect(codex.querySelector('[role="group"]')).toBeNull();
    expect(putSuggestionConsent.mock.calls[0]![1]).toEqual({ enabled: false, expected_revision: 7 });
    expect("notice_version" in (putSuggestionConsent.mock.calls[0]![1] as object)).toBe(false);
    await vi.waitFor(() => expect(switchOf(codex).getAttribute("aria-checked")).toBe("false"));

    await confirm(target, "codex", "Включить подсказки для Codex");
    await vi.waitFor(() => expect(putSuggestionConsent).toHaveBeenCalledTimes(2));
    expect(putSuggestionConsent.mock.calls[1]![1]).toEqual({
      enabled: true,
      expected_revision: 8,
      notice_version: 2,
    });
    expect(putSuggestionConsent.mock.calls[1]![2]).not.toBe(putSuggestionConsent.mock.calls[0]![2]);
    expect(putSuggestionConsent.mock.calls.every((call) => call[0] === "codex")).toBe(true);
    expect(switchOf(harnessRow(target, "pi")).getAttribute("aria-checked")).toBe("false");
  });

  it("rejects_a_save_reply_that_reports_the_opposite_value", async () => {
    respondByHarness({});
    putSuggestionConsent.mockResolvedValue(consentResponse("pi", { enabled: false, revision: 4, notice_version: 2 }));
    const target = render();
    await ready(target);
    const pi = harnessRow(target, "pi");

    await confirm(target, "pi", "Включить подсказки для Pi");

    await vi.waitFor(() => expect(pi.textContent).toContain("не подтверждено"));
    expect(stateOf(pi)).toBe("Не подтверждено");
    expect(pi.querySelector('button[role="switch"]')).toBeNull();
    expect(pi.textContent).not.toContain("появляется в новом чате");
    expect(putSuggestionConsent).toHaveBeenCalledOnce();
  });

  it("rejects_a_save_reply_with_a_stale_or_jumped_revision", async () => {
    for (const revision of [3, 5]) {
      respondByHarness({});
      putSuggestionConsent.mockResolvedValue(consentResponse("pi", { enabled: true, revision, notice_version: 2 }));
      const target = render();
      await ready(target);
      const pi = harnessRow(target, "pi");
      await confirm(target, "pi", "Включить подсказки для Pi");
      await vi.waitFor(() => expect(pi.textContent).toContain("не подтверждено"));
      expect(stateOf(pi)).toBe("Не подтверждено");
      expect(pi.querySelector('button[role="switch"]')).toBeNull();
      expect(pi.textContent).not.toContain("появляется в новом чате");
      if (instance) void unmount(instance);
      instance = undefined;
      document.body.textContent = "";
      vi.clearAllMocks();
      getSuggestionConsent.mockReset();
      putSuggestionConsent.mockReset();
    }
  });

  it("rejects_a_disable_reply_that_drops_the_persisted_notice", async () => {
    respondByHarness({
      pi: () => consentResponse("pi", { enabled: true, revision: 7, notice_version: 2 }),
    });
    putSuggestionConsent.mockResolvedValue(consentResponse("pi", { enabled: false, revision: 8, notice_version: null }));
    const target = render();
    await ready(target);
    const pi = harnessRow(target, "pi");

    switchOf(pi).click();
    await vi.waitFor(() => expect(putSuggestionConsent).toHaveBeenCalledOnce());
    await vi.waitFor(() => expect(pi.textContent).toContain("не подтверждено"));
    expect(stateOf(pi)).toBe("Не подтверждено");
    expect(pi.querySelector('button[role="switch"]')).toBeNull();
  });

  it("refetches_a_conflict_once_shows_the_persisted_value_and_never_reenables", async () => {
    let reads = 0;
    respondByHarness({
      pi: () => {
        reads += 1;
        return reads === 1
          ? consentResponse("pi", { revision: 1 })
          : consentResponse("pi", { enabled: true, revision: 2, notice_version: 2 });
      },
    });
    putSuggestionConsent.mockRejectedValue(apiError(409, "version_conflict"));
    const target = render();
    await ready(target);
    const pi = harnessRow(target, "pi");

    await confirm(target, "pi", "Включить подсказки для Pi");

    await vi.waitFor(() => expect(pi.textContent).toContain("изменили в другом месте"));
    expect(pi.textContent).toContain("Показано значение, сохранённое на хабе");
    expect(getSuggestionConsent.mock.calls.filter((call) => call[0] === "pi")).toHaveLength(2);
    expect(putSuggestionConsent).toHaveBeenCalledOnce();
    expect(switchOf(pi).getAttribute("aria-checked")).toBe("true");
    await Promise.resolve();
    expect(putSuggestionConsent).toHaveBeenCalledOnce();
  });

  it("does_not_show_a_conflict_as_known_when_the_reread_fails", async () => {
    let reads = 0;
    respondByHarness({
      pi: () => {
        reads += 1;
        if (reads === 1) return consentResponse("pi", { revision: 1 });
        throw new NetworkError("offline");
      },
    });
    putSuggestionConsent.mockRejectedValue(apiError(409, "version_conflict"));
    const target = render();
    await ready(target);
    const pi = harnessRow(target, "pi");

    await confirm(target, "pi", "Включить подсказки для Pi");

    await vi.waitFor(() => expect(pi.textContent).toContain("Перечитать не удалось"));
    expect(stateOf(pi)).toBe("Неизвестно");
    expect(pi.textContent).not.toContain("Показано значение");
    expect(pi.querySelector('button[role="switch"]')).toBeNull();
    expect(putSuggestionConsent).toHaveBeenCalledOnce();
  });

  it("handles_an_idempotency_conflict_as_unconfirmed_without_a_silent_reread", async () => {
    respondByHarness({});
    putSuggestionConsent.mockRejectedValue(apiError(409, "idempotency_conflict"));
    const target = render();
    await ready(target);
    const pi = harnessRow(target, "pi");

    await confirm(target, "pi", "Включить подсказки для Pi");

    await vi.waitFor(() => expect(pi.textContent).toContain("отклонил повтор запроса"));
    expect(stateOf(pi)).toBe("Не подтверждено");
    expect(pi.querySelector('button[role="switch"]')).toBeNull();
    expect(getSuggestionConsent.mock.calls.filter((call) => call[0] === "pi")).toHaveLength(1);
    expect(putSuggestionConsent).toHaveBeenCalledOnce();
  });

  it("keeps_an_ambiguous_save_unknown_until_a_manual_check", async () => {
    let reads = 0;
    respondByHarness({
      pi: () => {
        reads += 1;
        return reads === 1
          ? consentResponse("pi", { revision: 1 })
          : consentResponse("pi", { enabled: true, revision: 2, notice_version: 2 });
      },
    });
    putSuggestionConsent.mockRejectedValue(new NetworkError("connection dropped"));
    const target = render();
    await ready(target);
    const pi = harnessRow(target, "pi");

    await confirm(target, "pi", "Включить подсказки для Pi");

    await vi.waitFor(() => expect(pi.textContent).toContain("Состояние на хабе неизвестно"));
    expect(stateOf(pi)).toBe("Не подтверждено");
    expect(pi.querySelector('button[role="switch"]')).toBeNull();
    expect(putSuggestionConsent).toHaveBeenCalledOnce();
    expect(getSuggestionConsent.mock.calls.filter((call) => call[0] === "pi")).toHaveLength(1);

    button(pi, "Проверить состояние").click();
    flushSync();
    await ready(target);
    expect(switchOf(pi).getAttribute("aria-checked")).toBe("true");
    expect(putSuggestionConsent).toHaveBeenCalledOnce();
  });

  it("keeps_a_failed_disable_unknown_and_does_not_retry", async () => {
    respondByHarness({
      pi: () => consentResponse("pi", { enabled: true, revision: 7, notice_version: 2 }),
    });
    putSuggestionConsent.mockRejectedValue(new NetworkError("connection dropped"));
    const target = render();
    await ready(target);
    const pi = harnessRow(target, "pi");

    switchOf(pi).click();
    await vi.waitFor(() => expect(pi.textContent).toContain("Состояние на хабе неизвестно"));
    expect(stateOf(pi)).toBe("Не подтверждено");
    expect(pi.querySelector('button[role="switch"]')).toBeNull();
    expect(putSuggestionConsent).toHaveBeenCalledOnce();
    expect(getSuggestionConsent.mock.calls.filter((call) => call[0] === "pi")).toHaveLength(1);
  });

  it("sends_one_put_for_repeated_clicks_while_the_first_is_in_flight", async () => {
    respondByHarness({
      pi: () => consentResponse("pi", { enabled: true, revision: 7, notice_version: 2 }),
    });
    const reply = deferred<unknown>();
    putSuggestionConsent.mockReturnValue(reply.promise);
    const target = render();
    const control = await ready(target);
    const pi = harnessRow(target, "pi");

    control.click();
    flushSync();
    control.click();
    flushSync();
    expect(putSuggestionConsent).toHaveBeenCalledOnce();
    expect(putSuggestionConsent.mock.calls[0]![1]).toEqual({ enabled: false, expected_revision: 7 });

    reply.resolve(consentResponse("pi", { enabled: false, revision: 8, notice_version: 2 }));
    await vi.waitFor(() => expect(switchOf(pi).getAttribute("aria-checked")).toBe("false"));
    expect(putSuggestionConsent).toHaveBeenCalledOnce();
  });

  it("keeps_controls_native_buttons_for_enter_and_space", async () => {
    respondByHarness({});
    const target = render();
    const control = await ready(target);
    expect(control.tagName).toBe("BUTTON");
    expect(control.getAttribute("type")).toBe("button");

    control.click();
    flushSync();
    const actions = harnessRow(target, "pi").querySelectorAll('[role="group"] button');
    expect(actions).toHaveLength(2);
    for (const action of actions) {
      expect(action.tagName).toBe("BUTTON");
      expect(action.getAttribute("type")).toBe("button");
    }
    expect(harnessRow(target, "pi").querySelector('[role="group"] ul')).not.toBeNull();
  });

  it("ignores_a_late_load_response_after_unmount", async () => {
    let resolvePi: ((value: unknown) => void) | undefined;
    getSuggestionConsent.mockImplementation((harness: Harness) => {
      if (harness === "pi") return new Promise((resolve) => { resolvePi = resolve; });
      return Promise.resolve(consentResponse(harness));
    });
    render();
    await vi.waitFor(() => expect(getSuggestionConsent).toHaveBeenCalledTimes(3));
    void unmount(instance!);
    instance = undefined;
    expect(() =>
      resolvePi?.(consentResponse("pi", { enabled: true, revision: 5, notice_version: 2 })),
    ).not.toThrow();
    await Promise.resolve();
    await Promise.resolve();
    expect(getSuggestionConsent).toHaveBeenCalledTimes(3);
    expect(putSuggestionConsent).not.toHaveBeenCalled();
  });
});

describe("settings/PromptSuggestionSetting stays the Claude setting", () => {
  let instance: ReturnType<typeof mount> | undefined;

  afterEach(() => {
    if (instance) void unmount(instance);
    instance = undefined;
    document.body.textContent = "";
    vi.clearAllMocks();
    getSuggestionConsent.mockReset();
    putSuggestionConsent.mockReset();
    getPromptSuggestionSettings.mockReset();
    putPromptSuggestionSettings.mockReset();
  });

  it("labels_claude_code_and_uses_only_the_legacy_endpoint", async () => {
    getPromptSuggestionSettings.mockResolvedValue({ data: { enabled: true } });
    putPromptSuggestionSettings.mockResolvedValue({ data: { enabled: false } });
    const target = document.createElement("div");
    document.body.appendChild(target);
    instance = mount(PromptSuggestionSetting, { target });
    flushSync();

    await vi.waitFor(() => expect(target.querySelector('input[value="on"]')).not.toBeNull());
    expect(target.textContent).toContain("Подсказки следующего сообщения в Claude Code");
    expect(target.textContent).toContain("Только в своих сессиях Claude Code");

    target.querySelector<HTMLInputElement>('input[value="off"]')!.click();
    flushSync();
    await vi.waitFor(() => expect(putPromptSuggestionSettings).toHaveBeenCalledOnce());
    expect(putPromptSuggestionSettings.mock.calls[0]![0]).toEqual({ enabled: false });
    expect(getSuggestionConsent).not.toHaveBeenCalled();
    expect(putSuggestionConsent).not.toHaveBeenCalled();
  });
});

function consent(patch: Partial<Consent> = {}): Consent {
  return { enabled: false, revision: 0, noticeVersion: null, requiredNoticeVersion: 2, ...patch };
}

describe("suggestionConsent model", () => {
  it("enforces_the_absent_row_invariants", () => {
    expect(readConsent("pi", view("pi"))).toEqual({ ok: true, consent: consent() });
    expect(readConsent("pi", view("pi", { enabled: true, notice_version: 2 })).ok).toBe(false);
    expect(readConsent("pi", view("pi", { notice_version: 2 })).ok).toBe(false);
  });

  it("accepts_only_a_supported_notice_version_on_a_persisted_row", () => {
    expect(readConsent("pi", view("pi", { enabled: false, revision: 1 })).ok).toBe(true);
    expect(readConsent("pi", view("pi", { enabled: false, revision: 2, notice_version: 2 })).ok).toBe(true);
    expect(readConsent("pi", view("pi", { enabled: true, revision: 3, notice_version: 2 })).ok).toBe(true);
    expect(readConsent("pi", view("pi", { enabled: true, revision: 3, notice_version: 1 })).ok).toBe(false);
    expect(readConsent("pi", view("pi", { enabled: true, revision: 3, notice_version: null })).ok).toBe(false);
    expect(readConsent("pi", view("pi", { enabled: false, revision: 3, notice_version: 1 })).ok).toBe(false);
  });

  it("rejects_malformed_fields_and_foreign_harnesses", () => {
    expect(readConsent("pi", view("codex")).ok).toBe(false);
    expect(readConsent("pi", view("pi", { revision: -1 })).ok).toBe(false);
    expect(readConsent("pi", view("pi", { revision: 1.5 })).ok).toBe(false);
    expect(readConsent("pi", view("pi", { notice_version: undefined })).ok).toBe(false);
    expect(readConsent("pi", view("pi", { notice_version: 0 })).ok).toBe(false);
    expect(readConsent("pi", view("pi", { required_notice_version: 0 })).ok).toBe(false);
    expect(readConsent("pi", null).ok).toBe(false);
    expect(readConsent("pi", []).ok).toBe(false);
  });

  it("reports_a_future_notice_version_as_unsupported", () => {
    expect(readConsent("pi", view("pi", { required_notice_version: 3 }))).toEqual({
      ok: false,
      reason: "unsupported",
    });
  });

  it("confirms_only_the_exact_requested_write", () => {
    expect(confirmsWrite(consent({ enabled: true, revision: 4, noticeVersion: 2 }), {
      enabled: true,
      expectedRevision: 3,
      noticeVersion: 2,
    })).toBe(true);
    expect(confirmsWrite(consent({ enabled: false, revision: 8, noticeVersion: 2 }), {
      enabled: false,
      expectedRevision: 7,
      noticeVersion: 2,
    })).toBe(true);
    expect(confirmsWrite(consent({ enabled: false, revision: 8 }), {
      enabled: false,
      expectedRevision: 7,
      noticeVersion: null,
    })).toBe(true);

    expect(confirmsWrite(consent({ enabled: false, revision: 4, noticeVersion: 2 }), {
      enabled: true,
      expectedRevision: 3,
      noticeVersion: 2,
    })).toBe(false);
    expect(confirmsWrite(consent({ enabled: true, revision: 3, noticeVersion: 2 }), {
      enabled: true,
      expectedRevision: 3,
      noticeVersion: 2,
    })).toBe(false);
    expect(confirmsWrite(consent({ enabled: true, revision: 5, noticeVersion: 2 }), {
      enabled: true,
      expectedRevision: 3,
      noticeVersion: 2,
    })).toBe(false);
    expect(confirmsWrite(consent({ enabled: true, revision: 4, noticeVersion: 2 }), {
      enabled: true,
      expectedRevision: Number.MAX_SAFE_INTEGER,
      noticeVersion: 2,
    })).toBe(false);
    expect(confirmsWrite(consent({ enabled: false, revision: 8, noticeVersion: 2 }), {
      enabled: false,
      expectedRevision: 7,
      noticeVersion: 2,
    })).toBe(true);
    expect(confirmsWrite(consent({ enabled: false, revision: 8, noticeVersion: null }), {
      enabled: false,
      expectedRevision: 7,
      noticeVersion: 2,
    })).toBe(false);
  });
});
