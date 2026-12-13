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
import { readConsent, SUGGESTION_HARNESSES } from "#lib/screens/settings/suggestionConsent.js";

type Harness = "pi" | "codex" | "opencode";

/** Ответ хаба в форме #189; поля меняются только явно. */
function view(harness: string, patch: Record<string, unknown> = {}) {
  return {
    harness,
    enabled: false,
    revision: 0,
    notice_version: null,
    required_notice_version: 1,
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

function conflict() {
  return new ApiError(409, "version_conflict" as ErrorCode, "Consent changed", "domain" as ErrorScope, "never", "c-conflict");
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

  async function ready(target: HTMLElement, harness: Harness = "pi") {
    await vi.waitFor(() => expect(switchOf(harnessRow(target, harness)).getAttribute("aria-disabled")).toBe("false"));
  }

  afterEach(() => {
    if (instance) void unmount(instance);
    instance = undefined;
    document.body.textContent = "";
    vi.clearAllMocks();
  });

  it("loads_the_three_allowlisted_harnesses_separately_and_never_the_claude_setting", async () => {
    respondByHarness({});
    const target = render();
    await vi.waitFor(() => expect(getSuggestionConsent).toHaveBeenCalledTimes(3));

    expect(getSuggestionConsent.mock.calls.map((call) => call[0]).sort()).toEqual(["codex", "opencode", "pi"]);
    expect(SUGGESTION_HARNESSES.map((entry) => entry.id)).toEqual(["pi", "codex", "opencode"]);
    for (const harness of ["pi", "codex", "opencode"] as const) {
      await ready(target, harness);
      const row = harnessRow(target, harness);
      expect(switchOf(row).getAttribute("aria-checked")).toBe("false");
      expect(row.textContent).toContain("Выключено");
    }
    expect(getPromptSuggestionSettings).not.toHaveBeenCalled();
    expect(putPromptSuggestionSettings).not.toHaveBeenCalled();
    expect(putSuggestionConsent).not.toHaveBeenCalled();
  });

  it("fails_closed_on_a_mismatched_harness_without_touching_the_other_rows", async () => {
    respondByHarness({ pi: () => consentResponse("codex") });
    const target = render();
    await ready(target, "codex");

    const pi = harnessRow(target, "pi");
    await vi.waitFor(() => expect(pi.textContent).toContain("неожиданный ответ"));
    expect(switchOf(pi).getAttribute("aria-disabled")).toBe("true");
    expect(switchOf(pi).getAttribute("aria-checked")).toBe("false");
    expect(switchOf(harnessRow(target, "codex")).getAttribute("aria-disabled")).toBe("false");
  });

  it("fails_closed_on_an_enabled_record_without_a_notice_version", async () => {
    respondByHarness({ pi: () => consentResponse("pi", { enabled: true, revision: 2, notice_version: null }) });
    const target = render();
    await vi.waitFor(() => expect(harnessRow(target, "pi").textContent).toContain("неожиданный ответ"));
    expect(switchOf(harnessRow(target, "pi")).getAttribute("aria-checked")).toBe("false");
  });

  it("fails_closed_on_an_unknown_notice_version_and_refuses_to_enable", async () => {
    respondByHarness({ pi: () => consentResponse("pi", { required_notice_version: 2 }) });
    const target = render();
    const pi = harnessRow(target, "pi");
    await vi.waitFor(() => expect(pi.textContent).toContain("не знает действующей версии"));
    const control = switchOf(pi);
    expect(control.getAttribute("aria-disabled")).toBe("true");
    control.click();
    flushSync();
    expect(putSuggestionConsent).not.toHaveBeenCalled();
    expect(pi.textContent).not.toContain("Включить подсказки для Pi?");
  });

  it("falls_back_to_disabled_with_a_reason_when_the_hub_is_unreachable", async () => {
    respondByHarness({ pi: () => { throw new NetworkError("offline"); } });
    const target = render();
    const pi = harnessRow(target, "pi");
    await vi.waitFor(() => expect(pi.textContent).toContain("нет связи с хабом"));
    expect(switchOf(pi).getAttribute("aria-disabled")).toBe("true");
    expect(switchOf(pi).getAttribute("aria-checked")).toBe("false");
    expect(button(pi, "Повторить").tagName).toBe("BUTTON");
  });

  it("names_an_old_hub_instead_of_a_network_failure", async () => {
    respondByHarness({
      pi: () => { throw new ApiError(404, "not_found" as ErrorCode, "Not found", "transport" as ErrorScope, "never", "c-404"); },
    });
    const target = render();
    const pi = harnessRow(target, "pi");
    await vi.waitFor(() => expect(pi.textContent).toContain("не поддерживает отдельное разрешение"));
    expect(switchOf(pi).getAttribute("aria-disabled")).toBe("true");
  });

  it("shows_the_full_cost_warning_and_sends_nothing_before_the_explicit_action", async () => {
    respondByHarness({});
    const target = render();
    await ready(target);
    const pi = harnessRow(target, "pi");
    const control = switchOf(pi);

    control.click();
    flushSync();

    expect(control.getAttribute("aria-checked")).toBe("false");
    expect(putSuggestionConsent).not.toHaveBeenCalled();
    const group = pi.querySelector('[role="group"]');
    expect(group).not.toBeNull();
    expect(group!.getAttribute("aria-label")).toBe("Включение подсказок для Pi");
    const terms = [...group!.querySelectorAll("li")].map((item) => item.textContent ?? "");
    expect(terms).toHaveLength(8);
    expect(terms[0]).toContain("контекстом этого разговора");
    expect(terms[1]).toContain("дополнительную квоту подписки Pi");
    expect(terms[2]).toContain("повторить запрос внутри себя");
    expect(terms[3]).toContain("Отмена скрывает подсказку");
    expect(terms[4]).toContain("оплатой за каждый запрос");
    expect(terms[5]).toContain("никогда не отправляется сама");
    expect(terms[6]).toContain("низком остатке квоты");
    expect(terms[7]).toContain("ошибок подряд");
    expect(group!.textContent).toContain("не гарантирует, что открытая сессия поддерживает подсказки");
    expect(group!.textContent).toContain("низком остатке квоты");

    button(pi, "Отмена").click();
    flushSync();
    expect(pi.querySelector('[role="group"]')).toBeNull();
    expect(putSuggestionConsent).not.toHaveBeenCalled();
    expect(control.getAttribute("aria-checked")).toBe("false");
    expect(document.activeElement).toBe(control);
    expect(rowTitle(target, "pi")).toBe("Подсказки для Pi");
  });

  function rowTitle(target: HTMLElement, harness: Harness): string {
    return switchOf(harnessRow(target, harness)).getAttribute("aria-label") ?? "";
  }

  it("enables_only_after_confirmation_with_the_seen_revision_and_notice_version", async () => {
    respondByHarness({ pi: () => consentResponse("pi", { revision: 3 }) });
    putSuggestionConsent.mockResolvedValue(
      consentResponse("pi", { enabled: true, revision: 4, notice_version: 1 }),
    );
    const target = render();
    await ready(target);
    const pi = harnessRow(target, "pi");

    switchOf(pi).click();
    flushSync();
    button(pi, "Включить подсказки для Pi").click();
    await vi.waitFor(() => expect(putSuggestionConsent).toHaveBeenCalledOnce());

    expect(putSuggestionConsent.mock.calls[0]![0]).toBe("pi");
    expect(putSuggestionConsent.mock.calls[0]![1]).toEqual({
      enabled: true,
      expected_revision: 3,
      notice_version: 1,
    });
    expect(typeof putSuggestionConsent.mock.calls[0]![2]).toBe("string");
    expect(putSuggestionConsent.mock.calls[0]![2]).not.toBe("");
    expect(putPromptSuggestionSettings).not.toHaveBeenCalled();
    await vi.waitFor(() => expect(switchOf(pi).getAttribute("aria-checked")).toBe("true"));
    expect(pi.textContent).toContain("Разрешение сохранено");
    expect(pi.textContent).toContain("не доказывает, что открытая сессия поддерживает");
    expect(pi.querySelector('[role="group"]')).toBeNull();
  });

  it("disables_without_a_confirmation_and_sends_a_fresh_key_for_every_explicit_action", async () => {
    respondByHarness({
      codex: () => consentResponse("codex", { enabled: true, revision: 7, notice_version: 1 }),
    });
    putSuggestionConsent
      .mockResolvedValueOnce(consentResponse("codex", { enabled: false, revision: 8, notice_version: 1 }))
      .mockResolvedValueOnce(consentResponse("codex", { enabled: true, revision: 9, notice_version: 1 }));
    const target = render();
    await ready(target, "codex");
    const codex = harnessRow(target, "codex");

    switchOf(codex).click();
    await vi.waitFor(() => expect(putSuggestionConsent).toHaveBeenCalledOnce());
    expect(codex.querySelector('[role="group"]')).toBeNull();
    expect(putSuggestionConsent.mock.calls[0]![1]).toEqual({ enabled: false, expected_revision: 7 });
    expect("notice_version" in (putSuggestionConsent.mock.calls[0]![1] as object)).toBe(false);
    await vi.waitFor(() => expect(switchOf(codex).getAttribute("aria-checked")).toBe("false"));

    switchOf(codex).click();
    flushSync();
    button(codex, "Включить подсказки для Codex").click();
    await vi.waitFor(() => expect(putSuggestionConsent).toHaveBeenCalledTimes(2));
    expect(putSuggestionConsent.mock.calls[1]![1]).toEqual({
      enabled: true,
      expected_revision: 8,
      notice_version: 1,
    });
    expect(putSuggestionConsent.mock.calls[1]![2]).not.toBe(putSuggestionConsent.mock.calls[0]![2]);
    expect(putSuggestionConsent.mock.calls.every((call) => call[0] === "codex")).toBe(true);
    expect(switchOf(harnessRow(target, "pi")).getAttribute("aria-checked")).toBe("false");
  });

  it("fails_closed_when_the_save_response_does_not_match_the_harness", async () => {
    respondByHarness({});
    putSuggestionConsent.mockResolvedValue(consentResponse("codex", { enabled: true, revision: 2, notice_version: 1 }));
    const target = render();
    await ready(target);
    const pi = harnessRow(target, "pi");

    switchOf(pi).click();
    flushSync();
    button(pi, "Включить подсказки для Pi").click();

    await vi.waitFor(() => expect(pi.textContent).toContain("не подтвердил сохранение"));
    expect(switchOf(pi).getAttribute("aria-checked")).toBe("false");
    expect(pi.textContent).not.toContain("Разрешение сохранено");
  });

  it("refetches_after_a_stale_revision_explains_it_and_never_reenables_silently", async () => {
    let reads = 0;
    respondByHarness({
      pi: () => {
        reads += 1;
        return reads === 1
          ? consentResponse("pi", { revision: 1 })
          : consentResponse("pi", { enabled: true, revision: 2, notice_version: 1 });
      },
    });
    putSuggestionConsent.mockRejectedValue(conflict());
    const target = render();
    await ready(target);
    const pi = harnessRow(target, "pi");

    switchOf(pi).click();
    flushSync();
    button(pi, "Включить подсказки для Pi").click();

    await vi.waitFor(() => expect(pi.textContent).toContain("изменили в другом месте"));
    expect(getSuggestionConsent.mock.calls.filter((call) => call[0] === "pi")).toHaveLength(2);
    expect(putSuggestionConsent).toHaveBeenCalledOnce();
    expect(switchOf(pi).getAttribute("aria-checked")).toBe("true");
    await Promise.resolve();
    expect(putSuggestionConsent).toHaveBeenCalledOnce();
  });

  it("leaves_the_confirmed_state_and_names_an_unknown_outcome_after_a_network_failure", async () => {
    respondByHarness({});
    putSuggestionConsent.mockRejectedValue(new NetworkError("connection dropped"));
    const target = render();
    await ready(target);
    const pi = harnessRow(target, "pi");

    switchOf(pi).click();
    flushSync();
    button(pi, "Включить подсказки для Pi").click();

    await vi.waitFor(() => expect(pi.textContent).toContain("Состояние на хабе неизвестно"));
    expect(switchOf(pi).getAttribute("aria-checked")).toBe("false");
    expect(putSuggestionConsent).toHaveBeenCalledOnce();
    expect(getSuggestionConsent.mock.calls.filter((call) => call[0] === "pi")).toHaveLength(1);
    expect(button(pi, "Проверить состояние").tagName).toBe("BUTTON");
  });

  it("keeps_controls_native_buttons_for_enter_and_space", async () => {
    respondByHarness({});
    const target = render();
    await ready(target);
    const control = switchOf(harnessRow(target, "pi"));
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
      resolvePi?.(consentResponse("pi", { enabled: true, revision: 5, notice_version: 1 })),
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

describe("suggestionConsent model", () => {
  it("accepts_only_the_contract_of_its_own_harness", () => {
    expect(readConsent("pi", view("pi"))).toEqual({
      ok: true,
      consent: { enabled: false, revision: 0, noticeVersion: null, requiredNoticeVersion: 1 },
    });
    expect(readConsent("pi", view("codex")).ok).toBe(false);
    expect(readConsent("pi", view("pi", { revision: -1 })).ok).toBe(false);
    expect(readConsent("pi", view("pi", { revision: 1.5 })).ok).toBe(false);
    expect(readConsent("pi", view("pi", { notice_version: undefined })).ok).toBe(false);
    expect(readConsent("pi", view("pi", { required_notice_version: 0 })).ok).toBe(false);
    expect(readConsent("pi", view("pi", { notice_version: 0 })).ok).toBe(false);
    expect(readConsent("pi", view("pi", { required_notice_version: 2 })).ok).toBe(false);
    expect(readConsent("pi", null).ok).toBe(false);
    expect(readConsent("pi", []).ok).toBe(false);
    expect(readConsent("pi", view("pi", { enabled: true, notice_version: 1 })).ok).toBe(true);
  });
});
