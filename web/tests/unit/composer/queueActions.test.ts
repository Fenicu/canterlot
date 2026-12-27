import { describe, it, expect, vi } from "vitest";
import { SvelteMap } from "svelte/reactivity";
import {
  cancelInput,
  retryAsNew,
  returnToDraft,
} from "#lib/timeline/QueueActions.js";
import { bindReturned } from "#lib/composer/returned.js";
import { freshInput, type InputView } from "#lib/stores/inputs.js";
import type { OpJournal, Op } from "#lib/ops/journal.js";
import type { ChatStore } from "#lib/stores/chat.svelte.js";
import type { DraftStore } from "#lib/drafts/store.js";

describe("timeline/QueueActions", () => {
  it("cancel_outcomes_requested_and_lost_follow_delivery_d3", async () => {
    const input: InputView = freshInput("k1", "Текст для отмены", Date.now());
    input.id = "inp-uuid-1";
    input.state = "queued";

    // 1. Hub returns "cancelled" -> outcome 'cancelled', state becomes 'cancelled'
    const resCancelled = await cancelInput(input, {
      clientCancel: async () => ({ data: "cancelled" }),
    });
    expect(resCancelled).toBe("cancelled");
    expect(input.state).toBe("cancelled");
    expect(input.placement).toBe("none");

    // 2. Hub returns { cancel_requested: { cancel_command_id: 'cmd-1' } } -> outcome 'requested', flag set
    const input2: InputView = freshInput("k2", "Второй ввод", Date.now());
    input2.id = "inp-uuid-2";
    input2.state = "on_machine";
    const resRequested = await cancelInput(input2, {
      clientCancel: async () => ({
        data: { cancel_requested: { cancel_command_id: "cmd-1" } },
      }),
    });
    expect(resRequested).toBe("requested");
    expect(input2.cancelRequested).toBe(true);

    // 3. Hub returns { too_late: { state: 'transmitting' } } -> outcome 'lost'
    const input3: InputView = freshInput("k3", "Третий ввод", Date.now());
    input3.id = "inp-uuid-3";
    input3.state = "transmitting";
    const resLost = await cancelInput(input3, {
      clientCancel: async () => ({
        data: { too_late: { state: "transmitting" } },
      }),
    });
    expect(resLost).toBe("lost");
  });

  it("retry_as_new_uses_a_new_key_and_sends_retry_of_after_confirm", async () => {
    const attachment = {
      attachment_id: "att-1",
      name: "отчёт.pdf",
      mime: "application/pdf",
      size: 10,
      sha256: "",
      image: false,
    };
    const unconfirmedInput: InputView = freshInput(
      "orig-key",
      "Неподтверждённый текст",
      Date.now(),
      [attachment],
    );
    unconfirmedInput.id = "inp-unconfirmed-id";
    unconfirmedInput.state = "acceptance_unconfirmed";

    interface SubmitPayload {
      content?: Array<{ text?: string }>;
      retry_of?: string;
      attachment_ids?: string[];
    }

    const captured = {
      body: null as SubmitPayload | null,
      key: undefined as string | undefined,
    };

    const opsMock = {
      begin: vi.fn(async (kind: string, body: unknown, opts: unknown) => {
        captured.body = body as SubmitPayload;
        captured.key = (opts as { key?: string })?.key;
        return { key: captured.key ?? crypto.randomUUID() } as Op;
      }),
      run: vi.fn(async () => undefined),
    } as unknown as OpJournal;

    const chatMock = {
      inputs: new SvelteMap<string, InputView>([["orig-key", unconfirmedInput]]),
    };

    // 1. User cancels confirm -> does not send
    const confirmDeclined = vi.fn(async () => false);
    await retryAsNew(unconfirmedInput, {
      ops: opsMock,
      chat: chatMock as unknown as ChatStore,
      conversationId: "conv-1",
      confirm: confirmDeclined,
    });

    expect(confirmDeclined).toHaveBeenCalled();
    expect(opsMock.begin).not.toHaveBeenCalled();

    // 2. User confirms -> sends with new key and retry_of
    const confirmAccepted = vi.fn(async () => true);
    await retryAsNew(unconfirmedInput, {
      ops: opsMock,
      chat: chatMock as unknown as ChatStore,
      conversationId: "conv-1",
      confirm: confirmAccepted,
    });

    expect(confirmAccepted).toHaveBeenCalled();
    expect(opsMock.begin).toHaveBeenCalled();
    expect(captured.key).toBeDefined();
    expect(captured.key).not.toBe("orig-key"); // New idempotency key!
    expect(captured.body?.retry_of).toBe("inp-unconfirmed-id"); // Points to unconfirmed input
    expect(captured.body?.content?.[0]?.text).toBe("Неподтверждённый текст");
    expect(captured.body?.attachment_ids).toEqual(["att-1"]);

    // Local item placed in chat.inputs
    expect(chatMock.inputs.has(captured.key!)).toBe(true);
    expect(chatMock.inputs.get(captured.key!)?.retryOf).toBe(
      "inp-unconfirmed-id",
    );
    expect(chatMock.inputs.get(captured.key!)?.attachments).toEqual([attachment]);
  });

  it("retry_as_new_leaves_no_local_bubble_when_the_device_store_refuses", async () => {
    const unconfirmed = freshInput("orig-key", "Неподтверждённый текст", Date.now());
    unconfirmed.id = "inp-unconfirmed-id";
    unconfirmed.state = "acceptance_unconfirmed";
    const inputs = new SvelteMap<string, InputView>([["orig-key", unconfirmed]]);
    const chatMock = {
      inputs,
      discardLocal: (key: string) => {
        inputs.delete(key);
      },
    };
    // Квота или закрытое хранилище: операции в журнале нет, отправлять и подтверждать нечего.
    const opsMock = {
      begin: vi.fn(async () => {
        throw new Error("QuotaExceededError");
      }),
      run: vi.fn(async () => undefined),
    } as unknown as OpJournal;

    await expect(
      retryAsNew(unconfirmed, {
        ops: opsMock,
        chat: chatMock as unknown as ChatStore,
        conversationId: "conv-1",
        confirm: async () => true,
      }),
    ).rejects.toThrow("Не удалось сохранить на устройстве");
    expect([...inputs.keys()]).toEqual(["orig-key"]);
    expect(opsMock.run).not.toHaveBeenCalled();
  });

  it.each([
    "queued",
    "dispatched",
    "on_machine",
    "transmitting",
    "accepted",
    "cancelled",
    "rejected",
    "unknown",
    "saving",
  ] as const)("retry_as_new_does_nothing_when_the_authoritative_input_is_%s", async (state) => {
    const input = freshInput("orig-key", "Текст", Date.now());
    input.id = "inp-1";
    input.state = state;
    const inputs = new SvelteMap<string, InputView>([["orig-key", input]]);
    const begin = vi.fn(async () => ({ key: "new-key" }) as Op);
    const run = vi.fn(async () => undefined);
    const confirm = vi.fn(async () => true);
    const chatMock = {
      inputs,
      discardLocal: (key: string) => {
        inputs.delete(key);
      },
    };
    await retryAsNew(input, {
      ops: { begin, run } as unknown as OpJournal,
      chat: chatMock as unknown as ChatStore,
      conversationId: "conv-1",
      confirm,
    });
    expect(confirm).not.toHaveBeenCalled();
    expect(begin).not.toHaveBeenCalled();
    expect(run).not.toHaveBeenCalled();
    expect([...inputs.keys()]).toEqual(["orig-key"]);
  });

  it.each([
    ["stale accepted snapshot with dispatched latest", "acceptance_unconfirmed", "dispatched"],
    ["stale accepted snapshot with on_machine latest", "acceptance_unconfirmed", "on_machine"],
    ["stale accepted snapshot with transmitting latest", "acceptance_unconfirmed", "transmitting"],
    ["stale accepted snapshot with unknown latest", "acceptance_unconfirmed", "unknown"],
  ] as const)("retry_as_new_ignores_%s", async (_label, passedState, latestState) => {
    const passed = freshInput("orig-key", "Устаревший текст", Date.now());
    passed.id = "inp-1";
    passed.state = passedState;
    const latest = freshInput("orig-key", "Актуальный текст", Date.now());
    latest.id = "inp-1";
    latest.state = latestState;
    const inputs = new SvelteMap<string, InputView>([["orig-key", latest]]);
    const begin = vi.fn(async () => ({ key: "new-key" }) as Op);
    const run = vi.fn(async () => undefined);
    const confirm = vi.fn(async () => true);
    await retryAsNew(passed, {
      ops: { begin, run } as unknown as OpJournal,
      chat: {
        inputs,
        discardLocal: (key: string) => {
          inputs.delete(key);
        },
      } as unknown as ChatStore,
      conversationId: "conv-1",
      confirm,
    });
    expect(confirm).not.toHaveBeenCalled();
    expect(begin).not.toHaveBeenCalled();
    expect(run).not.toHaveBeenCalled();
    expect([...inputs.keys()]).toEqual(["orig-key"]);
  });

  it("retry_as_new_does_nothing_when_the_authoritative_input_is_missing_or_foreign", async () => {
    const foreign = freshInput("foreign-key", "Чужой текст", Date.now());
    foreign.id = "inp-foreign";
    foreign.state = "acceptance_unconfirmed";
    for (const entries of [
      [] as [string, InputView][],
      [["foreign-key", foreign]] as [string, InputView][],
    ]) {
      const passed = freshInput("orig-key", "Текст", Date.now());
      passed.id = "inp-1";
      passed.state = "acceptance_unconfirmed";
      const inputs = new SvelteMap<string, InputView>(entries);
      const begin = vi.fn(async () => ({ key: "new-key" }) as Op);
      const run = vi.fn(async () => undefined);
      const confirm = vi.fn(async () => true);
      await retryAsNew(passed, {
        ops: { begin, run } as unknown as OpJournal,
        chat: {
          inputs,
          discardLocal: (key: string) => {
            inputs.delete(key);
          },
        } as unknown as ChatStore,
        conversationId: "conv-1",
        confirm,
      });
      expect(confirm).not.toHaveBeenCalled();
      expect(begin).not.toHaveBeenCalled();
      expect(run).not.toHaveBeenCalled();
      expect([...inputs.keys()]).toEqual(entries.map(([key]) => key));
    }
  });

  it.each([
    "dispatched",
    "on_machine",
    "transmitting",
    "accepted",
    "cancelled",
    "rejected",
    "unknown",
  ] as const)("retry_as_new_revalidates_the_latest_input_after_confirmation_is_%s", async (state) => {
    const input = freshInput("orig-key", "Неподтверждённый текст", Date.now());
    input.id = "inp-1";
    input.state = "acceptance_unconfirmed";
    const inputs = new SvelteMap<string, InputView>([["orig-key", input]]);
    const begin = vi.fn(async () => ({ key: "new-key" }) as Op);
    const run = vi.fn(async () => undefined);
    const latest = input;
    const confirm = vi.fn(async () => {
      latest.state = state;
      return true;
    });
    await retryAsNew(input, {
      ops: { begin, run } as unknown as OpJournal,
      chat: {
        inputs,
        discardLocal: (key: string) => {
          inputs.delete(key);
        },
      } as unknown as ChatStore,
      conversationId: "conv-1",
      confirm,
    });
    expect(confirm).toHaveBeenCalledTimes(1);
    expect(begin).not.toHaveBeenCalled();
    expect(run).not.toHaveBeenCalled();
    expect([...inputs.keys()]).toEqual(["orig-key"]);
    expect(inputs.get("orig-key")!.state).toBe(state);
  });

  it("retry_as_new_revalidates_a_replaced_latest_input_after_confirmation", async () => {
    const input = freshInput("orig-key", "Неподтверждённый текст", Date.now());
    input.id = "inp-1";
    input.state = "acceptance_unconfirmed";
    const inputs = new SvelteMap<string, InputView>([["orig-key", input]]);
    const begin = vi.fn(async () => ({ key: "new-key" }) as Op);
    const run = vi.fn(async () => undefined);
    const confirm = vi.fn(async () => {
      inputs.set("orig-key", {
        ...input,
        state: "on_machine",
      });
      return true;
    });
    await retryAsNew(input, {
      ops: { begin, run } as unknown as OpJournal,
      chat: {
        inputs,
        discardLocal: (key: string) => {
          inputs.delete(key);
        },
      } as unknown as ChatStore,
      conversationId: "conv-1",
      confirm,
    });
    expect(confirm).toHaveBeenCalledTimes(1);
    expect(begin).not.toHaveBeenCalled();
    expect(run).not.toHaveBeenCalled();
    expect([...inputs.keys()]).toEqual(["orig-key"]);
    expect(inputs.get("orig-key")!.state).toBe("on_machine");
  });

  it("retry_as_new_rejects_in_place_id_retargeting_during_confirmation", async () => {
    const input = freshInput("orig-key", "Неподтверждённый текст", Date.now());
    input.id = "inp-1";
    input.state = "acceptance_unconfirmed";
    const inputs = new SvelteMap<string, InputView>([["orig-key", input]]);
    const begin = vi.fn(async () => ({ key: "new-key" }) as Op);
    const run = vi.fn(async () => undefined);
    const confirm = vi.fn(async () => {
      const current = inputs.get("orig-key")!;
      current.id = "inp-2";
      expect(current.state).toBe("acceptance_unconfirmed");
      return true;
    });
    await retryAsNew(input, {
      ops: { begin, run } as unknown as OpJournal,
      chat: {
        inputs,
        discardLocal: (key: string) => {
          inputs.delete(key);
        },
      } as unknown as ChatStore,
      conversationId: "conv-1",
      confirm,
    });
    expect(confirm).toHaveBeenCalledTimes(1);
    expect(begin).not.toHaveBeenCalled();
    expect(run).not.toHaveBeenCalled();
    expect([...inputs.keys()]).toEqual(["orig-key"]);
    expect(inputs.get("orig-key")!.id).toBe("inp-2");
    expect(inputs.get("orig-key")!.state).toBe("acceptance_unconfirmed");
  });

  it("retry_as_new_runs_once_with_the_latest_input_after_confirmation", async () => {
    const input = freshInput("orig-key", "Старый текст", Date.now());
    input.id = "inp-1";
    input.state = "acceptance_unconfirmed";
    const attachment = {
      attachment_id: "att-2",
      name: "файл.txt",
      mime: "text/plain",
      size: 4,
      sha256: "",
      image: false,
    };
    const current = {
      ...input,
      text: "Свежий текст",
    };
    const inputs = new SvelteMap<string, InputView>([["orig-key", current]]);
    const captured: { key?: string; body?: unknown } = {};
    const begin = vi.fn(async (_kind: string, body: unknown, opts: { key?: string }) => {
      captured.key = opts.key;
      captured.body = body;
      return { key: opts.key ?? "new-key" } as Op;
    });
    const run = vi.fn(async () => undefined);
    const confirm = vi.fn(async () => {
      inputs.set("orig-key", {
        ...inputs.get("orig-key")!,
        text: "Актуальный текст",
        attachments: [attachment],
      });
      return true;
    });
    await retryAsNew(input, {
      ops: { begin, run } as unknown as OpJournal,
      chat: {
        inputs,
        discardLocal: (key: string) => {
          inputs.delete(key);
        },
      } as unknown as ChatStore,
      conversationId: "conv-1",
      confirm,
    });
    expect(confirm).toHaveBeenCalledTimes(1);
    expect(begin).toHaveBeenCalledTimes(1);
    expect(run).toHaveBeenCalledTimes(1);
    expect(captured.key).toEqual(expect.any(String));
    expect(captured.key).not.toBe("orig-key");
    expect(captured.body).toMatchObject({
      content: [{ type: "text", text: "Актуальный текст" }],
      attachment_ids: ["att-2"],
      retry_of: "inp-1",
    });
    expect([...inputs.keys()].sort()).toEqual(["orig-key", captured.key!].sort());
    expect(inputs.get(captured.key!)?.retryOf).toBe("inp-1");
    expect(inputs.get(captured.key!)?.attachments).toEqual([attachment]);
  });

  it("return_to_draft_keeps_the_typed_text_and_the_files_in_the_mounted_composer", async () => {
    const attachment = {
      attachment_id: "att-1",
      name: "отчёт.pdf",
      mime: "application/pdf",
      size: 10,
      sha256: "",
      image: false,
    };
    const rejected = freshInput("rej-key", "Отклонённый текст", 1, [attachment]);
    const remove = vi.fn();
    const chatMock = {
      inputs: new SvelteMap<string, InputView>([["rej-key", rejected]]),
      timeline: { remove },
    };
    const take = vi.fn();
    const stop = bindReturned("conv-1", take);

    await returnToDraft(rejected, {
      drafts: {} as DraftStore,
      conversationId: "conv-1",
      chat: chatMock as unknown as ChatStore,
    });
    stop();

    expect(take).toHaveBeenCalledWith({
      text: "Отклонённый текст",
      attachments: [{ id: "att-1", name: "отчёт.pdf", size: 10 }],
    });
    expect(chatMock.inputs.has("rej-key")).toBe(false);
    expect(remove).toHaveBeenCalledWith("input:rej-key");
  });

  it("return_to_draft_without_a_composer_prepends_to_the_draft", async () => {
    const rejected = freshInput("rej-key", "Отклонённый текст", 1);
    const chatMock = {
      inputs: new SvelteMap<string, InputView>([["rej-key", rejected]]),
      timeline: { remove: vi.fn() },
    };
    const drafts = {
      prepend: vi.fn(async () => undefined),
    } as unknown as DraftStore;

    await returnToDraft(rejected, {
      drafts,
      conversationId: "conv-1",
      chat: chatMock as unknown as ChatStore,
    });

    expect(drafts.prepend).toHaveBeenCalledWith(
      "conv-1",
      "Отклонённый текст",
      [],
    );
  });
});

