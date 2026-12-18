-- Политика владельца для именованных аккаунтов OpenCode Go: постоянные права
-- пары, стоимость хода Авто, одноразовые одобрения точного назначения и
-- происхождение команд. Миграция не зависит от 0205: таблицы называют
-- владельца, машину и публичное имя аккаунта, а профиль и модели проверяются
-- отдельно в объявлениях.

create table go_account_permissions (
  owner_id uuid not null references owners(id) on delete cascade,
  provider text not null check (provider = 'opencode'),
  account text not null check (account ~ '^[a-z0-9-]{1,40}$'),
  auto_enabled boolean not null default false,
  delegates_allowed boolean not null default false,
  revision bigint not null default 1 check (revision > 0),
  updated_at timestamptz not null default clock_timestamp(),
  primary key (owner_id, provider, account)
);
create index go_account_permissions_owner on go_account_permissions (owner_id);

create table go_selection_settings (
  owner_id uuid primary key references owners(id) on delete cascade,
  turn_cost smallint not null default 5 check (turn_cost between 0 and 100),
  revision bigint not null default 1 check (revision > 0),
  updated_at timestamptz not null default clock_timestamp()
);

create table go_explicit_approvals (
  approval_id uuid primary key,
  owner_id uuid not null references owners(id) on delete cascade,
  operation_key text not null check (char_length(operation_key) between 1 and 128),
  requested_by_conversation_id uuid not null references conversations(id) on delete cascade,
  target_conversation_id uuid references conversations(id) on delete cascade,
  machine_id uuid not null references machines(id) on delete cascade,
  harness text not null check (harness in ('pi','opencode')),
  account text not null check (account ~ '^[a-z0-9-]{1,40}$'),
  profile_id uuid not null
    check (profile_id <> '00000000-0000-0000-0000-000000000000'::uuid),
  binding_revision uuid not null
    check (binding_revision <> '00000000-0000-0000-0000-000000000000'::uuid),
  account_revision bigint not null check (account_revision > 0),
  catalog_generation bigint not null check (catalog_generation > 0),
  model text not null check (char_length(model) between 1 and 256),
  pricing text not null check (pricing in ('free','paid')),
  state text not null check (state in ('pending','granted','consumed','revoked')),
  requested_at timestamptz not null,
  decided_at timestamptz,
  consumed_at timestamptz,
  consumed_conversation_id uuid references conversations(id) on delete set null,
  consumed_turn_id uuid references commands(id) on delete set null,
  consumed_start_command_id uuid references commands(id) on delete set null,
  updated_at timestamptz not null,
  check (state <> 'consumed' or (consumed_at is not null and consumed_conversation_id is not null)),
  check (state <> 'pending' or decided_at is null),
  unique (owner_id, operation_key)
);
create index go_explicit_approvals_owner on go_explicit_approvals (owner_id);
create index go_explicit_approvals_requested_conversation
  on go_explicit_approvals (requested_by_conversation_id);
create index go_explicit_approvals_target_conversation
  on go_explicit_approvals (target_conversation_id);
create index go_explicit_approvals_consumed_conversation
  on go_explicit_approvals (consumed_conversation_id);
create index go_explicit_approvals_consumed_turn
  on go_explicit_approvals (consumed_turn_id);
create index go_explicit_approvals_consumed_start_command
  on go_explicit_approvals (consumed_start_command_id);

create table go_command_policies (
  command_id uuid primary key references commands(id) on delete cascade,
  owner_id uuid not null references owners(id) on delete cascade,
  conversation_id uuid not null references conversations(id) on delete cascade,
  actor text not null check (actor in ('owner','delegate')),
  origin text not null check (origin in ('new_chat','continuation','schedule','tool','native')),
  intent text not null check (intent in ('explicit','auto')),
  approval_id uuid references go_explicit_approvals(approval_id) on delete set null,
  created_at timestamptz not null default clock_timestamp()
);
create index go_command_policies_owner on go_command_policies (owner_id);
create index go_command_policies_conversation on go_command_policies (conversation_id);
create index go_command_policies_approval on go_command_policies (approval_id);
