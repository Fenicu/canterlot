// Лимиты подписки Kimi. Загружается только в отдельный короткий процесс Pi: берёт
// вход `kimi-coding` у самого Pi, читает окна квоты и отдаёт один кадр с перечисленными
// полями. Токен, тело ответа и тексты ошибок из процесса не выходят: ни в кадр, ни в
// вывод. Запросов к модели расширение не делает.

import { readFileSync } from "node:fs";

const USAGES_URL = "https://api.kimi.com/coding/v1/usages";
const FETCH_TIMEOUT_MS = 15_000;
// Только ISO 8601: `Date.parse` принимает и строки с посторонним текстом.
const DATE_TIME = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d{1,9})?(Z|[+-]\d{2}:\d{2})$/;

function number(value) {
  if (typeof value === "number") return value;
  if (typeof value === "string" && value.trim() !== "") return Number(value);
  return Number.NaN;
}

function windowOf(name, ratio, reset) {
  if (!Number.isFinite(ratio)) return undefined;
  const window = { window: name, used_ratio: Math.min(1, Math.max(0, ratio)) };
  if (typeof reset === "string" && DATE_TIME.test(reset) && Number.isFinite(Date.parse(reset))) {
    window.reset_at = reset;
  }
  return window;
}

function fiveHour(body) {
  const entry = (Array.isArray(body.limits) ? body.limits : []).find(
    (item) =>
      number(item?.window?.duration) === 300 && item.window.timeUnit === "TIME_UNIT_MINUTE",
  );
  const limit = number(entry?.detail?.limit);
  if (limit > 0) {
    const window = windowOf("five_hour", number(entry.detail.used) / limit, entry.detail.resetTime);
    if (window) return window;
  }
  const usage = body.usages?.limit_5h;
  return windowOf("five_hour", number(usage?.used_ratio), usage?.reset_time);
}

function windows(body) {
  const month = body.usages?.limit_month_total;
  return [
    fiveHour(body),
    windowOf("monthly", number(month?.used_ratio), month?.reset_time),
  ].filter(Boolean);
}

const timedOut = (error) => error?.name === "TimeoutError" || error?.name === "AbortError";

async function read(ctx) {
  let authorization;
  try {
    const resolved = await ctx.modelRegistry.getProviderAuth("kimi-coding");
    if (resolved === undefined) return { status: "no_auth" };
    authorization = resolved?.auth?.headers?.Authorization;
  } catch {
    return { status: "auth_refresh_failed" };
  }
  if (typeof authorization !== "string" || !/^Bearer \S+$/.test(authorization)) {
    return { status: "unsupported_auth" };
  }
  let text;
  try {
    const reply = await fetch(USAGES_URL, {
      headers: { Authorization: authorization },
      redirect: "manual",
      signal: AbortSignal.timeout(FETCH_TIMEOUT_MS),
    });
    if (!reply.ok) return { status: `http_${Number(reply.status) || 0}` };
    text = await reply.text();
  } catch (error) {
    // Статус 0: ответа не было вовсе.
    return { status: timedOut(error) ? "timeout" : "http_0" };
  }
  try {
    const body = JSON.parse(text);
    if (body === null || typeof body !== "object" || Array.isArray(body)) {
      return { status: "bad_json" };
    }
    return { status: "ok", windows: windows(body) };
  } catch {
    return { status: "bad_json" };
  }
}

export default function usage(pi) {
  let started = false;
  pi.on("session_start", async (_event, ctx) => {
    if (started) return;
    started = true;
    // Тот же nonce, что у отчётов гейта: из файла управления исполнения.
    const { nonce } = JSON.parse(readFileSync(process.env.CANTERLOT_PI_CONTROL, "utf8"));
    ctx.ui.notify(JSON.stringify({ nonce, ...(await read(ctx)) }), "info");
  });
}
