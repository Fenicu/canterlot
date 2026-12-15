import { clock } from "#lib/clock.js";
import type { components } from "#lib/api/generated/openapi.js";

class HttpHealthTracker {
  #lastOkAt: number | null = null;

  get lastOkAt(): number | null {
    return this.#lastOkAt;
  }

  /** Совместимость с уже написанными проверками. */
  get lastSuccessAt(): number {
    return this.#lastOkAt ?? 0;
  }

  recordSuccess(timestamp = Date.now()): void {
    this.#lastOkAt = timestamp;
  }

  reset(): void {
    this.#lastOkAt = null;
  }
}

export const httpHealth = new HttpHealthTracker();

export type ErrorCode = components["schemas"]["ErrorCode"];
export type ErrorScope = components["schemas"]["ErrorScope"];
export type Retry = components["schemas"]["Retry"];
export type ErrorDetails = components["schemas"]["ErrorDetails"];
export type ErrorEnvelope = components["schemas"]["ErrorEnvelope"];

export class ApiError extends Error {
  readonly status: number;
  readonly code: ErrorCode;
  readonly scope: ErrorScope;
  readonly retry: Retry;
  readonly correlationId: string;
  readonly details?: ErrorDetails;
  readonly headers?: Headers;

  constructor(
    status: number,
    code: ErrorCode,
    message: string,
    scope: ErrorScope,
    retry: Retry,
    correlationId: string,
    details?: ErrorDetails,
    headers?: Headers,
  ) {
    super(message);
    this.name = "ApiError";
    this.status = status;
    this.code = code;
    this.scope = scope;
    this.retry = retry;
    this.correlationId = correlationId;
    this.details = details;
    this.headers = headers;
  }
}

export class NetworkError extends Error {
  constructor(
    message = "Сетевая ошибка при выполнении запроса",
    options?: ErrorOptions,
  ) {
    super(message, options);
    this.name = "NetworkError";
  }
}

/** Код ответа 401, после которого нужен вход. */
export type SignOutCode = "unauthenticated" | "session_expired" | "session_revoked";

export class AuthRequired extends Error {
  readonly reason: SignOutCode;
  /** Причина отзыва из `details.reason` при `session_revoked`. */
  readonly revokeReason?: string;

  constructor(reason: SignOutCode, revokeReason?: string) {
    super(
      reason === "session_revoked"
        ? "Сеанс завершён, войдите снова"
        : "Сессия истекла, войдите снова",
    );
    this.name = "AuthRequired";
    this.reason = reason;
    this.revokeReason = revokeReason;
  }
}

/** Прокси ответил своей страницей ошибки или хаб не поднялся: повтор, а не вход. */
export const HUB_UNAVAILABLE = "hub_unavailable";

const SIGN_OUT_CODES = new Set<string>(["unauthenticated", "session_expired", "session_revoked"]);

/**
 * Ответ 401 хаба: код конверта и причина отзыва. `invalid_credentials` на публичных
 * путях входа остаётся обычной ошибкой формы, а не выходом из приложения.
 */
export function signOutOf(body: unknown): { code: SignOutCode; reason?: string } | null {
  const error = (body as { error?: { code?: unknown; details?: { reason?: unknown } } } | null)?.error;
  const code = typeof error?.code === "string" ? error.code : "unauthenticated";
  if (!SIGN_OUT_CODES.has(code)) return null;
  const reason = typeof error?.details?.reason === "string" ? error.details.reason : undefined;
  return { code: code as SignOutCode, reason };
}

/**
 * Ответ не от хаба или отказ сеанса. 401 с кодом выхода бросает AuthRequired и помечает
 * сессию истёкшей; HTML или переадресация на адрес API значат, что хаба за прокси нет.
 */
