// Отказ выбора по маршруту словами: кто из кандидатов и почему не подошёл.
import { errorText } from "#lib/api/errors.js";
import { ApiError } from "#lib/api/http.js";
import { fmt } from "#lib/format/ru.js";
import { skippedText, type Considered, type ModelTitles } from "#lib/routing/decision.js";
import { reasonText } from "#lib/routing/reasons.js";

type Details = {
  field?: string | null;
  candidates?: Considered[] | null;
  nearest_reset?: string | null;
  violations?: string[] | null;
};

export function routeRefusalText(
  err: unknown,
  titles: ModelTitles | undefined,
  fallback: string,
): string {
  const base = errorText(err, fallback);
  if (!(err instanceof ApiError)) return base;
  const details = (err.details ?? {}) as Details;
  if (err.code === "invalid_request" && details.field === "route")
    return "Маршрутизация на этом хабе выключена: выберите агента и модель сами";
  if (err.code === "machine_busy" && details.violations?.length)
    return `${base}: ${details.violations.map((item) => reasonText(item)).join("; ")}`;
  if (err.code !== "no_executor_available") return base;
  const why = (details.candidates ?? []).map((entry) => skippedText(entry, titles)).join("; ");
  const reset = details.nearest_reset ? Date.parse(details.nearest_reset) : Number.NaN;
  return [
    why ? `${base}: ${why}` : base,
    Number.isFinite(reset) ? `Ближайший сброс лимита ${fmt.whenAt(reset, Date.now())}` : "",
  ]
    .filter(Boolean)
    .join(". ");
}
