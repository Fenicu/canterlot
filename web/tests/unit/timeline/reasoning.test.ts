import { describe, expect, it } from "vitest";
import {
  REASONING_TAIL_CHARS,
  SHORT_REASONING_WORDS,
  liveLineQuiet,
  markLiveWords,
  reasoningDuration,
  reasoningLiveLines,
  reasoningPresentation,
  reasoningPreview,
  reasoningTail,
  reasoningTailRange,
  reasoningWindow,
  reasoningWordCount,
  suffixPrefixOverlap,
  type ReasoningChoice,
  type ReasoningPref,
  type ReasoningPresentation,
} from "#lib/timeline/reasoning.js";

describe("reasoning presentation", () => {
  it("lets_the_device_preference_choose_until_the_owner_taps", () => {
    const table: [ReasoningPref, boolean, ReasoningChoice, number, ReasoningPresentation][] = [
      // Настройка без выбора владельца.
      ["live", true, null, 10, "live"],
      ["live", false, null, 0, "collapsed"],
      ["live", false, null, 41, "collapsed"],
      ["line", true, null, 10, "collapsed"],
      ["line", false, null, 0, "collapsed"],
      ["line", false, null, 41, "collapsed"],
      ["expanded", true, null, 10, "expanded"],
      ["expanded", false, null, 500, "expanded"],
      // Тап сильнее настройки в обе стороны.
      ["live", true, "open", 10, "expanded"],
      ["live", false, "open", 0, "expanded"],
      ["line", true, "open", 10, "expanded"],
      ["line", false, "open", 500, "expanded"],
      ["expanded", true, "closed", 10, "collapsed"],
      ["expanded", false, "closed", 500, "collapsed"],
      ["live", true, "closed", 10, "collapsed"],
      ["live", false, "closed", 10, "collapsed"],
      ["line", false, "closed", 10, "collapsed"],
    ];
    for (const [pref, streaming, choice, words, expected] of table) {
      expect(reasoningPresentation(pref, streaming, choice, words), `${pref}/${streaming}/${choice}/${words}`).toBe(expected);
    }
  });

  it("keeps_a_short_finished_reasoning_expanded", () => {
    expect(reasoningPresentation("live", false, null, SHORT_REASONING_WORDS)).toBe("expanded");
    expect(reasoningPresentation("live", false, null, SHORT_REASONING_WORDS + 1)).toBe("collapsed");
    expect(reasoningPresentation("line", false, null, 12)).toBe("expanded");
    expect(reasoningPresentation("live", false, null, 0)).toBe("collapsed");
  });

  it("does_not_expand_a_short_reasoning_while_it_streams", () => {
    expect(reasoningPresentation("line", true, null, 10)).toBe("collapsed");
    expect(reasoningPresentation("live", true, null, 10)).toBe("live");
  });

  it("lets_the_owner_tap_win_over_the_word_count", () => {
    expect(reasoningPresentation("live", false, "closed", 10)).toBe("collapsed");
    expect(reasoningPresentation("line", false, "open", 500)).toBe("expanded");
    expect(reasoningPresentation("expanded", false, null, 500)).toBe("expanded");
  });
});

describe("reasoning word count", () => {
  it("counts_words_separated_by_any_whitespace", () => {
    expect(reasoningWordCount("")).toBe(0);
    expect(reasoningWordCount("  \n ")).toBe(0);
    expect(reasoningWordCount("one two\nthree\tfour")).toBe(4);
  });
});

