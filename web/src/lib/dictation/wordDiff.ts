/** Слово живой диктовки с устойчивым идентификатором между обновлениями текста. */
export type DiffWord = {
  id: number;
  text: string;
  state: "new" | "revised" | "same";
  committed: boolean;
};

export interface Candidate {
  text: string;
  committed: boolean;
}

/** Слова снимка: сначала окончательные, затем хвост. */
export function candidates(committed: string, tentative: string): Candidate[] {
  return [
    ...splitWords(committed).map((text) => ({ text, committed: true })),
    ...splitWords(tentative).map((text) => ({ text, committed: false })),
  ];
}

/**
 * Длина общего окончательного префикса. Всё, что после него, — хвост, по
 * которому только и считается LCS; отдельная функция позволяет проверить это
 * без замеров времени.
 */
export function committedPrefix(prev: DiffWord[], next: readonly Candidate[]): number {
  let prefix = 0;
  while (
    prefix < prev.length &&
    prefix < next.length &&
    prev[prefix]!.committed &&
    next[prefix]!.committed &&
    prev[prefix]!.text === next[prefix]!.text
  ) {
    prefix += 1;
  }
  return prefix;
}

/**
 * Сопоставляет новый снимок текста с прежними словами по наибольшей общей подпоследовательности.
 * Совпавшие слова сохраняют свой `id`: анимация не перезапускается, если слово просто переехало
 * из хвоста в окончательную часть. Новое слово получает `id` из `nextId`; слово, которым
 * окончательный текст заменил прежнее, помечается `revised`. Замены в ещё не окончательном
 * хвосте не считаются правками: хвост и так меняется на каждом обновлении.
 */
export function diffWords(
  prev: DiffWord[],
  committed: string,
  tentative: string,
  nextId: () => number,
): DiffWord[] {
  const next = candidates(committed, tentative);
  // Снимок не изменился: живой уровень звука приходит каждый кадр, и LCS на
  // 2000 словах тут не нужен. Возвращаем прежний массив, чтобы не перезапускать
  // разметку слов в панели.
  if (
    prev.length === next.length &&
    prev.every(
      (word, index) =>
        word.text === next[index]!.text && word.committed === next[index]!.committed,
    )
  ) {
    return prev;
  }

  // Общий окончательный префикс переиспользуем как есть: LCS считается только
  // по изменившемуся хвосту, а не по всему накопленному тексту.
  const prefix = committedPrefix(prev, next);
  const result: DiffWord[] = prev.slice(0, prefix).map((word) => ({
    id: word.id,
    text: word.text,
    state: "same",
    committed: true,
  }));
  const matches = longestCommon(
    prev.slice(prefix).map((word) => word.text),
    next.slice(prefix).map((word) => word.text),
  );
  let prevAt = prefix;
  let nextAt = prefix;

  const fillGap = (prevEnd: number, nextEnd: number): void => {
    const replaced = prevEnd - prevAt;
    for (let index = nextAt; index < nextEnd; index += 1) {
      const word = next[index]!;
      result.push({
        id: nextId(),
        text: word.text,
        // Правка видна только на окончательном слове, и только если на его месте было слово.
        state: word.committed && index - nextAt < replaced ? "revised" : "new",
        committed: word.committed,
      });
    }
  };

  for (const [prevIndex, nextIndex] of matches) {
    const prevFull = prevIndex + prefix;
    const nextFull = nextIndex + prefix;
    fillGap(prevFull, nextFull);
    result.push({
      id: prev[prevFull]!.id,
      text: next[nextFull]!.text,
      state: "same",
      committed: next[nextFull]!.committed,
    });
    prevAt = prevFull + 1;
    nextAt = nextFull + 1;
  }
  fillGap(prev.length, next.length);
  return result;
}

function splitWords(text: string): string[] {
  return text.split(/\s+/).filter(Boolean);
}

/** Пары индексов общей подпоследовательности; при равном выборе вставка идёт раньше удаления. */
function longestCommon(prev: string[], next: string[]): [number, number][] {
  const rows = prev.length + 1;
  const cols = next.length + 1;
  const lengths: number[][] = Array.from({ length: rows }, () => new Array<number>(cols).fill(0));
  for (let i = prev.length - 1; i >= 0; i -= 1) {
    for (let j = next.length - 1; j >= 0; j -= 1) {
      lengths[i]![j] =
        prev[i] === next[j]
          ? lengths[i + 1]![j + 1]! + 1
          : Math.max(lengths[i + 1]![j]!, lengths[i]![j + 1]!);
    }
  }
  const pairs: [number, number][] = [];
  let i = 0;
  let j = 0;
  while (i < prev.length && j < next.length) {
    if (prev[i] === next[j]) {
      pairs.push([i, j]);
      i += 1;
      j += 1;
    } else if (lengths[i + 1]![j]! > lengths[i]![j + 1]!) {
      i += 1;
    } else {
      j += 1;
    }
  }
  return pairs;
}
