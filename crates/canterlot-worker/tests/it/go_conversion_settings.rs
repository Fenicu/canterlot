//! MCP-схема и пересылка read-only предпросмотра перехода Go через settings.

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
fn settings_go_conversion_schema_and_forwarding() {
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
                .is_some_and(|name| name.contains("go_conversion"))),
            "{provider}: no standalone go_conversion tool"
        );
        let read = tools
            .iter()
            .find(|tool| tool["name"] == "canterlot_settings")
            .expect("canterlot_settings");
        let read_description = read["description"].as_str().expect("description");
        for phrase in [
            "go_conversion",
            "fresh",
            "conversion",
            "recovery",
            "polling_machine_id",
            "read-only",
            "go_profiles",
            "go_native_pair",
        ] {
            assert!(
                read_description.contains(phrase),
                "{provider}: read description missing {phrase}: {read_description}"
            );
        }
        let schema = &read["inputSchema"];
        assert_eq!(schema["additionalProperties"], false, "{provider}");
        let selector = &schema["properties"]["go_conversion"];
        assert_eq!(selector["type"], "object", "{provider}");
        assert_eq!(selector["additionalProperties"], false, "{provider}");
        let kinds: Vec<&str> = selector["properties"]["kind"]["enum"]
            .as_array()
            .expect("go_conversion kind enum")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(kinds, ["fresh", "conversion", "recovery"], "{provider}");
        assert_eq!(
            selector["properties"]["account"]["type"], "string",
            "{provider}"
        );
        assert_eq!(
            selector["properties"]["polling_machine_id"]["type"], "string",
            "{provider}"
        );
        assert_eq!(
            selector["properties"]["polling_machine_id"]["format"], "uuid",
            "{provider}"
        );
        let required = selector["required"].as_array().expect("required");
        assert_eq!(required.len(), 3, "{provider}");
        for field in ["kind", "account", "polling_machine_id"] {
            assert!(
                required.iter().any(|item| item == field),
                "{provider}: go_conversion missing required {field}"
            );
        }
        for forbidden in [
            "legacy_scopes",
            "proof",
            "read_proof",
            "confirmation_id",
            "expected",
            "same_subscription",
            "preview_id",
            "action",
            "extra",
        ] {
            assert!(
                selector["properties"].get(forbidden).is_none(),
                "{provider}: go_conversion schema must not accept {forbidden}"
            );
        }
        assert!(
            schema["properties"].get("go_action").is_some()
                && schema["properties"].get("go_pair").is_some()
                && schema["properties"].get("go_account").is_some(),
            "{provider}: unrelated read selectors must stay available"
        );

        let propose = tools
            .iter()
            .find(|tool| tool["name"] == "settings_propose")
            .expect("settings_propose");
        let propose_description = propose["description"].as_str().expect("description");
        for phrase in ["go_conversion", "read-only", "cannot be proposed"] {
            assert!(
                propose_description.contains(phrase),
                "{provider}: propose description missing {phrase}: {propose_description}"
            );
        }
        assert!(
            propose["inputSchema"]["properties"]
                .get("go_conversion")
                .is_none(),
            "{provider}: propose schema must not accept go_conversion selector"
        );
        assert_eq!(
            propose["inputSchema"]["additionalProperties"], false,
            "{provider}: propose schema must stay strict"
        );

        let selector = json!({
            "kind": "recovery",
            "account": "usage-pi",
            "polling_machine_id": "019a1b10-0000-7000-8000-000000000001"
        });
        let read_args = json!({
            "setting": "go_conversion",
            "go_conversion": selector
        });
        let action = handle_rpc_with_provider(
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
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
            "{provider}: go_conversion read must forward unchanged"
        );

        for malformed in [
            json!({"setting": "go_conversion"}),
            json!({
                "setting": "go_conversion",
                "go_conversion": {
                    "kind": "fresh",
                    "account": "usage-main",
                    "polling_machine_id": "019a1b10-0000-7000-8000-000000000001",
                    "legacy_scopes": []
                }
            }),
            json!({
                "setting": "go_conversion",
                "go_conversion": {
                    "kind": "fresh",
                    "account": "usage-main",
                    "polling_machine_id": "019a1b10-0000-7000-8000-000000000001"
                },
                "proof": "opaque"
            }),
        ] {
            let action = handle_rpc_with_provider(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 2,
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
                "{provider}: malformed go_conversion read must reach hub unchanged"
            );
        }

        let propose_args = json!({
            "setting": "go_conversion",
            "after": {"action": "confirm"},
            "reason": "synthetic refusal",
            "base_revision": 0
        });
        let action = handle_rpc_with_provider(
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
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
            "{provider}: go_conversion proposal reaches hub unchanged for refusal"
        );
    }
}
