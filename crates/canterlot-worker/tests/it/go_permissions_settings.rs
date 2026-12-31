//! MCP-схема и пересылка управляемых прав аккаунта Go через settings.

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
fn settings_go_permissions_schema_and_forwarding() {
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
                .is_some_and(|name| name.contains("go_permissions"))),
            "{provider}: no standalone go_permissions tool"
        );
        let read = tools
            .iter()
            .find(|tool| tool["name"] == "canterlot_settings")
            .expect("canterlot_settings");
        let read_description = read["description"].as_str().expect("description");
        for phrase in [
            "go_permissions",
            "go_account",
            "auto_enabled",
            "delegates_allowed",
            "read_proof",
            "paid readiness",
        ] {
            assert!(
                read_description.contains(phrase),
                "{provider}: read description missing {phrase}: {read_description}"
            );
        }
        let read_schema = &read["inputSchema"];
        assert_eq!(read_schema["additionalProperties"], false, "{provider}");
        let read_account = &read_schema["properties"]["go_account"];
        assert_eq!(read_account["type"], "string", "{provider}");
        let read_account_description = read_account["description"].as_str().unwrap();
        assert!(read_account_description.contains("go_profiles"));
        assert!(read_account_description.contains("go_permissions"));

        let propose = tools
            .iter()
            .find(|tool| tool["name"] == "settings_propose")
            .expect("settings_propose");
        let propose_description = propose["description"].as_str().expect("description");
        for phrase in [
            "go_permissions",
            "go_account",
            "auto_enabled",
            "delegates_allowed",
            "read_proof",
            "owner",
        ] {
            assert!(
                propose_description.contains(phrase),
                "{provider}: propose description missing {phrase}: {propose_description}"
            );
        }
        let propose_schema = &propose["inputSchema"];
        assert_eq!(propose_schema["additionalProperties"], false, "{provider}");
        let propose_account = &propose_schema["properties"]["go_account"];
        assert_eq!(propose_account["type"], "string", "{provider}");
        assert!(
            propose_account["description"]
                .as_str()
                .is_some_and(|text| text.contains("go_permissions")),
            "{provider}: propose go_account must name go_permissions"
        );
        for forbidden in [
            "revision",
            "live_revision",
            "auto_enabled",
            "delegates_allowed",
        ] {
            assert!(
                propose_schema["properties"].get(forbidden).is_none(),
                "{provider}: propose schema must not accept top-level {forbidden}"
            );
        }

        let read_args = json!({
            "setting": "go_permissions",
            "go_account": "usage-main"
        });
        let action = handle_rpc_with_provider(
            &json!({
                "jsonrpc": "2.0",
                "id": 31,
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
            "{provider}: go_permissions read must forward unchanged"
        );
        let propose_args = json!({
            "setting": "go_permissions",
            "go_account": "usage-main",
            "after": {"delegates_allowed": false},
            "reason": "synthetic managed permission toggle",
            "base_revision": 3,
            "read_proof": "opaque-proof",
            "operation_key": "go-permissions-key"
        });
        let action = handle_rpc_with_provider(
            &json!({
                "jsonrpc": "2.0",
                "id": 32,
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
            "{provider}: go_permissions propose must forward unchanged"
        );
        for malformed in [
            json!({"setting": "go_permissions"}),
            json!({"setting": "go_permissions", "go_account": "usage-main", "after": {
                "auto_enabled": true, "delegates_allowed": true
            }}),
            json!({"setting": "go_permissions", "go_account": "usage-main", "after": {
                "auto_enabled": true, "extra": 1
            }}),
        ] {
            let tool = if malformed.get("after").is_some() {
                "settings_propose"
            } else {
                "canterlot_settings"
            };
            let action = handle_rpc_with_provider(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 33,
                    "method": "tools/call",
                    "params": {"name": tool, "arguments": malformed}
                }),
                set,
                provider,
            );
            let expected_tool = if tool == "settings_propose" {
                "settings.propose"
            } else {
                "settings.read"
            };
            assert!(
                matches!(
                    action,
                    McpAction::ToolCall {
                        kind: ToolKind::Agent { tool: got },
                        arguments,
                        ..
                    } if got == expected_tool && arguments == malformed
                ),
                "{provider}: malformed go_permissions args must reach hub unchanged"
            );
        }
    }
}
