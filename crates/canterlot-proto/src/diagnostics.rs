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

// Причины отказа запуска задают сопровождение и адаптеры. Не принимаем их
// за имена событий из внешних кадров, даже когда написание совпадает.
const START_FAILURES: &[&str] = &[
    "adapter_error",
    "adapter_start_timeout",
    "agent_dir_failed",
    "agents_unavailable",
    "cli_launch_failed",
    "cli_launch_io",
    "cli_not_contained",
    "cli_not_found",
    "cli_package_broken",
    "cli_spawn_failed",
    "cli_version_failed",
    "cli_version_timeout",
    "codex_home_failed",
    "codex_home_unusable",
    "data_root_failed",
    "data_root_refused",
    "exec_dir_failed",
    "fork_failed",
    "go_catalog_pi_missing",
    "go_catalog_pi_stale",
    "go_catalog_pi_uncertain",
    "go_native_pi_agent_failed",
    "go_native_pi_auto_compaction_unverified",
    "go_native_pi_blocking_failed",
    "go_native_pi_catalog_busy",
    "go_native_pi_conflict",
    "go_native_pi_dir_invalid",
    "go_native_pi_extra_args_unsupported",
    "go_native_pi_fork_unsupported",
    "go_native_pi_harness_mismatch",
    "go_native_pi_identity_mismatch",
    "go_native_pi_login_changed",
    "go_native_pi_login_invalid",
    "go_native_pi_login_missing",
    "go_native_pi_not_started",
    "go_native_pi_probe_invalid",
    "go_native_pi_root_invalid",
    "go_native_pi_session_invalid",
    "go_native_pi_session_mismatch",
    "go_native_pi_unavailable",
    "go_opencode_draining",
    "go_opencode_harness_disabled",
    "go_opencode_identity_invalid",
    "go_opencode_lock_timeout",
    "go_opencode_profile_mismatch",
    "go_opencode_state_invalid",
    "go_opencode_warmup_aborted",
    "go_opencode_warmup_crashed",
    "go_opencode_warmup_failed",
    "go_opencode_warmup_identity_changed",
    "go_profile_account_invalid",
    "go_profile_allowed_models_invalid",
    "go_profile_binding_invalid",
    "go_profile_config_failed",
    "go_profile_config_missing",
    "go_profile_effort_unsupported",
    "go_profile_fork_unsupported",
    "go_profile_harness_disabled",
    "go_profile_harness_disallowed",
    "go_profile_key_invalid",
    "go_profile_key_revision_invalid",
    "go_profile_layout_failed",
    "go_profile_model_disallowed",
    "go_profile_model_not_in_catalog",
    "go_profile_not_found",
    "go_profile_private_tmpfs_required",
    "go_profile_projection_failed",
    "go_profile_required_mcp_unavailable",
    "go_profile_root_invalid",
    "go_profile_root_refused",
    "go_profile_rotation_busy",
    "go_profile_session_mismatch",
    "go_profile_source_changed",
    "go_profile_source_linked",
    "go_profile_source_missing",
    "go_profile_source_overpermissive",
    "go_profile_state_invalid",
    "go_profile_trusted_mcp_invalid",
    "go_registry_adapter_conflict",
    "instructions_failed",
    "instructions_missing",
    "invalid_instructions",
    "local_native_binding_invalid",
    "local_native_busy",
    "local_native_config_mismatch",
    "local_native_identity_mismatch",
    "local_native_identity_unavailable",
    "local_native_lock_unavailable",
    "local_native_machine_mismatch",
    "local_native_restore_mismatch",
    "local_native_root_invalid",
    "local_native_source_changed",
    "local_native_source_rejected",
    "local_native_source_unavailable",
    "mcp_broker_failed",
    "mcp_isolation_unsupported",
    "missing_instructions",
    "model_list_failed",
    "native_go_connections_changed",
    "native_go_connections_unavailable",
    "native_go_layout_failed",
    "native_go_login_changed",
    "native_go_login_invalid",
    "native_go_login_missing",
    "native_go_resume_owner_mismatch",
    "native_go_session_ownership_failed",
    "native_go_unavailable",
    "native_session_missing",
    "node_not_found",
    "opencode_database_busy",
    "pi_gate_unavailable",
    "pi_no_session_file",
    "pi_not_ready",
    "pi_relay_unavailable",
    "pi_settled_extensions",
    "pi_settled_named_unsupported",
    "pi_settled_socket_dir",
    "pi_settled_version",
    "resume_failed",
    "server_identity_mismatch",
    "server_not_loopback",
    "server_not_ready",
    "server_unreachable",
    "session_root_failed",
    "settings_not_applied",
    "thread_start_failed",
    "unknown_permission_mode",
    "unsupported_command",
    "workdir_not_dir",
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
    let code = fact.event_type.as_str();
    let internal = match fact.kind.as_str() {
        "start_failed" => START_FAILURES.contains(&code),
        "unknown_optional_event" => matches!(
            code,
            "codex_state_backfill"
                | "foreign_dialog_refused"
                | "gate_reply_failed"
                | "go_profile_project_config_disabled"
                | "mcp_config_invalid"
                | "multiple_choice_unavailable"
                | "openapi_changed"
                | "pi_launcher_failed"
                | "request_too_large"
                | "session_id_in_use"
                | "untested_cli_version"
        ),
        _ => false,
    };
    if !internal && !CODES.contains(&code) {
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
    fn fixed_adapter_start_and_refusal_notices_keep_their_kind() {
        for code in [
            "foreign_dialog_refused",
            "mcp_config_invalid",
            "pi_launcher_failed",
            "session_id_in_use",
            "untested_cli_version",
        ] {
            check("unknown_optional_event", code, code);
            check("start_failed", code, "unknown_reason");
        }
        check(
            "unknown_required_event",
            "request_too_large",
            "unknown_reason",
        );
        check("unknown_optional_event", "test_marker", "unknown_reason");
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
