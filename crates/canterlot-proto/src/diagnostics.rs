//! Ключ кадра и даже имя события могут содержать пользовательский текст.
//! Не переносим их ни в локальный журнал, ни в базу при повторе старого журнала.

use crate::worker::v1::AdapterDiagnostic;

pub const CAPABILITY: &str = "diagnostic_batches_v1";
pub const MAX_BATCH_BYTES: usize = 160;

pub const FIELDS: &[&str] = &[
    "code",
    "content",
    "data",
    "delta",
    "error",
    "event",
    "id",
    "index",
    "input",
    "item",
    "kind",
    "message",
    "metadata",
    "method",
    "model",
    "name",
    "output",
    "params",
    "payload",
    "reason",
    "request_id",
    "response",
    "result",
    "role",
    "sequence",
    "session_id",
    "source",
    "state",
    "status",
    "text",
    "timestamp",
    "token_count",
    "tool_call_id",
    "tool_id",
    "tool_name",
    "turn_id",
    "type",
    "usage",
    "uuid",
    "value",
    "version",
];

const CODES: &[&str] = &[
    "app_server_failed",
    "auth_required",
    "autonomous_run_unattributed",
    "background_dropped",
    "cli_init_missing",
    "cli_too_old",
    "codex_dynamic_tool_completed",
    "codex_goal_invalid",
    "codex_goal_rejected",
    "codex_home_conflict",
    "codex_server_request_resolved",
    "codex_state_backfill_stuck",
    "codex_system_error",
    "codex_warning",
    "compaction_event_dropped",
    "context_file_truncated",
    "context_file_unreadable",
    "deferred_restart_applied",
    "delegate_mcp_missing",
    "event_stream_lost",
    "extension_error",
    "final_mismatch",
    "go_profile_revision_stale",
    "history_unreadable",
    "invalid_event",
    "invalid_frame",
    "limit_fact_dropped",
    "limit_window_unsupported",
    "limits_pair_invalidated",
    "mcp_isolation_failed",
    "mcp_not_ready",
    "mcp_server_renamed",
    "mcp_tool_result",
    "mcp_unavailable",
    "media_dropped",
    "notice",
    "opencode_form_refused",
    "opencode_orphans_stopped",
    "opencode_reply_accepted",
    "oversized_frame",
    "pi_foreign_mcp",
    "pi_permission_ack",
    "pi_prompt_handled",
    "pi_prompt_queued",
    "pi_prompt_started",
    "pi_question",
    "pi_question_ack",
    "pi_rpc_diagnostic",
    "pi_rpc_write_failed",
    "pi_steer_handled",
    "prompt_queued",
    "prompt_suggestion_unsupported",
    "provider_account_disabled",
    "provider_billing",
    "provider_credential_unsupported",
    "provider_failure",
    "provider_go_access",
    "provider_invalid_request",
    "provider_quota",
    "provider_region",
    "rate_limit",
    "record_too_large",
    "request_outside_turn",
    "restart_failed",
    "resume_transcript_missing",
    "rpc_id_collision",
    "session_create_failed",
    "session_id_mismatch",
    "session_stuck",
    "session_stuck_dropped",
    "start_failed",
    "steer_cleared",
    "steer_proof_mismatch",
    "thread_closed",
    "todo_dropped",
    "todo_lane_unknown",
    "unknown_profile",
    "unknown_reason",
    "unknown_required_frame",
    "unparsed_line",
];

pub fn sanitize(fact: &mut AdapterDiagnostic) {
    if !matches!(
        fact.kind.as_str(),
        "unknown_required_event"
            | "unknown_optional_event"
            | "unknown_optional"
            | "start_failed"
            | "capability_missing"
            | "containment_survivors"
    ) {
        fact.kind = "unknown_reason".into();
        fact.event_type = "unknown_reason".into();
        fact.field_names.clear();
        return;
    }
    if !CODES.contains(&fact.event_type.as_str()) {
        fact.event_type = "unknown_reason".into();
    }
    fact.field_names
        .retain(|name| FIELDS.contains(&name.as_str()));
    fact.field_names.sort_unstable();
    fact.field_names.dedup();
    fact.field_names.truncate(32);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(kind: &str, code: &str, expected: &str) {
        let mut fact = AdapterDiagnostic {
            kind: kind.into(),
            event_type: code.into(),
            field_names: vec!["type".into(), "fixture_private_key".into(), "type".into()],
            ..Default::default()
        };
        // Запись SJ, повторная отправка и приём хабом не меняют известную причину.
        for _ in 0..3 {
            sanitize(&mut fact);
            assert_eq!(fact.kind, kind);
            assert_eq!(fact.event_type, expected, "{kind}: {code}");
            assert_eq!(fact.field_names, ["type"]);
        }
    }

    #[test]
    fn refusal_codes_survive_repeated_sanitization() {
        for code in [
            "request_outside_turn",
            "record_too_large",
            "request_too_large",
        ] {
            check("unknown_optional_event", code, code);
        }
    }

    #[test]
    fn startup_codes_survive_repeated_sanitization() {
        for code in [
            "unknown_profile",
            "mcp_isolation_unsupported",
            "instructions_missing",
            "invalid_instructions",
            "fork_failed",
            "adapter_error",
            "adapter_start_timeout",
            "go_profile_binding_invalid",
            "local_native_config_mismatch",
            "cli_not_found",
            "cli_spawn_failed",
            "thread_start_failed",
            "server_not_ready",
            "pi_not_ready",
        ] {
            check("start_failed", code, code);
        }
    }

    #[test]
    fn neighboring_labels_and_external_frame_names_are_not_internal_reasons() {
        for code in [
            "request_too_large_extra",
            "adapter_error",
            "fork_failed",
            "fixture_frame",
        ] {
            check("unknown_optional_event", code, "unknown_reason");
        }
        for code in [
            "adapter_error_private",
            "instructions_missing_extra",
            "fixture text",
            "",
        ] {
            check("start_failed", code, "unknown_reason");
        }
    }
}