describe("timeline/QueueActions sendNow", () => {
  it("send_now_posts_to_the_running_turn_and_maps_refusal_reasons", async () => {
    const { sendNow, sendNowCaption } = await import("#lib/timeline/QueueActions.js");
    const { ApiError } = await import("#lib/api/http.js");
    const input: InputView = freshInput("k1", "В ход", Date.now());
    input.id = "inp-uuid-1";
    input.state = "queued";

    const posted: Array<[string, string, string]> = [];
    const res = await sendNow(input, "conv-1", {
      clientSendNow: async (conv, id, key) => {
        posted.push([conv, id, key]);
        return { data: { requested: {} } };
      },
    });
    expect(res).toBe("requested");
    expect(posted).toHaveLength(1);
    expect(posted[0]![0]).toBe("conv-1");
    expect(posted[0]![1]).toBe("inp-uuid-1");

    const refused = await sendNow(input, "conv-1", {
      clientSendNow: async () => {
        throw new ApiError(400, "invalid_request", "Некорректный запрос", "browser", "never", "c", {
          reason: "request_open",
        });
      },
    });
    expect(refused).toEqual({ reason: "request_open" });
    expect(sendNowCaption("request_open")).toBe("Дождитесь ответа на запрос");
    expect(sendNowCaption("compacting")).toBe("Дождитесь конца сжатия");
    expect(sendNowCaption("no_running_turn")).toBe("Ход уже кончился: сообщение уйдёт следующим");
    expect(sendNowCaption("capability_missing")).toBeNull();

    // Переключение в «только чтение» нечем применить: хаб отвечает кодом, без details.reason.
    const unsandboxed = await sendNow(input, "conv-2", {
      clientSendNow: async () => {
        throw new ApiError(409, "codex_sandbox_unavailable", "Конфликт", "browser", "never", "c");
      },
    });
    expect(unsandboxed).toEqual({ reason: "codex_sandbox_unavailable" });
    expect(sendNowCaption("codex_sandbox_unavailable")).toBe(
      "Песочница Codex недоступна: выберите другой режим разрешений",
    );

    const idless: InputView = freshInput("k2", "Черновик", Date.now());
    expect(await sendNow(idless, "conv-1")).toBe("noop");
  });
});

