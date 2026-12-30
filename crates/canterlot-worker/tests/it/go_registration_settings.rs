//! MCP-схема и пересылка явной регистрации новой именованной пары Go через настройки.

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
fn settings_go_registration_schema_and_forwarding() {
    let selector = json!({
        "kind": "fresh",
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
                .is_some_and(|name| name.contains("go_registration"))),
            "{provider}: no standalone go_registration tool"
        );
        let read = tools
            .iter()
            .find(|tool| tool["name"] == "canterlot_settings")
            .expect("canterlot_settings");
        let read_description = read["description"].as_str().expect("description");
        for phrase in [
            "go_registration",
            "fresh",
            "register",
            "go_conversion",
            "go_profiles",
            "go_native_pair",
            "read_proof",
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
            let schema = &tool["properties"]["go_registration"];
            assert_eq!(schema["type"], "object", "{provider}");
            assert_eq!(schema["additionalProperties"], false, "{provider}");
            let kinds: Vec<&str> = schema["properties"]["kind"]["enum"]
                .as_array()
                .expect("go_registration kind enum")
                .iter()
                .filter_map(Value::as_str)
                .collect();
            assert_eq!(kinds, ["fresh"], "{provider}");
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
                    "{provider}: go_registration missing required {field}"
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
                    "{provider}: go_registration schema must not accept {forbidden}"
                );
            }
        }

        let propose = tools
            .iter()
            .find(|tool| tool["name"] == "settings_propose")
            .expect("settings_propose");
        let propose_description = propose["description"].as_str().expect("description");
        for phrase in [
            "go_registration",
            "action",
            "register",
            "read_proof",
            "Auto",
            "delegates",
        ] {
            assert!(
                propose_description.contains(phrase),
                "{provider}: propose description missing {phrase}: {propose_description}"
            );
        }

        let read_args = json!({
            "setting": "go_registration",
            "go_registration": selector,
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
            "{provider}: go_registration read must forward unchanged"
        );
        let propose_args = json!({
            "setting": "go_registration",
            "go_registration": selector,
            "after": {"action": "register"},
            "reason": "synthetic fresh registration",
            "base_revision": 4,
            "read_proof": "opaque-proof",
            "operation_key": "go-registration-key"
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
            "{provider}: go_registration propose must forward unchanged"
        );
        for malformed in [
            json!({"setting": "go_registration"}),
            json!({
                "setting": "go_registration",
                "go_registration": {
                    "kind": "conversion",
                    "account": "usage-main",
                    "polling_machine_id": "019a1b10-0000-7000-8000-000000000001"
                }
            }),
            json!({
                "setting": "go_registration",
                "go_registration": {
                    "kind": "fresh",
                    "account": "usage-main",
                    "polling_machine_id": "019a1b10-0000-7000-8000-000000000001",
                    "legacy_scopes": []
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
                "{provider}: malformed go_registration read must reach hub unchanged"
            );
        }
    }
}
