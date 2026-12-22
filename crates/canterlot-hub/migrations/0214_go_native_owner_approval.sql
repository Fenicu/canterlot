-- Поколение точной пары «нативный профиль Go — назначенный источник опроса» и
-- явные решения владельца. Таблицы только добавляются: объявления v1, история,
-- снимки опроса и старые ключи не переписываются, автоматического одобрения нет.

-- Строка помнит последнюю известную личность пары и её состояние: готова,
-- ожидает доказательств или отозвана. Поколение растёт только при смене
-- личности, явной инвалидации, отключении владельцем или смене восстановления;
-- одинаковый отчёт и временное отсутствие доказательств его не двигают.
create table go_native_pair_generations (
  owner_id uuid not null references owners(id) on delete cascade,
  machine_id uuid not null references machines(id) on delete cascade,
  harness text not null check (harness in ('pi', 'opencode')),
  profile_name text not null check (profile_name ~ '^[a-z0-9-]{1,40}$'),
  generation bigint not null default 1 check (generation > 0),
  state text not null check (state in ('ready', 'uncertain', 'invalid')),
  restore_generation uuid not null,
  native_profile_id uuid not null,
  native_revision uuid not null,
  usage_source text not null check (usage_source ~ '^[a-z0-9-]{1,40}$'),
  source_profile_id uuid not null,
  source_binding_revision uuid not null,
  account_revision bigint not null check (account_revision > 0),
  updated_at timestamptz not null default clock_timestamp(),
  primary key (owner_id, machine_id, harness, profile_name)
);

-- Одно явное решение владельца и его необратимая квитанция для точного повтора.
-- Решение хранит закрепления пары и поколение независимо от управляющего
-- соединения; `control_id` и `control_incarnation` нужны только для точного
-- повтора исходного запроса предпросмотра. `attempt_floor` — последняя начатая
-- попытка опроса на момент решения, включая ещё не получившую ответ; повторная
-- доставка не двигает границу, а отозванная строка остаётся историей без допуска.
create table go_native_owner_approvals (
  request_id uuid primary key,
  owner_id uuid not null references owners(id) on delete cascade,
  machine_id uuid not null references machines(id) on delete cascade,
  control_id uuid not null,
  control_incarnation uuid not null,
  restore_generation uuid not null,
  harness text not null check (harness in ('pi', 'opencode')),
  profile_name text not null check (profile_name ~ '^[a-z0-9-]{1,40}$'),
  native_profile_id uuid not null,
  native_revision uuid not null,
  usage_source text not null check (usage_source ~ '^[a-z0-9-]{1,40}$'),
  source_profile_id uuid not null,
  source_binding_revision uuid not null,
  account_revision bigint not null check (account_revision > 0),
  pair_generation bigint not null check (pair_generation > 0),
  attempt_floor bigint not null check (attempt_floor >= 0),
  state text not null check (state in ('active', 'revoked')),
  applied_at timestamptz not null default clock_timestamp(),
  revoked_at timestamptz,
  check ((state = 'revoked') = (revoked_at is not null)),
  foreign key (owner_id, machine_id, harness, profile_name)
    references go_native_pair_generations
      (owner_id, machine_id, harness, profile_name) on delete cascade
);

create unique index go_native_owner_approvals_one_active
  on go_native_owner_approvals (owner_id, machine_id, harness, profile_name)
  where state = 'active';
create index go_native_owner_approvals_pair
  on go_native_owner_approvals (owner_id, machine_id, harness, profile_name);
