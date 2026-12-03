// Проверки расширения лимитов Kimi без Pi: поддельные `pi`, `ctx` и `fetch`.
// Запускается из Rust-теста `assets::tests`.
import assert from "node:assert/strict";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import usage from "./usage.mjs";

const URL_USAGES = "https://api.kimi.com/coding/v1/usages";
const SECRET = "SENTINEL-SECRET-7f3a";
const TOKEN = "Bearer mock-token";

const root = mkdtempSync(join(tmpdir(), "canterlot-usage-"));
const controlPath = join(root, "pi-control.json");
writeFileSync(controlPath, JSON.stringify({ nonce: "nonce-1" }));
process.env.CANTERLOT_PI_CONTROL = controlPath;

const output = [];
for (const name of ["log", "info", "warn", "error", "debug"]) {
  console[name] = (...args) => output.push(args.map(String).join(" "));
}
for (const stream of [process.stdout, process.stderr]) {
  stream.write = (chunk) => {
    output.push(String(chunk));
    return true;
  };
}

const SUCCESS = {
  limits: [
    {
      window: { duration: 300, timeUnit: "TIME_UNIT_MINUTE" },
      detail: {
        limit: "100",
        used: "28",
        remaining: "72",
        resetTime: "2026-12-03T12:46:37.960443Z",
      },
    },
  ],
  usages: {
    limit_5h: { used_ratio: 0.2767, reset_time: "2026-12-03T12:46:37Z" },
    limit_month_total: { used_ratio: 0.0341, reset_time: "2027-01-04T00:00:00Z" },
    limit_month_code: { used_ratio: 0.0341, reset_time: "2027-01-04T00:00:00Z" },
  },
  extra: SECRET,
};
const MONTHLY = { window: "monthly", used_ratio: 0.0341, reset_at: "2027-01-04T00:00:00Z" };

const oauth = async () => ({ auth: { headers: { Authorization: TOKEN } }, source: "oauth" });

function response(status, body) {
  return {
    status,
    ok: status >= 200 && status < 300,
    text: async () => (typeof body === "string" ? body : JSON.stringify(body)),
  };
}

/** Один запуск расширения: кадры, обращения к сети и попытки позвать модель. */
async function run({ auth = oauth, fetch = async () => response(200, SUCCESS) } = {}) {
  const frames = [];
  const fetched = [];
  const modelCalls = [];
  const providers = [];
  const handlers = {};
  const pi = new Proxy(
    {
      on(event, handler) {
        (handlers[event] ??= []).push(handler);
      },
    },
    {
      get(target, key) {
        if (key in target) return target[key];
        return (...args) => modelCalls.push([key, args]);
      },
    },
  );
  const ctx = {
    modelRegistry: {
      getProviderAuth(provider) {
        providers.push(provider);
        return auth();
      },
    },
    ui: { notify: (message) => frames.push(message) },
  };
  globalThis.fetch = async (url, options) => {
    fetched.push([url, options]);
    return fetch(url, options);
  };
  usage(pi);
  assert.deepEqual(Object.keys(handlers), ["session_start"]);
  await handlers.session_start[0]({}, ctx);
  // Повторный session_start второго кадра не даёт.
  await handlers.session_start[0]({}, ctx);
  assert.equal(frames.length, 1, "exactly one frame");
  assert.deepEqual(modelCalls, [], "no model request");
  assert.deepEqual(providers, ["kimi-coding"]);
  for (const text of [...frames, ...output]) {
    assert.ok(!text.includes(SECRET), "secret must not leak");
    assert.ok(!text.includes("mock-token"), "token must not leak");
  }
  return { frame: JSON.parse(frames[0]), fetched };
}

const status = async (options) => (await run(options)).frame;

// Успех: точный кадр, только фиксированный адрес и один заголовок.
{
  const { frame, fetched } = await run();
  assert.deepEqual(frame, {
    nonce: "nonce-1",
    status: "ok",
    windows: [
      { window: "five_hour", used_ratio: 0.28, reset_at: "2026-12-03T12:46:37.960443Z" },
      MONTHLY,
    ],
  });
  assert.equal(fetched.length, 1);
  const [url, options] = fetched[0];
  assert.equal(url, URL_USAGES);
  assert.deepEqual(options.headers, { Authorization: TOKEN });
  assert.equal(options.redirect, "manual");
  assert.ok(options.signal instanceof AbortSignal);
}

// Без записи о 300 минутах пятичасовое окно берётся из `usages.limit_5h`.
{
  const frame = await status({
    fetch: async () => response(200, { ...SUCCESS, limits: [] }),
  });
  assert.deepEqual(frame.windows[0], {
    window: "five_hour",
    used_ratio: 0.2767,
    reset_at: "2026-12-03T12:46:37Z",
  });
}

// Доли обрезаются до 0..1, нечисла отбрасываются, непонятные даты не передаются.
{
  const frame = await status({
    fetch: async () =>
      response(200, {
        limits: [
          {
            window: { duration: 300, timeUnit: "TIME_UNIT_MINUTE" },
            detail: { limit: 10, used: 25, resetTime: `${SECRET} 2026-12-03` },
          },
        ],
        usages: { limit_month_total: { used_ratio: SECRET, reset_time: SECRET } },
      }),
  });
  assert.deepEqual(frame, {
    nonce: "nonce-1",
    status: "ok",
    windows: [{ window: "five_hour", used_ratio: 1 }],
  });
}

const failure = (code) => ({ nonce: "nonce-1", status: code });
const named = (name) => Object.assign(new Error(SECRET), { name });
const rejects = (error) => async () => {
  throw error;
};

assert.deepEqual(await status({ auth: async () => undefined }), failure("no_auth"));
assert.deepEqual(
  await status({ auth: async () => ({ auth: { apiKey: SECRET } }) }),
  failure("unsupported_auth"),
);
assert.deepEqual(
  await status({ auth: async () => ({ auth: { headers: { Authorization: `Basic ${SECRET}` } } }) }),
  failure("unsupported_auth"),
);
assert.deepEqual(await status({ auth: rejects(new Error(SECRET)) }), failure("auth_refresh_failed"));
assert.deepEqual(
  await status({ fetch: async () => response(401, { error: SECRET }) }),
  failure("http_401"),
);
assert.deepEqual(await status({ fetch: async () => response(302, SECRET) }), failure("http_302"));
assert.deepEqual(await status({ fetch: async () => response(200, SECRET) }), failure("bad_json"));
assert.deepEqual(await status({ fetch: async () => response(200, "null") }), failure("bad_json"));
assert.deepEqual(await status({ fetch: rejects(named("TimeoutError")) }), failure("timeout"));
// Ответа не было вовсе: статус 0.
assert.deepEqual(await status({ fetch: rejects(named("TypeError")) }), failure("http_0"));
assert.deepEqual(
  await status({
    fetch: async () => ({ status: 200, ok: true, text: rejects(named("TimeoutError")) }),
  }),
  failure("timeout"),
);

assert.deepEqual(output, []);
rmSync(root, { recursive: true, force: true });
