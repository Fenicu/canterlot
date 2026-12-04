"""Минимальный stdio-MCP `canterlot` с инструментом approve: без него Claude Code
не принимает `--permission-prompt-tool mcp__canterlot__approve`."""

import json
import sys

for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    method = request.get("method")
    if method == "initialize":
        result = {
            "protocolVersion": request["params"]["protocolVersion"],
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "canterlot", "version": "0"},
        }
    elif method == "tools/list":
        result = {"tools": [{"name": "approve", "description": "allow", "inputSchema": {"type": "object"}}]}
    elif method == "tools/call":
        arguments = request["params"].get("arguments") or {}
        verdict = {"behavior": "allow", "updatedInput": arguments.get("input") or {}}
        result = {"content": [{"type": "text", "text": json.dumps(verdict)}]}
    else:
        result = {}
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
