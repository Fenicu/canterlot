import { describe, expect, it } from "vitest";
import {
  candidates,
  committedPrefix,
  diffWords,
  type DiffWord,
} from "#lib/dictation/wordDiff.js";

/** Свежий счётчик на каждый случай: идентичность слов проверяется внутри одного сценария. */
function differ() {
  let id = 1;
  return (prev: DiffWord[], committed: string, tentative = ""): DiffWord[] =>
    diffWords(prev, committed, tentative, () => id++);
}

function shape(words: DiffWord[]) {
  return words.map((word) => ({ text: word.text, state: word.state, committed: word.committed }));
}

describe("diffWords", () => {
  it("appended words are new", () => {
    const diff = differ();
    const prev = diff([], "один");
    const next = diff(prev, "один два");

    expect(shape(next)).toEqual([
      { text: "один", state: "same", committed: true },
      { text: "два", state: "new", committed: true },
    ]);
    expect(next[0]!.id).toBe(prev[0]!.id);
  });

  it("insertion in the middle keeps later words same", () => {
    const diff = differ();
    const prev = diff([], "one three four");
    const next = diff(prev, "one two three four");

    expect(shape(next)).toEqual([
      { text: "one", state: "same", committed: true },
      { text: "two", state: "new", committed: true },
      { text: "three", state: "same", committed: true },
      { text: "four", state: "same", committed: true },
    ]);
    expect([next[0]!.id, next[2]!.id, next[3]!.id]).toEqual(prev.map((word) => word.id));
  });

  it("deletion keeps the rest same", () => {
    const diff = differ();
    const prev = diff([], "one two three");
    const next = diff(prev, "one three");

    expect(shape(next)).toEqual([
      { text: "one", state: "same", committed: true },
      { text: "three", state: "same", committed: true },
    ]);
    expect(next.map((word) => word.id)).toEqual([prev[0]!.id, prev[2]!.id]);
  });

  it("promotion to committed is same, not new", () => {
    const diff = differ();
    const prev = diff(diff([], "one"), "one", "two");
    expect(prev.map((word) => word.state)).toEqual(["same", "new"]);

    const next = diff(prev, "one two");
    expect(shape(next)).toEqual([
      { text: "one", state: "same", committed: true },
      { text: "two", state: "same", committed: true },
    ]);
    expect(next.map((word) => word.id)).toEqual([prev[0]!.id, prev[1]!.id]);
  });

  it("changed word at commit is revised", () => {
    const diff = differ();
    const prev = diff([], "one", "two");
    const next = diff(prev, "one three");

    expect(shape(next)).toEqual([
      { text: "one", state: "same", committed: true },
      { text: "three", state: "revised", committed: true },
    ]);
  });

  it("dictionary substitution is one revised word", () => {
    const diff = differ();
    const prev = diff([], "", "кубернетис растёт");
    const next = diff(prev, "Kubernetes растёт");

    expect(shape(next)).toEqual([
      { text: "Kubernetes", state: "revised", committed: true },
      { text: "растёт", state: "same", committed: true },
    ]);
  });

  it("unchanged text keeps the previous snapshot", () => {
    const diff = differ();
    const prev = diff([], "one two", "three");
    const next = diff(prev, "one two", "three");

    expect(next).toBe(prev);
  });

  it("2000 committed words with a changed tail keep LCS on the tail", () => {
    const diff = differ();
    const words = Array.from({ length: 2000 }, (_, index) => `w${index}`);
    const prev = diff([], words.join(" "));
    const text = `${words.join(" ")} tail1 tail2`;

    // LCS получает только хвост: префикс переиспользован целиком.
    const snapshot = candidates(text, "");
    const prefix = committedPrefix(prev, snapshot);
    expect(prefix).toBe(2000);
    expect(prev.length - prefix).toBe(0);
    expect(snapshot.length - prefix).toBe(2);

    const next = diff(prev, text);
    expect(next.length).toBe(2002);
    expect(next[0]!.id).toBe(prev[0]!.id);
    expect(next[1999]!.id).toBe(prev[1999]!.id);
    expect(shape(next.slice(2000))).toEqual([
      { text: "tail1", state: "new", committed: true },
      { text: "tail2", state: "new", committed: true },
    ]);
  });
});
