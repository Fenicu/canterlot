-- Общая квота: владельческие привязки, поколения ключей, неизменяемое назначение
-- выдачи, эпизоды удержаний, разрешения резерва и проверки пробуждений.
-- Только новые таблицы и функции; существующие строки и данные не меняются.

-- Ревизия привязок и поколение правил/каталога владельца. Строка создаётся лениво;
-- её отсутствие равно нулям. Ревизия растёт на каждой записи и на сбросе к авто.
create table quota_owner_state (
  owner_id uuid primary key references owners(id) on delete cascade,
  binding_revision bigint not null default 0 check (binding_revision >= 0),
  config_generation bigint not null default 0 check (config_generation >= 0),
  updated_at timestamptz not null default clock_timestamp()
);

-- Поколение конкретного ключа потребителя (машина, харнесс, группа провайдера):
-- растёт при смене привязки, метки машины или каталога. Нет FK на transient-строки:
-- удалённая машина или харнесс не стирают историю и не ломают сброс.
create table quota_binding_generations (
  owner_id uuid not null references owners(id) on delete cascade,
  machine_id uuid not null,
  harness text not null check (harness ~ '^[a-z0-9_-]{1,40}$'),
  group_kind text not null check (group_kind in ('native', 'prefix')),
  provider_group text not null default '',
  generation bigint not null default 0 check (generation >= 0),
  updated_at timestamptz not null default clock_timestamp(),
  primary key (owner_id, machine_id, harness, group_kind, provider_group),
  check (
    (group_kind = 'native' and provider_group = '')
    or (group_kind = 'prefix'
        and provider_group ~ '^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$')
  )
);

-- Явные привязки владельца: ключ — машина, харнесс и фактический префикс провайдера
-- либо штатная однопровайдерная группа (`native`). Цель — пара подписка + метка или
-- явное «Вне подписки». Нет FK на машины и харнессы: осиротевшая привязка остаётся
-- видимой и сбрасываемой. `revision` — ревизия владельца на момент записи.
create table quota_binding_overrides (
  owner_id uuid not null references owners(id) on delete cascade,
  machine_id uuid not null,
  harness text not null check (harness ~ '^[a-z0-9_-]{1,40}$'),
  group_kind text not null check (group_kind in ('native', 'prefix')),
  provider_group text not null default '',
  target_kind text not null check (target_kind in ('pair', 'outside')),
  target_subscription text,
  target_account text,
  revision bigint not null check (revision > 0),
  created_at timestamptz not null default clock_timestamp(),
  updated_at timestamptz not null default clock_timestamp(),
  primary key (owner_id, machine_id, harness, group_kind, provider_group),
  check (
    (group_kind = 'native' and provider_group = '')
    or (group_kind = 'prefix'
        and provider_group ~ '^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$')
  ),
  check (
    (target_kind = 'outside'
     and target_subscription is null and target_account is null)
    or (target_kind = 'pair'
        and target_subscription is not null and target_account is not null
        and target_subscription ~ '^[a-z0-9-]{1,40}$'
        and target_account ~ '^[a-z0-9-]{1,40}$')
  )
);

-- Активный эпизод удержания или недельного резерва пары. Новый эпизод открывается с
-- новым id при смене окна/сброса, поколения правил или закрытии; закрытая строка
-- остаётся для позднего разбора. Недельный резерв Kimi не создаётся проверкой окна.
create table quota_episodes (
  id uuid primary key,
  owner_id uuid not null references owners(id) on delete cascade,
  subscription text not null check (subscription ~ '^[a-z0-9-]{1,40}$'),
  account text not null check (account ~ '^[a-z0-9-]{1,40}$'),
  kind text not null check (kind in ('quota', 'weekly_reserve')),
  window_kind text not null
    check (window_kind in ('five_hour', 'weekly', 'monthly', 'weekly_fable')),
  resets_at timestamptz,
  config_generation bigint not null default 0 check (config_generation >= 0),
  state text not null default 'active' check (state in ('active', 'closed')),
  opened_at timestamptz not null default clock_timestamp(),
  closed_at timestamptz,
  check ((state = 'closed') = (closed_at is not null))
);
create unique index quota_episodes_active on quota_episodes
  (owner_id, subscription, account, kind, window_kind) where state = 'active';