describe("timeline/QueueActions editInput", () => {
  it("edit_posts_text_attachments_and_revision_and_maps_refusals", async () => {
    const { editInput, editInputCaption } = await import("#lib/timeline/QueueActions.js");
    const { ApiError } = await import("#lib/api/http.js");
    const input: InputView = freshInput("k1", "Старый текст", Date.now());
    input.id = "inp-uuid-1";
    input.state = "queued";
    input.revision = 2;

    const posted: Array<{ text: string; attachment_ids: string[]; expected_revision: number }> = [];
    const res = await editInput(input, "conv-1", "Новый текст", ["a1"], 2, {
      clientEditInput: async (_conv, _id, body) => {
        posted.push(body);
        return { data: { input_id: "inp-uuid-1", revision: 3 } };
      },
    });
    expect(res).toBe("saved");
    expect(posted).toHaveLength(1);
    expect(posted[0]).toEqual({ text: "Новый текст", attachment_ids: ["a1"], expected_revision: 2 });

    const stale = await editInput(input, "conv-1", "Поздно", [], 1, {
      clientEditInput: async () => {
        throw new ApiError(400, "invalid_request", "Некорректный запрос", "browser", "never", "c", {
          reason: "revision_conflict",
        });
      },
    });
    expect(stale).toEqual({ reason: "revision_conflict" });
    expect(editInputCaption("revision_conflict")).toBe("Сообщение уже изменено в другом месте");
    expect(editInputCaption("input_not_queued")).toBe("Сообщение уже ушло, править поздно");
    expect(editInputCaption("steer_in_flight")).toBe("Сообщение вливается в ход, дождитесь конца хода");
    expect(editInputCaption("capability_missing")).toBe("Машина сейчас не принимает вложения");

    const idless: InputView = freshInput("k2", "Черновик", Date.now());
    expect(await editInput(idless, "conv-1", "x", [], 1)).toBe("noop");
  });

  it("native_input_immutable_409_passes_through_with_a_safe_caption_and_no_retry", async () => {
    const { editInput, editInputCaption } = await import("#lib/timeline/QueueActions.js");
    const { ApiError } = await import("#lib/api/http.js");
    const input: InputView = freshInput("k-native", "Новый текст", Date.now());
    input.id = "inp-native";
    input.state = "queued";
    // Ревизия и текст совпали бы с уже сохранённой правкой, но причина другая:
    // неизменяемый ввод нельзя выдавать за сохранённый или повторять самовольно.
    input.revision = 2;
    let calls = 0;
    const outcome = await editInput(input, "conv-1", "Новый текст", [], 1, {
      clientEditInput: async () => {
        calls += 1;
        throw new ApiError(
          409,
          "invalid_state",
          "Действие недопустимо в текущем состоянии",
          "delivery",
          "never",
          "c-native",
          { reason: "native_input_immutable" },
        );
      },
    });
    expect(calls).toBe(1);
    expect(outcome).toEqual({ reason: "native_input_immutable" });
    expect(editInputCaption("native_input_immutable")).toBe(
      "Это сообщение Go уже нельзя изменить",
    );
    expect(editInputCaption("native_input_immutable")).not.toContain("native_input_immutable");

    let unknownCalls = 0;
    const unknown = await editInput(input, "conv-1", "Новый текст", [], 1, {
      clientEditInput: async () => {
        unknownCalls += 1;
        throw new ApiError(
          409,
          "invalid_state",
          "Действие недопустимо в текущем состоянии",
          "delivery",
          "never",
          "c-unknown",
          { reason: "future_edit_refusal" as never },
        );
      },
    });
    expect(unknownCalls).toBe(1);
    expect(unknown).toEqual({ reason: "unknown" });
    expect(editInputCaption("future_edit_refusal")).toBe("Не получилось сохранить");
  });

  it("revision_conflict_is_saved_only_when_text_and_ordered_attachments_match", async () => {
    const { editInput } = await import("#lib/timeline/QueueActions.js");
    const { ApiError } = await import("#lib/api/http.js");
    const conflict = async () => {
      throw new ApiError(409, "invalid_state", "Действие недопустимо", "delivery", "never", "c", {
        reason: "revision_conflict",
      });
    };
    const attachment = (id: string) => ({
      attachment_id: id,
      name: id,
      mime: "text/plain",
      size: 1,
      sha256: "",
      image: false,
    });
    const input: InputView = freshInput("k1", "Тот же текст", Date.now(), [
      attachment("a1"),
      attachment("b2"),
    ]);
    input.id = "inp-uuid-1";
    input.state = "queued";
    input.revision = 3;

    const same = await editInput(input, "conv-1", "Тот же текст", ["a1", "b2"], 2, {
      clientEditInput: conflict,
    });
    expect(same).toBe("saved");

    const reordered = await editInput(input, "conv-1", "Тот же текст", ["b2", "a1"], 2, {
      clientEditInput: conflict,
    });
    expect(reordered).toEqual({ reason: "revision_conflict" });

    const changed = await editInput(input, "conv-1", "Тот же текст", ["a1"], 2, {
      clientEditInput: conflict,
    });
    expect(changed).toEqual({ reason: "revision_conflict" });
  });
});
