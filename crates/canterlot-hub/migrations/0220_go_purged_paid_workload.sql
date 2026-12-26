-- Анонимная нагрузка после уборки разговора. У неё нет границы завершения:
-- обычный снимок лимитов не подтверждает окончание возможной передачи.
create table go_purged_paid_workload (
  owner_id uuid not null references owners(id) on delete cascade,
  subscription text not null check (subscription = 'opencode'),
  account text not null check (account ~ '^[a-z0-9-]{1,40}$'),
  source_profile_id uuid
    check (source_profile_id <> '00000000-0000-0000-0000-000000000000'::uuid),
  unresolved_paid bigint not null check (unresolved_paid > 0),
  unique nulls not distinct (owner_id, subscription, account, source_profile_id)
);

create index go_purged_paid_workload_source
  on go_purged_paid_workload (owner_id, subscription, source_profile_id);
