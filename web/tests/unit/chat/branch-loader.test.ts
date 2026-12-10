import { afterEach, describe, expect, it, vi } from "vitest";
import { branchPreviewLoader } from "#lib/screens/chat/branch.js";

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

afterEach(() => {
  vi.useRealTimers();
});

describe("пересчёт предпросмотра ветки", () => {
  it("склеивает быстрые смены в один запрос последней пары", async () => {
    vi.useFakeTimers();
    const calls: string[] = [];
    const loader = branchPreviewLoader({
      fetch: async ({ harness, model }) => {
        calls.push(`${harness}/${model}`);
        return `${harness}/${model}`;
      },
      apply: () => {},
      delayMs: 100,
    });
    loader.request({ harness: "claude_code", model: "opus" });
    loader.request({ harness: "codex", model: "gpt" });
    loader.request({ harness: "opencode", model: "muse" });
    await vi.advanceTimersByTimeAsync(99);
    expect(calls).toEqual([]);
    await vi.advanceTimersByTimeAsync(1);
    expect(calls).toEqual(["opencode/muse"]);
  });

  it("не даёт старому ответу переписать более новый", async () => {
    vi.useFakeTimers();
    const answers = new Map<string, ReturnType<typeof deferred<string>>>();
    const applied: string[] = [];
    const loader = branchPreviewLoader({
      fetch: ({ harness }) => {
        const answer = deferred<string>();
        answers.set(harness, answer);
        return answer.promise;
      },
      apply: (value) => applied.push(value),
      delayMs: 10,
    });
    loader.request({ harness: "claude_code", model: "opus" });
    await vi.advanceTimersByTimeAsync(10);
    loader.request({ harness: "codex", model: "gpt" });
    await vi.advanceTimersByTimeAsync(10);
    answers.get("codex")!.resolve("новый");
    await vi.advanceTimersByTimeAsync(0);
    answers.get("claude_code")!.resolve("старый");
    await vi.advanceTimersByTimeAsync(0);
    expect(applied).toEqual(["новый"]);
  });

  it("уже показанную пару не запрашивает снова", async () => {
    vi.useFakeTimers();
    const calls: string[] = [];
    const loader = branchPreviewLoader({
      fetch: async ({ harness }) => {
        calls.push(harness);
        return harness;
      },
      apply: () => {},
      delayMs: 10,
    });
    loader.settle({ harness: "claude_code", model: "opus" });
    loader.request({ harness: "claude_code", model: "opus" });
    await vi.advanceTimersByTimeAsync(10);
    expect(calls).toEqual([]);
  });

  it("закрытый лист не применяет запоздавший ответ", async () => {
    vi.useFakeTimers();
    const answer = deferred<string>();
    const applied: string[] = [];
    const loader = branchPreviewLoader({
      fetch: () => answer.promise,
      apply: (value) => applied.push(value),
      delayMs: 10,
    });
    loader.request({ harness: "codex", model: "gpt" });
    await vi.advanceTimersByTimeAsync(10);
    loader.dispose();
    answer.resolve("поздний");
    await vi.advanceTimersByTimeAsync(0);
    expect(applied).toEqual([]);
  });
});