describe("reasoning preview", () => {
  it("takes_the_first_meaningful_line_without_markdown", () => {
    expect(reasoningPreview("## План\n\n- **Проверить** `код`\n> дальше")).toBe("План");
    expect(reasoningPreview("- первый пункт\n- второй")).toBe("первый пункт");
    expect(reasoningPreview(">   цитата\n1. шаг")).toBe("цитата");
    expect(reasoningPreview("1. шаг\n2. шаг")).toBe("шаг");
    expect(reasoningPreview("   **Важно**  ")).toBe("Важно");
    expect(reasoningPreview("`одна мысль`")).toBe("одна мысль");
  });

  it("collapses_whitespace_and_cuts_long_text", () => {
    expect(reasoningPreview("  ##   Раз   \n два")).toBe("Раз");
    const long = reasoningPreview("а".repeat(400));
    expect(long).toHaveLength(120);
    expect(long).toBe("а".repeat(120));
  });

  it("returns_nothing_for_empty_text", () => {
    expect(reasoningPreview("")).toBe("");
    expect(reasoningPreview("\n\n   \n")).toBe("");
  });

  it("skips_fences_and_shows_the_code_inside", () => {
    expect(reasoningPreview("```\nconst x = 1\n```")).toBe("const x = 1");
    expect(reasoningPreview("```ts\nconst x = 1\n```")).toBe("const x = 1");
    expect(reasoningPreview("***")).toBe("");
  });

  it("shows_the_last_meaningful_line_in_the_live_flow", () => {
    expect(reasoningPreview("- первая\n- вторая", "live")).toBe("вторая");
    expect(reasoningPreview("**думаю**\n```\n`код`", "live")).toBe("код");
    expect(reasoningPreview("", "live")).toBe("");
  });

  it("strips_inline_markup_inside_the_line", () => {
    expect(reasoningPreview("**Проверка** и `тест`")).toBe("Проверка и тест");
    expect(reasoningPreview("**Проверка** и `тест`", "live")).toBe("Проверка и тест");
    expect(reasoningPreview("**Проверка")).toBe("Проверка");
    expect(reasoningPreview("__Проверка__ и `тест`")).toBe("Проверка и тест");
  });

  it("keeps_literal_punctuation_identifiers_urls_and_versions", () => {
    const line = "2 * 3 = 6, snake_case, v1.2.3, https://example.com/a_b?x=1";
    expect(reasoningPreview(line)).toBe(line);
  });

  it("returns_nothing_for_a_half_streamed_marker_line", () => {
    expect(reasoningPreview("**")).toBe("");
    expect(reasoningPreview("##")).toBe("");
    expect(reasoningPreview("`")).toBe("");
  });
});

