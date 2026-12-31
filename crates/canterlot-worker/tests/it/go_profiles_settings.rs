//! MCP-схема и пересылка чтения `go_profiles`: только чтение, без полей записи.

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
fn settings_go_profiles_is_read_only_schema_and_forwards_bounded_reads() {
    for (set, provider) in [
        (ToolSet::ApproveAndLimits, "claude"),
        (ToolSet::LimitsOnly, "codex"),
        (ToolSet::LimitsOnly, "opencode"),
    ] {
        let tools = listing(set, provider);
        let tools = tools.as_array().expect("tools");
        let read = tools
            .iter()
            .find(|tool| tool["name"] == "canterlot_settings")
            .expect("canterlot_settings");
        assert_eq!(read["annotations"]["readOnlyHint"], true, "{provider}");
        let description = read["description"].as_str().expect("description");
        for phrase in ["go_profiles", "go_account", "read-only", "cursor"] {
            assert!(
                description.contains(phrase),
                "{provider}: missing {phrase} in {description}"
            );
        }
        let schema = &read["inputSchema"];
        assert_eq!(schema["additionalProperties"], false, "{provider}");
        assert_eq!(
            schema["properties"]["go_account"]["type"], "string",
            "{provider}: go_account must be an optional read-only string"
        );
        assert!(
            schema["properties"]["go_account"]["description"]
                .as_str()
                .is_some_and(|text| text.contains("go_profiles")),
            "{provider}: go_account description must name go_profiles"
        );
        assert_eq!(schema["properties"]["limit"]["minimum"], 1, "{provider}");
        assert_eq!(schema["properties"]["limit"]["maximum"], 50, "{provider}");
        assert_eq!(schema["properties"]["cursor"]["type"], "string");
        assert!(schema["properties"].get("after").is_none(), "{provider}");
        assert!(schema["properties"].get("reason").is_none(), "{provider}");
        assert!(
            !schema["required"]
                .as_array()
                .is_some_and(|required| required.iter().any(|field| field == "go_account")),
            "{provider}: go_account must remain optional"
        );

        let args = json!({
            "setting": "go_profiles",
            "go_account": "go-main",
            "limit": 10,
            "cursor": "opaque-cursor"
        });
        let action = handle_rpc_with_provider(
            &json!({
                "jsonrpc": "2.0",
                "id": 9,
                "method": "tools/call",
                "params": {"name": "canterlot_settings", "arguments": args}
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
                } if arguments == args
            ),
            "{provider}: go_profiles read must forward bounded arguments unchanged"
        );
        let list_args = json!({"setting": "go_profiles", "limit": 20});
        let action = handle_rpc_with_provider(
            &json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/call",
                "params": {"name": "canterlot_settings", "arguments": list_args}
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
                } if arguments == list_args
            ),
            "{provider}: go_profiles summary read must forward"
        );

        let propose = tools
            .iter()
            .find(|tool| tool["name"] == "settings_propose")
            .expect("settings_propose");
        let propose_account = &propose["inputSchema"]["properties"]["go_account"];
        assert_eq!(propose_account["type"], "string", "{provider}");
        assert!(
            propose_account["description"]
                .as_str()
                .is_some_and(|text| text.contains("go_permissions")),
            "{provider}: go_account in propose must be limited to go_permissions"
        );
        let propose_description = propose["description"].as_str().expect("description");
        assert!(
            propose_description.contains("go_profiles")
                && propose_description.contains("read-only")
                && propose_description.contains("cannot be proposed"),
            "{provider}: propose description must explicitly refuse go_profiles"
        );
    }
}
