-- Настроенные MCP-серверы не хранятся: карточка машины спрашивает их у воркера.
-- Хранится только выбор владельца «Давать делегатам»: null — не задан, действует worker.toml.
alter table machines add column delegate_mcp_servers text[];
-- Последний снимок подключённых серверов сессии для сведений о ней; null — CLI не сообщал.
alter table conversations add column mcp_servers jsonb;
