//! MCP-схема и пересылка явного подтверждения нативной пары Go через settings.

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
fn settings_go_native_pair_schema_and_forwarding() {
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
                .is_some_and(|name| name.contains("go_native_pair"))),
            "{provider}: no standalone go_native_pair tool"
        );
        let read = tools
            .iter()
            .find(|tool| tool["name"] == "canterlot_settings")
            .expect("canterlot_settings");
        let read_description = read["description"].as_str().expect("description");
        for phrase in ["go_native_pair", "go_pair", "action", "confirm"] {
            assert!(
                read_description.contains(phrase),
                "{provider}: read description missing {phrase}: {read_description}"
            );
        }
        let read_schema = &read["inputSchema"];
        assert_eq!(read_schema["additionalProperties"], false, "{provider}");
        assert_eq!(
            read_schema["properties"]["go_pair"]["type"], "object",
            "{provider}"
        );
        assert_eq!(
            read_schema["properties"]["go_pair"]["additionalProperties"], false,
            "{provider}"
        );
        let required = read_schema["properties"]["go_pair"]["required"]
            .as_array()
            .expect("go_pair required");
        for field in ["machine_id", "harness", "profile", "usage_source"] {
            assert!(
                required.iter().any(|item| item == field),
                "{provider}: go_pair missing required {field}"
            );
            assert_eq!(
                read_schema["properties"]["go_pair"]["properties"][field]["type"], "string",
                "{provider}: go_pair.{field}"
            );
        }
        for forbidden in [
            "revision",
            "live_revision",
            "owner_auto_allowed",
            "delegates_allowed",
            "actor",
        ] {
            assert!(
                read_schema["properties"]["go_pair"]["properties"]
                    .get(forbidden)
                    .is_none(),
                "{provider}: read go_pair must not accept {forbidden}"
            );
        }

        let propose = tools
            .iter()
            .find(|tool| tool["name"] == "settings_propose")
            .expect("settings_propose");
        let propose_description = propose["description"].as_str().expect("description");
        for phrase in ["go_native_pair", "go_pair", "confirm"] {
            assert!(
                propose_description.contains(phrase),
                "{provider}: propose description missing {phrase}: {propose_description}"
            );
        }
        let propose_schema = &propose["inputSchema"];
        assert_eq!(propose_schema["additionalProperties"], false, "{provider}");
        assert_eq!(
            propose_schema["properties"]["go_pair"]["type"], "object",
            "{provider}"
        );
        assert_eq!(
            propose_schema["properties"]["go_pair"]["additionalProperties"], false,
            "{provider}"
        );
        for forbidden in ["revision", "live_revision", "actor", "gate"] {
            assert!(
                propose_schema["properties"].get(forbidden).is_none(),
                "{provider}: propose schema must not accept {forbidden}"
            );
        }

        let pair = json!({
            "machine_id": "019a1b10-0000-7000-8000-000000000001",
            "harness": "opencode",
            "profile": "native-main",
            "usage_source": "usage-main"
        });
        let read_args = json!({"setting": "go_native_pair", "go_pair": pair});
        let action = handle_rpc_with_provider(
            &json!({
                "jsonrpc": "2.0",
                "id": 9,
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
            "{provider}: go_native_pair read must forward unchanged"
        );
        let propose_args = json!({
            "setting": "go_native_pair",
            "go_pair": pair,
            "after": {"action": "confirm"},
            "reason": "synthetic",
            "base_revision": 7,
            "read_proof": "opaque-proof",
            "operation_key": "go-pair-key"
        });
        let action = handle_rpc_with_provider(
            &json!({
                "jsonrpc": "2.0",
                "id": 10,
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
            "{provider}: go_native_pair propose must forward unchanged"
        );
    }
}
