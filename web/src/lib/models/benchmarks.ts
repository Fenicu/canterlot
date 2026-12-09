// Состояние справочных данных Artificial Analysis в выборе модели: сервис API,
// относительное время обновления и доступность кнопки ручного обновления.

import { modelBenchmarks, refreshModelBenchmarks } from "#lib/api/client.js";
import type { components } from "#lib/api/generated/openapi.js";
import { fmt } from "#lib/format/ru.js";

export type BenchmarkStatus = components["schemas"]["BenchmarkStatusView"];

/** То, что нужно листу моделей от хаба; в тестах подменяется. */
export interface BenchmarkService {
  status(): Promise<BenchmarkStatus>;
  refresh(): Promise<BenchmarkStatus>;
  /** Перечитать снимок машин после удачного обновления; в тестах не нужен. */
  reload?(): void;
}

export const defaultBenchmarkService: BenchmarkService = {
  async status() {
    return (await modelBenchmarks()).data;
  },
  async refresh() {
    return (await refreshModelBenchmarks()).data;
  },
};

// Служба появляется вместе с runtime приложения: без неё (в тестах) лист ничего
// не запрашивает и кнопку не показывает.
let service: BenchmarkService | null = null;

export function setBenchmarkService(next: BenchmarkService | null): void {
  service = next;
}

export function benchmarkService(): BenchmarkService | null {
  return service;
}

/** «обновлено 5 минут назад»; пусто, пока снимка не было. */
export function benchmarkUpdated(
  status: BenchmarkStatus | null,
  now = Date.now(),
): string {
  if (!status?.fetched_at) return "";
  const at = Date.parse(status.fetched_at);
  if (Number.isNaN(at)) return "";
  return `обновлено ${fmt.ago(at, now)}`;
}

export interface BenchmarkRefresh {
  visible: boolean;
  disabled: boolean;
  reason: string;
}

/** Два полных снимка: столько страниц сейчас нужно кнопке, точную границу решает хаб. */
const TWO_SNAPSHOTS_PAGES = 8;
const MIN_GAP_MS = 10 * 60_000;

function clock(value?: string | null): string | null {
  if (!value) return null;
  const at = new Date(value);
  if (Number.isNaN(at.getTime())) return null;
  return `${String(at.getHours()).padStart(2, "0")}:${String(at.getMinutes()).padStart(2, "0")}`;
}

/** Видна ли кнопка и почему она недоступна. */
export function benchmarkRefresh(
  status: BenchmarkStatus | null,
  now = Date.now(),
): BenchmarkRefresh {
  if (!status?.enabled) return { visible: false, disabled: true, reason: "" };
  const last = status.last_attempt_at
    ? Date.parse(status.last_attempt_at)
    : Number.NaN;
  if (!Number.isNaN(last) && now - last < MIN_GAP_MS) {
    return {
      visible: true,
      disabled: true,
      reason: "Не чаще раза в 10 минут",
    };
  }
  const remaining = status.budget?.remaining;
  if (remaining != null && remaining < TWO_SNAPSHOTS_PAGES) {
    const reset = clock(status.budget?.reset_at);
    return {
      visible: true,
      disabled: true,
      reason: reset
        ? `Лимит запросов Artificial Analysis почти исчерпан, сброс в ${reset}`
        : "Лимит запросов Artificial Analysis почти исчерпан",
    };
  }
  return { visible: true, disabled: false, reason: "" };
}
