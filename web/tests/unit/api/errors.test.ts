import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { describe, it, expect } from "vitest";
import {
  describeError,
  errorText,
  modelNotInCatalogText,
  REASON_TEXT,
  type ErrorAction,
  type ErrorReason,
} from "#lib/api/errors.js";
import { ApiError, AuthRequired, HUB_UNAVAILABLE, NetworkError } from "#lib/api/http.js";
import type { components } from "#lib/api/generated/openapi.js";

type ErrorCode = components["schemas"]["ErrorCode"];

const ALL_ERROR_CODES: ErrorCode[] = [
  "unauthenticated",
  "invalid_credentials",
  "too_many_attempts",
  "session_revoked",
  "session_expired",
  "reauth_required",
  "wrong_password",
  "qr_expired",
  "qr_approvals_exhausted",
  "passkey_rejected",
  "no_passkeys",
  "passkeys_unavailable",
  "origin_rejected",
  "invalid_request",
  "invalid_offset",
  "not_found",
  "method_not_allowed",
  "idempotency_conflict",
  "draft_revision_conflict",
  "decision_conflict",
  "request_not_open",
  "decision_invalid",
  "cloud_hours_out_of_range",
  "resource_limit",
  "not_implemented",
  "too_many_requests",
  "db_unavailable",
  "internal",
  "queue_full",
  "conversation_closed",
  "execution_already_live",
  "invalid_state",
  "not_pending",
  "schedule_time_out_of_range",
  "too_many_scheduled",
  "schedule_invalid",
  "schedule_revision_conflict",
  "machine_not_found",
  "machine_unavailable",
  "machine_is_runner",
  "machine_not_pending",
  "ca_unavailable",
  "enroll_endpoint_missing",
  "machine_offline",
  "session_not_running",
  "not_open",
  "not_delivered",
  "limit",
  "capability_missing",
  "limits_mismatch",
  "harness_unknown",
  "harness_auth_required",
  "model_unknown",
  "model_not_in_catalog",
  "effort_not_allowed",
  "permission_mode_unknown",
  "codex_sandbox_unavailable",
  "settings_midsession_unsupported",
  "profile_unknown",
  "workdir_not_allowed",
  "resume_harness_unsupported",
  "group_not_found",
  "group_name_taken",
  "archive_active",
  "conversation_deleted",
  "conversation_live",
  "attachment_not_ready",
  "attachment_not_uploadable",
  "attachment_unsupported",
  "attachment_unavailable",
  "offset_mismatch",
  "upload_in_progress",
  "checksum_mismatch",
  "attachment_conflict",
  "preset_not_found",
  "preset_builtin",
  "preset_revision_conflict",
  "preset_title_taken",
  "preset_limit_reached",
  "preset_invalid",
  "message_snippet_not_found",
  "message_snippet_revision_conflict",
  "message_snippet_title_taken",
  "message_snippet_limit_reached",
  "message_snippet_invalid",
  "spawn_whitelist_invalid",
  "stale_revision",
  "system_conversation",
  "limit_settings_invalid",
  "limit_sources_invalid",
  "limit_sources_conflict",
  "go_accounts_invalid",
  "go_accounts_conflict",
  "provider_billing_invalid",
  "routing_policy_invalid",
  "routing_policy_conflict",
  "task_type_unknown",
  "no_executor_available",
  "machine_busy",
  "not_delegated",
  "worktree_removed",
  "worktree_not_removed",
  "too_many_terms",
  "term_empty",
  "term_too_long",
  "duplicate_term",
  "version_conflict",
  "looks_like_secret",
  "subject_exists",
  "domain_full",
  "bad_level",
  "changed_on_disk",
  "too_large",
  "invalid_encoding",
  "symlink",
  "not_regular",
  "outside_root",
  "parent_missing",
  "create_not_allowed",
  "not_latest",
  "not_enabled",
  "unavailable",
  "running",
  "half_updated",
  "downgrade_refused",
  "unknown_release",
  "no_restore",
  "environment_mismatch",
  "low_disk",
  "verify_failed",
  "file_dropped",
  "prepare_timeout",
  "updater_rejected",
  "benchmarks_refresh_too_soon",
  "benchmarks_budget_low",
  "benchmarks_disabled",
];

const VALID_ACTIONS: ErrorAction[] = [
  "retry_same_key",
  "new_operation",
  "restore_connection",
  "check_acceptance",
  "stop_process",
  "sign_in_again",
  "reload",
  "none",
];