describe("reasoning tail", () => {
  it("keeps_short_text_whole", () => {
    expect(reasoningTail("первая\nвторая")).toBe("первая\nвторая");
  });

  it("cuts_from_the_start_of_a_line_and_keeps_the_end", () => {
    const text = Array.from({ length: 400 }, (_, index) => `строка ${index}`).join("\n");
    const tail = reasoningTail(text);
    expect(tail.length).toBeLessThanOrEqual(2000);
    expect(tail.startsWith("строка ")).toBe(true);
    expect(tail.endsWith("строка 399")).toBe(true);
    // Первая строка не обрезана посередине: хвост начинается с целой строки.
    expect(tail.split("\n")[0]).toMatch(/^строка \d+$/);
  });

  it("does_not_empty_at_a_trailing_paragraph_break", () => {
    const paragraph = "а".repeat(2200);
    expect(reasoningTail(`${paragraph}\n`)).toBe(paragraph.slice(-2000));
    expect(reasoningTail(`${paragraph}\n\n`)).toBe(paragraph.slice(-2000));
    expect(reasoningTail("первая строка\n\n")).toBe("первая строка");
  });

  it("keeps_context_when_the_window_starts_inside_a_long_paragraph", () => {
    const text = ["короткое начало", "б".repeat(2500), "Новый абзац"].join("\n");
    const tail = reasoningTail(text);
    expect(tail.length).toBeLessThanOrEqual(2000);
    // Не только новый абзац после последнего перевода строки: перед ним видно продолжение мысли.
    expect(tail).toContain("б".repeat(1500));
    expect(tail.endsWith("\nНовый абзац")).toBe(true);
  });

  it("does_not_split_a_surrogate_pair", () => {
    // Граница окна приходится на младший суррогат пары: половину символа не показываем.
    const text = "х".repeat(99) + "😀" + "б".repeat(1999);
    const tail = reasoningTail(text);
    expect(tail.length).toBeLessThanOrEqual(2000);
    expect(tail).not.toMatch(/^[\uDC00-\uDFFF]/u);
    expect(tail.startsWith("б")).toBe(true);
  });

  it("keeps_meaningful_lines_before_trailing_blank_lines", () => {
    const text = Array.from({ length: 200 }, (_, index) => `строка ${index}`).join("\n") + "\n\n";
    const tail = reasoningTail(text);
    expect(tail.endsWith("строка 199")).toBe(true);
    expect(tail).not.toMatch(/\n$/);
  });

  it("keeps_the_same_tail_with_an_explicit_revealed_limit", () => {
    const full = "старое\n" + "новое ".repeat(500);
    for (const limit of [0, 7, 111, 1000, full.length]) {
      expect(reasoningTail(full, limit)).toBe(reasoningTail(full.slice(0, limit)));
      expect(reasoningTail(full, limit).length).toBeLessThanOrEqual(REASONING_TAIL_CHARS);
      const range = reasoningTailRange(full, limit);
      expect(full.slice(range.start, range.end)).toBe(reasoningTail(full, limit));
    }
  });

  it("slices_a_stable_origin_without_trimming_trailing_blank_lines_into_view", () => {
    const full = "начало\nсередина хвост 😀\n\n";
    expect(reasoningWindow(full, 7, full.length)).toBe("середина хвост 😀");
    expect(reasoningWindow(full, full.length, full.length)).toBe("");
    // Граница показа не режет суррогатную пару пополам.
    const emoji = "абв😀где";
    const cut = emoji.indexOf("😀") + 1;
    expect(reasoningWindow(emoji, 0, cut)).toBe("абв");
  });
});