-- Неизменяемое эффективное назначение впервые выданной команды и попытки: модель,
-- фактическая метка машины, исполнение/поколение, привязка и эпизод. Поздний факт
-- ищет строку по команде и не угадывает попытку, если их несколько. FK только на
-- долговечные команды, разговор, владельца и эпизод; на харнессы и показания — нет.
create table quota_dispatch_assignments (
  command_id uuid not null references commands(id) on delete cascade,
  dispatch_attempt integer not null check (dispatch_attempt > 0),
  owner_id uuid not null references owners(id) on delete cascade,
  conversation_id uuid not null references conversations(id) on delete cascade,
  machine_id uuid not null,
  execution_id uuid not null,
  execution_generation bigint not null check (execution_generation > 0),
  harness text not null check (harness ~ '^[a-z0-9_-]{1,40}$'),
  group_kind text not null check (group_kind in ('native', 'prefix')),
  provider_group text not null default '',
  physical_account text not null check (physical_account ~ '^[a-z0-9-]{1,40}$'),
  sent_model text not null check (sent_model <> ''),
  model_evidence text not null
    check (model_evidence in ('confirmed', 'pending_listed', 'pending_unlisted', 'legacy')),
  binding_generation bigint not null default 0 check (binding_generation >= 0),
  override_revision bigint check (override_revision is null or override_revision > 0),
  config_generation bigint not null default 0 check (config_generation >= 0),
  target_kind text not null check (target_kind in ('pair', 'outside')),
  subscription text,
  account text,
  -- Эпизод нельзя обнулить или удалить под неизменяемой строкой: история
  -- назначения сохраняет ссылку на эпизод (NO ACTION), а не правится UPDATE.
  episode_id uuid references quota_episodes(id),
  created_at timestamptz not null default clock_timestamp(),
  primary key (command_id, dispatch_attempt),
  check (
    (group_kind = 'native' and provider_group = '')
    or (group_kind = 'prefix'
        and provider_group ~ '^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$')
  ),
  check (
    (target_kind = 'outside' and subscription is null and account is null)
    or (target_kind = 'pair'
        and subscription is not null and account is not null
        and subscription ~ '^[a-z0-9-]{1,40}$'
        and account ~ '^[a-z0-9-]{1,40}$')
  )
);
create index quota_dispatch_assignments_conversation
  on quota_dispatch_assignments (conversation_id, command_id);

create function quota_dispatch_assignment_immutable() returns trigger
  language plpgsql as $$
begin
  raise exception 'quota dispatch assignment is immutable';
end;
$$;
create trigger quota_dispatch_assignments_immutable
  before update on quota_dispatch_assignments
  for each row execute function quota_dispatch_assignment_immutable();

-- Разрешение владельца тратить недельный резерв: только для разговора, пары,
-- активного эпизода и текущей привязки. Старый срок без доказательств не действует;
-- активным остаётся не больше одной строки на разговор, пару и неделю.
create table quota_reserve_grants (
  id uuid primary key,
  owner_id uuid not null references owners(id) on delete cascade,
  conversation_id uuid not null references conversations(id) on delete cascade,
  subscription text not null check (subscription ~ '^[a-z0-9-]{1,40}$'),
  account text not null check (account ~ '^[a-z0-9-]{1,40}$'),
  window_kind text not null check (window_kind = 'weekly'),
  episode_id uuid not null references quota_episodes(id),
  binding_machine_id uuid not null,
  binding_harness text not null check (binding_harness ~ '^[a-z0-9_-]{1,40}$'),
  binding_group_kind text not null check (binding_group_kind in ('native', 'prefix')),
  binding_provider_group text not null default '',
  binding_physical_account text not null
    check (binding_physical_account ~ '^[a-z0-9-]{1,40}$'),
  binding_generation bigint not null default 0 check (binding_generation >= 0),
  override_revision bigint check (override_revision is null or override_revision > 0),
  config_generation bigint not null default 0 check (config_generation >= 0),
  granted_at timestamptz not null default clock_timestamp(),
  expires_at timestamptz,
  revoked_at timestamptz,
  revoked_reason text,
  check (
    (binding_group_kind = 'native' and binding_provider_group = '')
    or (binding_group_kind = 'prefix'
        and binding_provider_group ~ '^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$')
  ),
  check ((revoked_at is null) = (revoked_reason is null))
);
create unique index quota_reserve_grants_active
  on quota_reserve_grants (conversation_id, subscription, account, window_kind)
  where revoked_at is null;

-- Привязка задания пробуждения к эпизоду и привязке потребителя. Старое задание без
-- строки здесь не переписывается задним числом; новая строка неизменяема.
create table quota_wake_rechecks (
  job_id uuid primary key references scheduled_jobs(id) on delete cascade,
  owner_id uuid not null references owners(id) on delete cascade,
  conversation_id uuid not null references conversations(id) on delete cascade,
  subscription text not null check (subscription ~ '^[a-z0-9-]{1,40}$'),
  account text not null check (account ~ '^[a-z0-9-]{1,40}$'),
  episode_kind text not null check (episode_kind in ('quota', 'weekly_reserve')),
  window_kind text not null
    check (window_kind in ('five_hour', 'weekly', 'monthly', 'weekly_fable')),
  episode_id uuid not null references quota_episodes(id),
  binding_machine_id uuid not null,
  binding_harness text not null check (binding_harness ~ '^[a-z0-9_-]{1,40}$'),
  binding_group_kind text not null check (binding_group_kind in ('native', 'prefix')),
  binding_provider_group text not null default '',
  binding_physical_account text not null
    check (binding_physical_account ~ '^[a-z0-9-]{1,40}$'),
  binding_generation bigint not null default 0 check (binding_generation >= 0),
  override_revision bigint check (override_revision is null or override_revision > 0),
  config_generation bigint not null default 0 check (config_generation >= 0),
  created_at timestamptz not null default clock_timestamp(),
  check (
    (binding_group_kind = 'native' and binding_provider_group = '')
    or (binding_group_kind = 'prefix'
        and binding_provider_group ~ '^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$')
  )
);
create index quota_wake_rechecks_conversation
  on quota_wake_rechecks (conversation_id);
