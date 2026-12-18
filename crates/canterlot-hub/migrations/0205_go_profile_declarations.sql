-- Объявления именованных профилей OpenCode Go: отдельно источник (кто может
-- опрашивать) и отдельно точные доступные запуски (машина, харнесс, аккаунт,
-- профиль, ревизия, модели). Это не право переключить источник квоты и не
-- согласие владельца: строки только называют проверенное машинное состояние.
-- Старые таблицы, история и local_source_accounts не переписываются.

-- Текущее объявление источника на машину и аккаунт. profile_id и binding_revision
-- неизменяемы внутри строки; ревизия аккаунта и поколение каталога лежат в
-- отдельных таблицах и растут независимо, чтобы смена B не трогала A.
create table go_profile_sources (
  machine_id uuid not null references machines(id) on delete cascade,
  account text not null check (account ~ '^[a-z0-9-]{1,40}$'),
  profile_id uuid not null check (profile_id <> '00000000-0000-0000-0000-000000000000'::uuid),
  binding_revision uuid not null
    check (binding_revision <> '00000000-0000-0000-0000-000000000000'::uuid),
  source_state text not null check (
    source_state in ('ready','missing','changed','linked','overpermissive','invalid')
  ),
  account_revision bigint not null check (account_revision > 0),
  connection_id uuid not null,
  restore_generation uuid not null,
  reported_at timestamptz not null default clock_timestamp(),
  primary key (machine_id, account),
  unique (machine_id, profile_id),
  unique (machine_id, binding_revision)
);

-- Монотонная ревизия аккаунта на машине: растёт при смене личности профиля,
-- ревизии привязки, добавлении и удалении; перезапуск с тем же снимком её не двигает.
create table go_account_revisions (
  machine_id uuid not null references machines(id) on delete cascade,
  account text not null check (account ~ '^[a-z0-9-]{1,40}$'),
  revision bigint not null default 0 check (revision >= 0),
  updated_at timestamptz not null default clock_timestamp(),
  primary key (machine_id, account)
);

-- Текущее объявление доступного запуска на машину, харнесс и аккаунт. Для
-- Pi-only строки opencode нет; строки с catalog_state <> 'ready' не дают допуска.
create table go_launch_declarations (
  machine_id uuid not null references machines(id) on delete cascade,
  harness text not null check (harness in ('pi','opencode')),
  account text not null check (account ~ '^[a-z0-9-]{1,40}$'),
  profile_id uuid not null check (profile_id <> '00000000-0000-0000-0000-000000000000'::uuid),
  binding_revision uuid not null
    check (binding_revision <> '00000000-0000-0000-0000-000000000000'::uuid),
  catalog_state text not null check (
    catalog_state in ('ready','missing','stale','uncertain','unsupported')
  ),
  catalog_generation bigint not null check (catalog_generation > 0),
  connection_id uuid not null,
  restore_generation uuid not null,
  reported_at timestamptz not null default clock_timestamp(),
  primary key (machine_id, harness, account)
);

-- Точный список моделей конкретного запуска: не декартово произведение и без
-- общих списков харнесса. Список удаляется вместе с объявлением.
create table go_launch_models (
  machine_id uuid not null,
  harness text not null check (harness in ('pi','opencode')),
  account text not null check (account ~ '^[a-z0-9-]{1,40}$'),
  model text not null check (char_length(model) between 1 and 256),
  efforts text[] not null check (cardinality(efforts) between 1 and 16),
  default_effort text not null
    check (char_length(default_effort) between 1 and 64 and default_effort = any(efforts)),
  primary key (machine_id, harness, account, model),
  foreign key (machine_id, harness, account)
    references go_launch_declarations(machine_id, harness, account) on delete cascade
);

-- Поколение каталога на машину, харнесс и аккаунт: растёт только при смене
-- собственного объявления запуска или его удалении/появлении. Строка остаётся
-- после удаления объявления, поэтому возврат A→B→A не оживляет старые ссылки.
create table go_catalog_generations (
  machine_id uuid not null references machines(id) on delete cascade,
  harness text not null check (harness in ('pi','opencode')),
  account text not null check (account ~ '^[a-z0-9-]{1,40}$'),
  generation bigint not null default 0 check (generation >= 0),
  updated_at timestamptz not null default clock_timestamp(),
  primary key (machine_id, harness, account)
);