describe("live reasoning markup", () => {
  const textOf = (lines: ReturnType<typeof reasoningLiveLines>): string =>
    lines.map((line) => line.spans.map((span) => span.text).join("")).join("\n");

  it("strips_streamed_heading_and_bold_markers", () => {
    const lines = reasoningLiveLines("## План\n**Важно** и ещё");
    expect(lines.map((line) => line.heading)).toEqual([true, false]);
    expect(textOf(lines)).toBe("План\nВажно и ещё");
    expect(lines[1]!.spans).toEqual([
      { text: "Важно", style: "bold" },
      { text: " и ещё", style: "plain" },
    ]);
  });

  it("keeps_plain_text_literal_asterisks_and_inline_code", () => {
    const lines = reasoningLiveLines("2 * 3 = 6 и **жирный**\n`a**b**`");
    expect(textOf(lines)).toBe("2 * 3 = 6 и жирный\na**b**");
    expect(lines[1]!.spans).toEqual([{ text: "a**b**", style: "code" }]);
    expect(textOf(reasoningLiveLines("snake_case и 2 * 3"))).toBe("snake_case и 2 * 3");
  });

  it("keeps_partially_streamed_text_without_waiting_for_the_closer", () => {
    expect(textOf(reasoningLiveLines("**Head"))).toBe("Head");
    expect(textOf(reasoningLiveLines("## Head"))).toBe("Head");
    expect(reasoningLiveLines("## Head")[0]!.heading).toBe(true);
    expect(reasoningLiveLines("**Head")[0]!.spans).toEqual([{ text: "Head", style: "bold" }]);
  });

  it("does_not_read_markdown_inside_a_fenced_code_block", () => {
    const lines = reasoningLiveLines("```\n**not bold**\n```");
    expect(textOf(lines)).toBe("**not bold**");
    expect(lines[0]!.spans).toEqual([{ text: "**not bold**", style: "code" }]);
  });

  it("does_not_open_bold_before_a_space", () => {
    expect(textOf(reasoningLiveLines("** два **"))).toBe("** два **");
  });

  it("keeps_every_intermediate_chunk_free_of_raw_markers", () => {
    const chunks = ["## ", "План", "\n", "**", "Проверка", "**", " и `", "тест", "`", "\n\n"];
    let text = "";
    for (const chunk of chunks) {
      text += chunk;
      const visible = textOf(reasoningLiveLines(reasoningTail(text)));
      expect(visible, `после ${JSON.stringify(chunk)}`).not.toMatch(/[*`#]/);
    }
    expect(textOf(reasoningLiveLines(reasoningTail(text)))).toBe("План\nПроверка и тест");
  });

  it("keeps_a_streamed_code_fence_intact_between_chunks", () => {
    const chunks = ["``", "`", "\n", "const x", " = 1;", "\n", "``", "`", "\n\n"];
    let text = "";
    for (const chunk of chunks) {
      text += chunk;
      const visible = textOf(reasoningLiveLines(reasoningTail(text)));
      expect(visible, `после ${JSON.stringify(chunk)}`).not.toContain("```");
    }
    expect(textOf(reasoningLiveLines(reasoningTail(text)))).toBe("const x = 1;");
  });

  it("keeps_literal_asterisks_identifiers_urls_and_versions_while_streaming", () => {
    const chunks = ["2 ", "*", " 3 = 6, ", "snake_case ", "v1.2.3 ", "https://example.com/a_b?x=1"];
    let text = "";
    for (const chunk of chunks) text += chunk;
    expect(textOf(reasoningLiveLines(reasoningTail(text)))).toBe(
      "2 * 3 = 6, snake_case v1.2.3 https://example.com/a_b?x=1",
    );
  });

  it("finds_the_old_suffix_that_survives_a_sliding_window", () => {
    expect(suffixPrefixOverlap("первое второе", "первое второе третье")).toBe(
      "первое второе".length,
    );
    expect(suffixPrefixOverlap("строка0\nстрока1\nМетка", "строка1\nМетка\nC01")).toBe(
      "строка1\nМетка".length,
    );
    expect(suffixPrefixOverlap("сло", "слово")).toBe("сло".length);
    expect(suffixPrefixOverlap("старое", "новое")).toBe(0);
    expect(suffixPrefixOverlap("", "новое")).toBe(0);
  });

  it("marks_only_new_words_and_keeps_styles", () => {
    const marked = markLiveWords(reasoningLiveLines("## План\n**Важно** и ещё"), 2);
    expect(textOf(marked)).toBe("План\nВажно и ещё");
    const revealed = marked
      .flatMap((line) => line.spans)
      .filter((span) => span.reveal)
      .map((span) => span.text);
    expect(revealed).toEqual(["и", "ещё"]);
    expect(marked[1]!.spans.find((span) => span.reveal && span.text === "и")?.style).toBe("plain");
    expect(marked[1]!.spans.find((span) => span.text === "Важно")?.style).toBe("bold");
  });
});

describe("reasoning duration", () => {
  it("is_computed_from_the_block_marks", () => {
    expect(reasoningDuration({ startedAt: 1_000, createdAt: 900, finishedAt: 13_000 })).toBe("12 с");
    expect(reasoningDuration({ startedAt: null, createdAt: 1_000, finishedAt: 5_000 })).toBe("4 с");
  });

  it("is_empty_without_an_end_or_a_start", () => {
    expect(reasoningDuration({ startedAt: 1_000, createdAt: 1_000, finishedAt: null })).toBe("");
    expect(reasoningDuration({ startedAt: null, createdAt: 0, finishedAt: 5_000 })).toBe("");
  });
});

describe("turn live line", () => {
  it("keeps_the_phase_for_the_screen_reader_but_hides_the_duplicate_text", () => {
    expect(liveLineQuiet("thinking", true)).toBe(true);
    // Пустое рассуждение не занимает строку: тогда о фазе говорит строка хода.
    expect(liveLineQuiet("thinking", false)).toBe(false);
    expect(liveLineQuiet("tool", true)).toBe(false);
    expect(liveLineQuiet("working", true)).toBe(false);
  });
});