export async function screenForeign(
  response: Response,
  path: string,
): Promise<void> {
  const status = response.status;
  if (status === 401) {
    const body: unknown = await response
      .clone()
      .json()
      .catch(() => null);
    const out = signOutOf(body);
    if (!out) return;
    session.expire(out.code, out.reason);
    throw new AuthRequired(out.code, out.reason);
  }
  if (
    (response as Response & { type?: string }).type === "opaqueredirect" ||
    (status >= 300 && status < 400 && status !== 304)
  )
    throw new NetworkError(HUB_UNAVAILABLE);
  const contentType = response.headers?.get("Content-Type") ?? "";
  if (path.includes("/api/") && contentType.includes("text/html"))
    throw new NetworkError(HUB_UNAVAILABLE);
}

/** Ошибка без конверта хаба: 5xx значит прокси без хаба за ним. */
export function envelopeMissing(status: number): NetworkError {
  return new NetworkError(
    status >= 500 ? HUB_UNAVAILABLE : "response_without_envelope",
  );
}

/**
 * Итог проверки входа: истёкшей сессия считается только по явному отказу,
 * сетевая ошибка не должна останавливать переподключение.
 */
export function authProbeResult(error: unknown): "expired" | "down" {
  return error instanceof AuthRequired ? "expired" : "down";
}

/** Отзыв владельцем, другим устройством, сервером или сменой пароля стирает данные устройства. */
const WIPE_REASONS = new Set(["owner", "others", "server", "password_changed", "cascade"]);

export interface SignOut {
  code: SignOutCode;
  reason?: string;
  wipe: boolean;
}

export function signOutCause(code: SignOutCode, reason?: string): SignOut {
  return { code, reason, wipe: code === "session_revoked" && reason !== undefined && WIPE_REASONS.has(reason) };
}

class SessionManager {
  state: "ok" | "expired" = "ok";
  /** Почему нужен вход; пусто, пока сеанс жив. */
  cause: SignOut | null = null;
  #listeners = new Set<(cause: SignOut | null) => void>();

