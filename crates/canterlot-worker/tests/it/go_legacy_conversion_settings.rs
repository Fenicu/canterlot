//! MCP-схема и пересылка явного перевода прежнего входа Go через настройки.

use canterlot_worker::adapter::canterlot_mcp::{
    ToolSet,
    mcp::{McpAction, ToolKind, handle_rpc_with_provider},
};
use serde_json::{Value, json};

fn listing(set: ToolSet, provider: &str) -> Value {
    let action = handle_rpc_with_provider(
        &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
        set,
        provider,
    );
    action.as_reply().expect("tools/list reply")["result"]["tools"].clone()
}

#[test]
fn settings_go_legacy_conversion_schema_and_forwarding() {
    let selector = json!({
        "kind": "conversion",
        "account": "usage-main",
        "polling_machine_id": "019a1b10-0000-7000-8000-000000000001"
    });
    for (set, provider) in [
        (ToolSet::ApproveAndLimits, "claude"),
        (ToolSet::LimitsOnly, "codex"),
        (ToolSet::LimitsOnly, "opencode"),
    ] {
        let tools = listing(set, provider);
        let tools = tools.as_array().expect("tools");
        assert!(
            !tools.iter().any(|tool| tool["name"]
                .as_str()
                .is_some_and(|name| name.contains("go_legacy_conversion"))),
            "{provider}: no standalone go_legacy_conversion tool"
        );
        let read = tools
            .iter()
            .find(|tool| tool["name"] == "canterlot_settings")
            .expect("canterlot_settings");
        let read_description = read["description"].as_str().expect("description");
        for phrase in [
            "go_legacy_conversion",
            "conversion",
            "convert",
            "go_registration",
            "go_conversion",
            "read_proof",
            "recovery",
        ] {
            assert!(
                read_description.contains(phrase),
                "{provider}: read description missing {phrase}: {read_description}"
            );
        }
        let read_schema = &read["inputSchema"];
        let propose_schema = &tools
            .iter()
            .find(|tool| tool["name"] == "settings_propose")
            .expect("settings_propose")["inputSchema"];
        for tool in [read_schema, propose_schema] {
            assert_eq!(tool["additionalProperties"], false, "{provider}");
            let schema = &tool["properties"]["go_legacy_conversion"];
            assert_eq!(schema["type"], "object", "{provider}");
            assert_eq!(schema["additionalProperties"], false, "{provider}");
            let kinds: Vec<&str> = schema["properties"]["kind"]["enum"]
                .as_array()
                .expect("go_legacy_conversion kind enum")
                .iter()
                .filter_map(Value::as_str)
                .collect();
            assert_eq!(kinds, ["conversion"], "{provider}");
            assert_eq!(
                schema["properties"]["account"]["type"], "string",
                "{provider}"
            );
            assert_eq!(
                schema["properties"]["polling_machine_id"]["type"], "string",
                "{provider}"
            );
            assert_eq!(
                schema["properties"]["polling_machine_id"]["format"], "uuid",
                "{provider}"
            );
            let required = schema["required"].as_array().expect("required");
            assert_eq!(required.len(), 3, "{provider}");
            for field in ["kind", "account", "polling_machine_id"] {
                assert!(
                    required.iter().any(|item| item == field),
                    "{provider}: go_legacy_conversion missing required {field}"
                );
            }
            for forbidden in [
                "legacy_scopes",
                "confirmation_id",
                "preview_id",
                "expected",
                "same_subscription",
                "proof",
                "read_proof",
                "action",
                "revision",
                "extra",
            ] {
                assert!(
                    schema["properties"].get(forbidden).is_none(),
                    "{provider}: go_legacy_conversion schema must not accept {forbidden}"
                );
            }
        }

        let propose = tools
            .iter()
            .find(|tool| tool["name"] == "settings_propose")
            .expect("settings_propose");
        let propose_description = propose["description"].as_str().expect("description");
        for phrase in [
            "go_legacy_conversion",
            "action",
            "convert",
            "read_proof",
            "Auto",
            "delegates",
            "recovery",
            "legacy poller",
        ] {
            assert!(
                propose_description.contains(phrase),
                "{provider}: propose description missing {phrase}: {propose_description}"
            );
        }

        let read_args = json!({
            "setting": "go_legacy_conversion",
            "go_legacy_conversion": selector,
        });
        let action = handle_rpc_with_provider(
            &json!({
                "jsonrpc": "2.0",
                "id": 21,
                "method": "tools/call",
                "params": {"name": "canterlot_settings", "arguments": read_args}
            }),
            set,
            provider,
        );
        assert!(
            matches!(
                action,
                McpAction::ToolCall {
                    kind: ToolKind::Agent { tool: "settings.read" },
                    arguments,
                    ..
                } if arguments == read_args
            ),
            "{provider}: go_legacy_conversion read must forward unchanged"
        );
        let propose_args = json!({
            "setting": "go_legacy_conversion",
            "go_legacy_conversion": selector,
            "after": {"action": "convert"},
            "reason": "synthetic legacy conversion",
            "base_revision": 4,
            "read_proof": "opaque-proof",
            "operation_key": "go-legacy-conversion-key"
        });
        let action = handle_rpc_with_provider(
            &json!({
                "jsonrpc": "2.0",
                "id": 22,
                "method": "tools/call",
                "params": {"name": "settings_propose", "arguments": propose_args}
            }),
            set,
            provider,
        );
        assert!(
            matches!(
                action,
                McpAction::ToolCall {
                    kind: ToolKind::Agent { tool: "settings.propose" },
                    arguments,
                    ..
                } if arguments == propose_args
            ),
            "{provider}: go_legacy_conversion propose must forward unchanged"
        );
        for malformed in [
            json!({"setting": "go_legacy_conversion"}),
            json!({
                "setting": "go_legacy_conversion",
                "go_legacy_conversion": {
                    "kind": "fresh",
                    "account": "usage-main",
                    "polling_machine_id": "019a1b10-0000-7000-8000-000000000001"
                }
            }),
            json!({
                "setting": "go_legacy_conversion",
                "go_legacy_conversion": {
                    "kind": "conversion",
                    "account": "usage-main",
                    "polling_machine_id": "019a1b10-0000-7000-8000-000000000001",
                    "legacy_scopes": []
                }
            }),
            json!({
                "setting": "go_legacy_conversion",
                "go_legacy_conversion": {
                    "kind": "conversion",
                    "account": "usage-main",
                    "polling_machine_id": "019a1b10-0000-7000-8000-000000000001"
                },
                "go_conversion": {
                    "kind": "conversion",
                    "account": "usage-main",
                    "polling_machine_id": "019a1b10-0000-7000-8000-000000000001"
                }
            }),
        ] {
            let action = handle_rpc_with_provider(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 23,
                    "method": "tools/call",
                    "params": {"name": "canterlot_settings", "arguments": malformed}
                }),
                set,
                provider,
            );
            assert!(
                matches!(
                    action,
                    McpAction::ToolCall {
                        kind: ToolKind::Agent { tool: "settings.read" },
                        arguments,
                        ..
                    } if arguments == malformed
                ),
                "{provider}: malformed go_legacy_conversion read must reach hub unchanged"
            );
        }
    }
}
