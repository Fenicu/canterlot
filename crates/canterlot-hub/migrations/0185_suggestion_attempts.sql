-- Бронь и исход одной попытки подсказки для Pi, Codex и OpenCode (№214).
-- Строка живёт ровно столько, сколько разговор: удаление разговора уносит её каскадом,
-- поэтому очистка не упирается во внешний ключ и не оставляет содержимого. Ссылок на
-- commands и runs нет намеренно: удаление команд и ходов не должно ждать брони.
-- Текста подсказки, черновика, путей, ошибок и учётных данных здесь нет — только
-- идентификаторы, состояние, причина отказа и счётчики известного расхода.
create table suggestion_attempts (
  id uuid primary key,
  owner_id uuid not null references owners(id),
  conversation_id uuid not null references conversations(id) on delete cascade,
  harness text not null check (harness in ('pi', 'codex', 'opencode')),
  input_command_id uuid not null,
  execution_id uuid not null,
  execution_generation bigint not null check (execution_generation > 0),
  dispatch_attempt integer not null check (dispatch_attempt > 0),
  consent_revision bigint not null check (consent_revision > 0),
  provider text not null check (char_length(provider) between 1 and 200),
  account_binding text not null check (char_length(account_binding) between 1 and 200),
  model text not null check (char_length(model) between 1 and 200),
  state text not null check (state in
    ('reserved', 'granted', 'refused', 'cancelled', 'success', 'error', 'unknown')),
  refusal_reason text check (refusal_reason in
    ('expired', 'consent_changed', 'busy', 'paused', 'ineligible',
     'draft_changed', 'limits_changed', 'process_lost', 'dispatch_changed')),
  reserved_at timestamptz not null,
  expires_at timestamptz not null,
  granted_at timestamptz,
  settled_at timestamptz,
  settled_seq bigint,
  input_tokens bigint check (input_tokens between 0 and 1000000000000),
  output_tokens bigint check (output_tokens between 0 and 1000000000000),
  cache_read_tokens bigint check (cache_read_tokens between 0 and 1000000000000),
  cache_write_tokens bigint check (cache_write_tokens between 0 and 1000000000000),
  -- Одна попытка на исходный ход для всех устройств и ревизий согласия. Индекс же
  -- обслуживает внешний ключ разговора при удалении.
  constraint suggestion_attempts_turn unique (conversation_id, input_command_id),
  constraint suggestion_attempts_deadline check (expires_at > reserved_at),
  constraint suggestion_attempts_refusal check
    ((state = 'refused') = (refusal_reason is not null)),
  constraint suggestion_attempts_granted check
    ((granted_at is not null) = (state in ('granted', 'success', 'error', 'unknown'))),
  constraint suggestion_attempts_settled check
    ((settled_at is not null) = (state in ('success', 'error', 'unknown'))),
  constraint suggestion_attempts_settled_seq check
    ((settled_seq is null) = (settled_at is null)
     and (settled_seq is null or settled_seq > 0)),
  constraint suggestion_attempts_order check
    (granted_at is null or granted_at >= reserved_at),
  constraint suggestion_attempts_settlement_order check
    (settled_at is null or (granted_at is not null and settled_at >= granted_at)),
  -- Неизвестный исход не выдумывает ноль: счётчиков у него нет.
  constraint suggestion_attempts_usage check
    (state in ('success', 'error')
     or (input_tokens is null and output_tokens is null
         and cache_read_tokens is null and cache_write_tokens is null))
);

-- Живая подготовка или выдача одна на владельца, провайдера и аккаунт, в том числе
-- между разными CLI и устройствами. Истёкшая строка живой не считается.
create index suggestion_attempts_live
  on suggestion_attempts (owner_id, provider, account_binding)
  where state in ('reserved', 'granted');

-- Замок на пару провайдера и аккаунта: живую подготовку или выдачу получает одна
-- сторона на все CLI и устройства. Строка не хранит текста и переживает разговоры.
create table suggestion_attempt_accounts (
  owner_id uuid not null references owners(id),
  provider text not null check (char_length(provider) between 1 and 200),
  account_binding text not null check (char_length(account_binding) between 1 and 200),
  primary key (owner_id, provider, account_binding)
);

-- Предохранитель: последние неудачи хранятся временами, чтобы пауза считалась по трём
-- попыткам в пределах 30 минут, а не по расстоянию между соседними. Номер последней
-- записи упорядочивает поздние квитанции: успех старой попытки не снимает новую неудачу.
-- Строка переживает удаление разговоров, иначе перезапуск сбрасывал бы паузу.
create table suggestion_attempt_breakers (
  owner_id uuid not null references owners(id),
  harness text not null check (harness in ('pi', 'codex', 'opencode')),
  provider text not null check (char_length(provider) between 1 and 200),
  account_binding text not null check (char_length(account_binding) between 1 and 200),
  recent_failures timestamptz[] not null default '{}',
  paused_until timestamptz,
  last_seq bigint not null default 0 check (last_seq >= 0),
  primary key (owner_id, harness, provider, account_binding),
  constraint suggestion_attempt_breakers_failures check
    (cardinality(recent_failures) <= 3)
);