describe("api/errors", () => {
  it("every_published_error_code_has_a_russian_message", () => {
    const spec = JSON.parse(
      readFileSync(resolve(process.cwd(), "../docs/api/openapi.json"), "utf8"),
    ) as {
      components: { schemas: { ErrorCode: { enum: string[] } } };
    };
    const codes = spec.components.schemas.ErrorCode.enum;
    expect(new Set(codes)).toEqual(new Set(ALL_ERROR_CODES));
    for (const code of codes) {
      const desc = describeError(
        new ApiError(
          400,
          code as ErrorCode,
          "server",
          "browser",
          "never",
          "corr-spec",
        ),
      );
      expect(desc.message).toMatch(/\p{Script=Cyrillic}/u);
      expect(desc.message).not.toContain("Непредвиденная");
    }
  });

  it("error_actions_cover_every_code_in_the_api_error_table", () => {
    expect(ALL_ERROR_CODES.length).toBe(136);

    for (const code of ALL_ERROR_CODES) {
      const err = new ApiError(
        400,
        code,
        "Server text",
        "browser",
        "never",
        "corr-123",
      );
      const desc = describeError(err);

      expect(VALID_ACTIONS).toContain(desc.action);
      expect(desc.message).toBeTruthy();
      expect(typeof desc.message).toBe("string");
      // Must not be the fallback message
      expect(desc.message).not.toContain("Непредвиденная");
      expect(desc.correlationId).toBe("corr-123");
      if (desc.action === "none") expect(desc.actionLabel).toBeNull();
      else expect(typeof desc.actionLabel).toBe("string");
    }
  });

  it("handles_unknown_or_generic_errors_with_fallback_and_correlation_id", () => {
    const unknownApiErr = new ApiError(
      500,
      "some_new_code" as ErrorCode,
      "msg",
      "hub_db",
      "never",
      "corr-456",
    );
    const desc = describeError(unknownApiErr);
    expect(desc.action).toBe("none");
    expect(desc.actionLabel).toBeNull();
    expect(desc.message).toContain("corr-456");
    expect(desc.correlationId).toBe("corr-456");

    const genericErr = new Error("Random failure");
    const desc2 = describeError(genericErr);
    expect(desc2.action).toBe("none");
    expect(desc2.actionLabel).toBeNull();
    expect(desc2.message).toContain("Непредвиденная");
    expect(desc2.correlationId).toBeUndefined();
  });

  it("error_actions_follow_auth_network_and_the_retry_field", () => {
    const auth = describeError(new AuthRequired("unauthenticated"));
    expect(auth.action).toBe("sign_in_again");
    expect(auth.actionLabel).toBe("Войти снова");

    const offline = describeError(new NetworkError("timeout"));
    expect(offline.action).toBe("restore_connection");

    const unknown = new ApiError(
      503,
      "brand_new" as ErrorCode,
      "later",
      "hub_db",
      "safe_same_key",
      "corr-retry",
    );
    const retried = describeError(unknown);
    expect(retried.action).toBe("retry_same_key");
    expect(retried.correlationId).toBe("corr-retry");
  });

  it("model_not_in_catalog_names_the_model_and_points_at_the_catalog", () => {
    expect(modelNotInCatalogText("opencode-go/x")).toBe(
      "Модели нет в каталоге машины: opencode-go/x. Включите провайдера в «Модели OpenCode»",
    );
    expect(modelNotInCatalogText()).toBe(
      "Модели нет в каталоге машины. Включите провайдера в «Модели OpenCode»",
    );
  });

  it("named_conversation_explains_the_named_chat_restriction", () => {
    expect(REASON_TEXT.named_conversation).toBe(
      "Сессия привязана к именованному профилю OpenCode Go: обычные отправка и запуск недоступны",
    );
    expect(
      errorText(
        new ApiError(409, "invalid_state", "Действие недопустимо", "delivery", "never", "c", {
          reason: "named_conversation",
        }),
        "Не вышло",
      ),
    ).toBe(REASON_TEXT.named_conversation);
  });

  it("error_text_never_shows_a_latin_code_to_the_owner", () => {
    expect(errorText(new NetworkError("timeout"), "Не вышло")).toBe("Нет связи с хабом");
    expect(errorText(new Error("empty_conversation"), "Не вышло")).toBe("Не вышло");
    expect(errorText(new Error("Загрузка отменена"), "Не вышло")).toBe("Загрузка отменена");
    expect(errorText("строка", "Не вышло")).toBe("Не вышло");
  });

  it("proxy_outage_reads_as_hub_unavailable_and_auth_without_latin_reason", () => {
    expect(errorText(new NetworkError(HUB_UNAVAILABLE), "Не вышло")).toBe("Хаб недоступен, повторяю");
    expect(describeError(new NetworkError(HUB_UNAVAILABLE)).message).toBe("Хаб недоступен, повторяю");
    expect(errorText(new AuthRequired("unauthenticated"), "Не вышло")).toBe("Сессия истекла, войдите снова");
  });

  it("every_published_reason_has_a_russian_message_and_wins_over_the_code", () => {
    const reasons = JSON.parse(
      readFileSync(resolve(process.cwd(), "../docs/api/openapi.json"), "utf8"),
    ).components.schemas.ErrorReason.enum as string[];
    expect(Object.keys(REASON_TEXT).sort()).toEqual([...reasons].sort());
    for (const reason of reasons) {
      const err = new ApiError(409, "invalid_state", "Действие недопустимо", "delivery", "never", "c", {
        reason: reason as ErrorReason,
      });
      expect(errorText(err, "Не вышло")).toMatch(/[А-Яа-яЁё]/);
      expect(errorText(err, "Не вышло")).toBe(REASON_TEXT[reason as ErrorReason]);
    }
  });

  it("unknown_code_falls_back_to_the_hub_message_not_no_connection", () => {
    const err = new ApiError(409, "brand_new" as ErrorCode, "Новая ошибка хаба", "browser", "never", "c-1");
    expect(errorText(err, "Не вышло")).toBe("Новая ошибка хаба");
    const latin = new ApiError(409, "brand_new" as ErrorCode, "new error", "browser", "never", "c-2");
    expect(errorText(latin, "Не вышло")).toBe("Непредвиденная ошибка хаба, код запроса c-2");
  });
});