  /** Хаб отказал сеансу: оболочка показывает страницу входа, а при отзыве стирает данные. */
  expire(code: SignOutCode, reason?: string): void {
    this.state = "expired";
    const next = signOutCause(code, reason);
    // Стирание не отменяется более мягким отказом следующего запроса.
    if (this.cause?.wipe && !next.wipe) return;
    if (this.cause && this.cause.code === next.code && this.cause.reason === next.reason) return;
    this.cause = next;
    for (const listener of this.#listeners) listener(next);
  }

  /** Запрос с сеансом прошёл: вход снова есть (например, вошли в другой вкладке). */
  restore(): void {
    this.state = "ok";
    if (!this.cause) return;
    this.cause = null;
    for (const listener of this.#listeners) listener(null);
  }

  subscribe(listener: (cause: SignOut | null) => void): () => void {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  }

  reset(): void {
    this.state = "ok";
    this.cause = null;
  }

  serverNow(): number {
    return clock.serverNow();
  }
}

export const session = new SessionManager();

export type HttpMethod = "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD";

export interface HttpOptions {
  idempotencyKey?: string;
  correlationId?: string;
  headers?: Record<string, string> | Headers;
  signal?: AbortSignal;
  timeoutMs?: number;
}

export type RequestOptions = HttpOptions;

export interface HttpResponse<T = unknown> {
  status: number;
  headers: Headers;
  data: T;
}

const RETRIES = new Set<Retry>([
  "safe_same_key",
  "explicit_new_operation",
  "after_condition",
  "never",
]);
const SCOPES = new Set<ErrorScope>([
  "browser",
  "auth",
  "hub_db",
  "delivery",
  "worker_disk",
  "cli_start",
  "adapter_protocol",
  "agent_service",
]);

const CONTENT_PATCH = /^\/api\/v1\/attachments\/[^/]+\/content$/;
const DRAFT_PUT = /^\/api\/v1\/conversations\/[^/]+\/draft$/;
const MARK_READ = /^\/api\/v1\/conversations\/[^/]+\/read$/;
const LIMITS_REFRESH = /^\/api\/v1\/limits\/refresh$/;
// Предпросмотр маршрута только читает: хаб принимает его без ключа идемпотентности.
const ROUTING_PREVIEW = /^\/api\/v1\/routing-policy\/preview$/;
const SCHEDULE_PREVIEW = /^\/api\/v1\/schedules\/preview$/;
// Предпросмотр привязки источника лимитов читает снимок и ничего не пишет.
const LIMIT_SOURCE_PREVIEW = /^\/api\/v1\/limit-sources\/preview$/;
// Поиск по истории читает, а не меняет: POST только прячет запрос из адреса.
const HISTORY_SEARCH = /^\/api\/v1\/search$/;
// Закладка ставится и снимается по самой цели: повтор того же запроса даёт тот же итог.
const BOOKMARK_WRITE =
  /^\/api\/v1\/conversations\/[^/]+\/bookmarks\/(?:input|block)\/[^/]+$/;
// Прогрев идемпотентен сам и ограничен слотом на владельца: ключ повтора не нужен.
const DICTATION_WARM = /^\/api\/v1\/dictation\/warm$/;
// Запись инструкций охраняет base_digest: повтор после успеха даёт changed_on_disk,
// а не вторую запись, поэтому ключ идемпотентности не нужен.
const OWNER_FILE_PUT = /^\/api\/v1\/machines\/[^/]+\/owner-instructions\/file$/;
const PROJECT_FILE_PUT = /^\/api\/v1\/conversations\/[^/]+\/instructions\/[^/]+$/;
// Правки MCP несут секреты в теле, поэтому хаб намеренно не хранит их для повтора.
const MCP_ADD = /^\/api\/v1\/machines\/[^/]+\/mcp-servers$/;
const MCP_EDIT = /^\/api\/v1\/machines\/[^/]+\/mcp-servers\/[^/]+$/;
const MCP_ENABLED = /^\/api\/v1\/machines\/[^/]+\/mcp-servers\/[^/]+\/enabled$/;
// Настройка моделей OpenCode: замена и сброс идемпотентны сами, предпросмотр ничего не меняет.
const OPENCODE_CATALOG = /^\/api\/v1\/machines\/[^/]+\/opencode-catalog$/;
const OPENCODE_PREVIEW = /^\/api\/v1\/machines\/[^/]+\/opencode-catalog\/preview$/;
// Вход OpenCode: повторный старт возвращает ту же попытку, отмена идемпотентна.
const OPENCODE_LOGIN = /^\/api\/v1\/machines\/[^/]+\/harnesses\/opencode\/login$/;

export function requestPathname(path: string): string {
  const bare = path.split("#")[0]?.split("?")[0] ?? path;
  if (bare.startsWith("/")) return bare;
  try {
    return new URL(bare).pathname;
  } catch {
    return bare;
  }
}

function isMutationExempt(method: HttpMethod, path: string): boolean {
  const pathname = requestPathname(path);
  // Вход и сеансы идемпотентны сами, а запросы с паролем хаб не хранит для повтора.
  if (pathname.startsWith("/api/v1/auth/")) return true;
  if (method === "PATCH" && CONTENT_PATCH.test(pathname)) return true;
  if (method === "POST" && MARK_READ.test(pathname)) return true;
  if (method === "POST" && LIMITS_REFRESH.test(pathname)) return true;
  if (method === "POST" && ROUTING_PREVIEW.test(pathname)) return true;
  if (method === "POST" && SCHEDULE_PREVIEW.test(pathname)) return true;
  if (method === "POST" && LIMIT_SOURCE_PREVIEW.test(pathname)) return true;
  if (method === "POST" && HISTORY_SEARCH.test(pathname)) return true;
  // Полная замена черновика идемпотентна: повтор того же тела даёт тот же текст.
  if (method === "PUT" && DRAFT_PUT.test(pathname)) return true;
  if ((method === "PUT" || method === "DELETE") && BOOKMARK_WRITE.test(pathname)) return true;
  if (method === "POST" && DICTATION_WARM.test(pathname)) return true;
  if (method === "PUT" && (OWNER_FILE_PUT.test(pathname) || PROJECT_FILE_PUT.test(pathname)))
    return true;
  if (method === "POST" && MCP_ADD.test(pathname)) return true;
  if ((method === "PUT" || method === "DELETE") && MCP_EDIT.test(pathname)) return true;
  if (method === "PUT" && MCP_ENABLED.test(pathname)) return true;
  if ((method === "PUT" || method === "DELETE") && OPENCODE_CATALOG.test(pathname)) return true;
  if (method === "POST" && OPENCODE_PREVIEW.test(pathname)) return true;
  if ((method === "POST" || method === "PATCH" || method === "DELETE") && OPENCODE_LOGIN.test(pathname))
    return true;
  return false;
}

export function envelopeOf(value: unknown): ErrorEnvelope["error"] | undefined {
  if (!value || typeof value !== "object") return undefined;
  const error = (value as { error?: unknown }).error;
  if (!error || typeof error !== "object") return undefined;
  const body = error as Record<string, unknown>;
  // Новый код или область от хаба новее вкладки всё равно ошибка хаба, а не обрыв связи.
  if (typeof body.code !== "string" || body.code.length === 0) return undefined;
  if (typeof body.message !== "string") return undefined;
  if (typeof body.scope !== "string") return undefined;
  if (typeof body.retry !== "string") return undefined;
  if (
    typeof body.correlation_id !== "string" ||
    body.correlation_id.length === 0
  )
    return undefined;
  return {
    ...(error as ErrorEnvelope["error"]),
    scope: SCOPES.has(body.scope as ErrorScope)
      ? (body.scope as ErrorScope)
      : "browser",
    retry: RETRIES.has(body.retry as Retry) ? (body.retry as Retry) : "never",
  };
}

export async function http<T = unknown>(
  method: HttpMethod,
  path: string,
  body?: unknown,
  options?: HttpOptions,
): Promise<HttpResponse<T>> {
  const isMutation = ["POST", "PUT", "PATCH", "DELETE"].includes(method);
  if (
    isMutation &&
    !isMutationExempt(method, path) &&
    !options?.idempotencyKey
  ) {
    throw new Error(
      `Мутирующий запрос ${method} ${path} требует idempotencyKey`,
    );
  }

  const correlationId = options?.correlationId ?? crypto.randomUUID();
  const headers = new Headers(options?.headers);
  headers.set("X-Canterlot-Client", "1");
  headers.set("X-Correlation-Id", correlationId);

  if (options?.idempotencyKey) {
    headers.set("Idempotency-Key", options.idempotencyKey);
  }

  let requestBody: BodyInit | null | undefined = null;
  if (body !== undefined && body !== null) {
    if (
      body instanceof Uint8Array ||
      body instanceof Blob ||
      body instanceof FormData ||
      typeof body === "string"
    ) {
      requestBody = body as BodyInit;
    } else {
      if (!headers.has("Content-Type")) {
        headers.set("Content-Type", "application/json");
      }
      requestBody = JSON.stringify(body);
    }
  }

  const contentPatch =
    method === "PATCH" && CONTENT_PATCH.test(requestPathname(path));
  const defaultTimeout = contentPatch
    ? undefined
    : isMutation
      ? 30_000
      : 15_000;
  const timeoutMs = options?.timeoutMs ?? defaultTimeout;
  const timeoutController = new AbortController();
  let timeoutId: ReturnType<typeof setTimeout> | undefined;
  if (timeoutMs !== undefined) {
    timeoutId = setTimeout(() => timeoutController.abort(), timeoutMs);
  }
  const signal =
    options?.signal && timeoutMs !== undefined
      ? AbortSignal.any([options.signal, timeoutController.signal])
      : (options?.signal ??
        (timeoutMs !== undefined ? timeoutController.signal : undefined));

  const sentAt = Date.now();
  let response: Response;

  try {
    response = await fetch(path, {
      method,
      headers,
      body: requestBody,
      credentials: "same-origin",
      redirect: "manual",
      signal,
    });
  } catch (err) {
    if (timeoutId) clearTimeout(timeoutId);
    if (err instanceof Error && err.name === "AbortError") {
      if (options?.signal?.aborted) throw err;
      throw new NetworkError("timeout", { cause: err });
    }
    throw new NetworkError(
      err instanceof Error ? err.message : "Network request failed",
      {
        cause: err,
      },
    );
  }

  const receivedAt = Date.now();

  const consume = async <R>(work: () => Promise<R>): Promise<R> => {
    return await new Promise<R>((resolve, reject) => {
      const fail = (err: unknown) => {
        if (options?.signal?.aborted) {
          reject(
            options.signal.reason instanceof Error
              ? options.signal.reason
              : err,
          );
          return;
        }
        if (timeoutController.signal.aborted) {
          reject(
            new NetworkError("timeout", {
              cause: err instanceof Error ? err : undefined,
            }),
          );
          return;
        }
        if (
          err instanceof NetworkError ||
          err instanceof ApiError ||
          err instanceof AuthRequired
        ) {
          reject(err);
          return;
        }
        reject(
          new NetworkError("invalid_response", {
            cause: err instanceof Error ? err : undefined,
          }),
        );
      };
      if (timeoutMs !== undefined) {
        if (timeoutController.signal.aborted) {
          fail(new NetworkError("timeout"));
          return;
        }
        timeoutController.signal.addEventListener(
          "abort",
          () => fail(new NetworkError("timeout")),
          { once: true },
        );
      }
      options?.signal?.addEventListener(
        "abort",
        () => fail(options.signal?.reason),
        { once: true },
      );
      work().then(resolve, fail);
    });
  };

  try {
    const serverTimeHeader = response.headers.get("X-Server-Time-Ms");
    if (serverTimeHeader) {
      const serverTimeMs = Number(serverTimeHeader);
      if (!isNaN(serverTimeMs)) {
        clock.update(serverTimeMs, sentAt, receivedAt);
      }
    }

    await consume(() => screenForeign(response, path));

    const contentType = response.headers.get("Content-Type") ?? "";

    if (!response.ok) {
      let errorBody: ErrorEnvelope["error"] | undefined;
      try {
        errorBody = envelopeOf(await consume(() => response.json()));
      } catch (err) {
        if (err instanceof NetworkError && err.message === "timeout") throw err;
        errorBody = undefined;
      }

      if (!errorBody) throw envelopeMissing(response.status);

      throw new ApiError(
        response.status,
        errorBody.code,
        errorBody.message,
        errorBody.scope,
        errorBody.retry,
        errorBody.correlation_id,
        errorBody.details,
        response.headers,
      );
    }

    httpHealth.recordSuccess(receivedAt);
    // Публичные пути входа отвечают и без сеанса: их успех вход не возвращает.
    if (!requestPathname(path).startsWith("/api/v1/auth/")) session.restore();

    if (
      response.status === 204 ||
      response.headers.get("Content-Length") === "0"
    ) {
      return {
        status: response.status,
        headers: response.headers,
        data: undefined as T,
      };
    }

    if (contentType.includes("application/json")) {
      const data = (await consume(() => response.json())) as T;
      return {
        status: response.status,
        headers: response.headers,
        data,
      };
    }

    if (
      contentType.includes("application/octet-stream") ||
      contentType.startsWith("image/")
    ) {
      const data = (await consume(() => response.arrayBuffer())) as T;
      return {
        status: response.status,
        headers: response.headers,
        data,
      };
    }

    return {
      status: response.status,
      headers: response.headers,
      data: (await consume(() => response.text())) as unknown as T,
    };
  } finally {
    if (timeoutId) clearTimeout(timeoutId);
  }
}
