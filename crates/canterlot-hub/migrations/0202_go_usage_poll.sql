-- Прямой опрос OpenCode Go: отдельное состояние пары, неизменяемая попытка,
-- атомарные авторитетные снимки и последовательность завершений. Строки старого
-- канала лимитов не переписываются; проекции в provider_limits и limit_snapshots
-- обновляются только в транзакции публикации снимка.

-- Одна строка на пару (владелец, opencode, account). Текущий выбранный источник
-- (source_*) меняется под замком пары отдельно от неизменяемых полей активной
-- попытки (attempt_*). completion_seq двигает только владелец завершений; начало
-- попытки копирует его в attempt_cutoff, а успешный ответ покрывает не больше
-- своего стартового cutoff. pending_refresh схлопывает повторные требования,
-- включая пришедшие во время уже идущего HTTP-обмена.
create table go_usage_poll_state (
  owner_id uuid not null references owners(id) on delete cascade,
  provider text not null default 'opencode' check (provider = 'opencode'),
  account text not null check (account ~ '^[a-z0-9-]{1,40}$'),
  source_machine_id uuid,
  source_profile_id uuid,
  source_binding_revision uuid,
  completion_seq bigint not null default 0 check (completion_seq >= 0),
  latest_attempt bigint not null default 0 check (latest_attempt >= 0),
  outstanding_attempt bigint check (outstanding_attempt is null or outstanding_attempt > 0),
  attempt_machine_id uuid,
  attempt_profile_id uuid,
  attempt_binding_revision uuid,
  attempt_connection_id uuid,
  attempt_restore_generation uuid,
  attempt_started_at timestamptz,
  attempt_reply_deadline timestamptz,
  attempt_cutoff bigint check (attempt_cutoff is null or attempt_cutoff >= 0),
  pending_refresh boolean not null default false,
  next_due_at timestamptz,
  covered_completion_seq bigint not null default 0 check (covered_completion_seq >= 0),
  last_success_attempt bigint check (last_success_attempt is null or last_success_attempt > 0),
  last_success_fetched_at timestamptz,
  last_success_received_at timestamptz,
  last_failure_at timestamptz,
  last_failure_attempt bigint check (last_failure_attempt is null or last_failure_attempt > 0),
  last_failure_code text check (last_failure_code is null or char_length(last_failure_code) between 1 and 64),
  last_failure_retry_after_seconds integer
    check (last_failure_retry_after_seconds is null or last_failure_retry_after_seconds between 0 and 3600),
  updated_at timestamptz not null default clock_timestamp(),
  primary key (owner_id, provider, account),
  check ((source_machine_id is null) = (source_profile_id is null)),
  check ((source_machine_id is null) = (source_binding_revision is null)),
  check ((outstanding_attempt is null) = (attempt_machine_id is null)),
  check ((outstanding_attempt is null) = (attempt_profile_id is null)),
  check ((outstanding_attempt is null) = (attempt_binding_revision is null)),
  check ((outstanding_attempt is null) = (attempt_connection_id is null)),
  check ((outstanding_attempt is null) = (attempt_restore_generation is null)),
  check ((outstanding_attempt is null) = (attempt_started_at is null)),
  check ((outstanding_attempt is null) = (attempt_reply_deadline is null)),
  check ((outstanding_attempt is null) = (attempt_cutoff is null)),
  check (outstanding_attempt is null or outstanding_attempt = latest_attempt),
  check (covered_completion_seq <= completion_seq),
  check (attempt_cutoff is null or attempt_cutoff <= completion_seq),
  check (attempt_cutoff is null or attempt_cutoff >= covered_completion_seq),
  check ((last_failure_at is null) = (last_failure_attempt is null)),
  check ((last_failure_at is null) = (last_failure_code is null)),
  check (
    last_failure_retry_after_seconds is null
    or last_failure_code in ('wire_rate_limited', 'wire_server_error')
  ),
  check ((last_success_fetched_at is null) = (last_success_received_at is null)),
  check ((last_success_attempt is null) = (last_success_received_at is null))
);

create index go_usage_poll_state_due
  on go_usage_poll_state (owner_id, provider, account)
  where outstanding_attempt is null;

-- Один авторитетный снимок на успешную попытку: три окна, статусы и проценты,
-- времена хаба и воркера отдельно, корреляция и cutoff. Выдуманной метки
-- провайдера нет (provider_as_of остаётся null, пока серверная метка не документирована).
create table go_usage_snapshots (
  id uuid primary key,
  owner_id uuid not null references owners(id) on delete cascade,
  provider text not null default 'opencode' check (provider = 'opencode'),
  account text not null check (account ~ '^[a-z0-9-]{1,40}$'),
  source_machine_id uuid not null,
  connection_id uuid not null,
  restore_generation uuid not null,
  profile_id uuid not null,
  binding_revision uuid not null,
  attempt bigint not null check (attempt > 0),
  hub_started_at timestamptz not null,
  worker_fetched_at timestamptz not null,
  hub_received_at timestamptz not null,
  completion_boundary bigint not null check (completion_boundary >= 0),
  provider_as_of timestamptz,
  rolling_status text not null check (rolling_status in ('ok', 'rate_limited')),
  rolling_percent integer not null check (rolling_percent between 0 and 100),
  rolling_resets_at timestamptz not null,
  weekly_status text not null check (weekly_status in ('ok', 'rate_limited')),
  weekly_percent integer not null check (weekly_percent between 0 and 100),
  weekly_resets_at timestamptz not null,
  monthly_status text not null check (monthly_status in ('ok', 'rate_limited')),
  monthly_percent integer not null check (monthly_percent between 0 and 100),
  monthly_resets_at timestamptz not null,
  created_at timestamptz not null default clock_timestamp(),
  unique (owner_id, provider, account, attempt)
);

create index go_usage_snapshots_latest
  on go_usage_snapshots (owner_id, provider, account, attempt desc);
