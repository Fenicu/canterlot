#!/bin/sh
# Только для пробы: направляет четыре CLI на заглушку провайдера. У настоящего
# пользователя здесь были бы его входы в провайдеров (тот же том с HOME).
set -eu
STUB="${CPROBE_STUB:-http://stub:8090}"

mkdir -p "$HOME/.claude" "$HOME/.codex" "$HOME/.config/opencode" "$HOME/.pi/agent"

[ -e "$HOME/.claude/settings.json" ] || cat >"$HOME/.claude/settings.json" <<EOF
{"env": {"ANTHROPIC_BASE_URL": "$STUB", "ANTHROPIC_API_KEY": "sk-ant-probe-dummy"}}
EOF

[ -e "$HOME/.codex/config.toml" ] || cat >"$HOME/.codex/config.toml" <<EOF
model = "gpt-5.5"
model_provider = "mock"

[model_providers.mock]
name = "mock"
base_url = "$STUB/v1"
requires_openai_auth = true
wire_api = "responses"
request_max_retries = 0
stream_max_retries = 0
EOF

# Адаптер требует аккаунт (account/read не null), иначе старт кончается auth_required.
# Ключ выдуманный: запросы идут только в заглушку.
[ -e "$HOME/.codex/auth.json" ] || echo sk-probe-dummy | codex login --with-api-key >/dev/null 2>&1

[ -e "$HOME/.config/opencode/opencode.json" ] || cat >"$HOME/.config/opencode/opencode.json" <<EOF
{"update": "disable", "share": "disabled",
 "providers": {"fake": {"name": "Fake", "package": "@ai-sdk/openai-compatible",
   "settings": {"baseURL": "$STUB/v1", "apiKey": "dummy"},
   "models": {"fake-1": {"name": "fake-1", "limit": {"context": 200000, "output": 8192}, "capabilities": {"tools": true}}}}},
 "model": "fake/fake-1"}
EOF

[ -e "$HOME/.pi/agent/models.json" ] || cat >"$HOME/.pi/agent/models.json" <<EOF
{"providers": {"mock": {"name": "Mock", "baseUrl": "$STUB/v1", "api": "openai-completions", "apiKey": "dummy",
  "models": [{"id": "m", "name": "m", "reasoning": false, "input": ["text"], "contextWindow": 32000, "maxTokens": 1000}]}}}
EOF
[ -e "$HOME/.pi/agent/settings.json" ] || cat >"$HOME/.pi/agent/settings.json" <<EOF
{"defaultProvider": "mock", "defaultModel": "m", "defaultThinkingLevel": "off"}
EOF

# Каталог для сокетов и секретов: tmpfs из compose.
chmod 0700 "$XDG_RUNTIME_DIR" 2>/dev/null || true

exec canterlot-worker run --config /etc/canterlot-worker/worker.toml
