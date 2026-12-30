-- Устойчивый запрет обслуживания хаба (№11): одна активная операция на установку,
-- монотонные раунды, точный состав несущей и её привязанных раннеров, захваченные
-- выданные попытки и их команды. Это только свидетельство хаба: запись не доказывает
-- тишину воркера и не даёт права объявить передачу или снятие запрета.
create table maintenance_fences (
  installation_id uuid not null,
  round bigint not null check (round > 0),
  operation_id uuid not null,
  coordinator_id uuid not null,
  coordinator_generation uuid not null,
  restore_generation uuid not null,
  carrier_id uuid not null references machines(id),
  scope_digest bytea not null,
  state text not null default 'held' check (state in ('held', 'aborted')),
  handoff text not null default 'none' check (handoff in ('none', 'unknown')),
  reason text not null,
  abort_reason text,
  created_at timestamptz not null default clock_timestamp(),
  updated_at timestamptz not null default clock_timestamp(),
  aborted_at timestamptz,
  handoff_unknown_at timestamptz,
  primary key (installation_id, round),
  check ((state = 'aborted') = (aborted_at is not null)),
  check ((handoff = 'unknown') = (handoff_unknown_at is not null)),
  check (state = 'held' or handoff = 'none')
);

create unique index maintenance_fences_one_held
  on maintenance_fences (installation_id) where state = 'held';

create table maintenance_fence_members (
  installation_id uuid not null,
  round bigint not null,
  machine_id uuid not null references machines(id),
  role text not null check (role in ('carrier', 'runner')),
  admission_generation bigint not null,
  primary key (installation_id, round, machine_id),
  foreign key (installation_id, round)
    references maintenance_fences (installation_id, round) on delete cascade
);

create table maintenance_fence_attempts (
  installation_id uuid not null,
  round bigint not null,
  job_id uuid not null,
  attempt integer not null check (attempt > 0),
  machine_id uuid not null references machines(id),
  carrier_id uuid,
  job_state_snapshot text not null,
  issue_kind text not null check (issue_kind in (
    'pending_undelivered_start', 'claimed_start', 'delivered_start', 'in_flight', 'unknown')),
  command_id uuid,
  command_dispatch_attempt integer,
  command_kind text,
  command_delivery_state text,
  command_claimed_at timestamptz,
  captured_at timestamptz not null default clock_timestamp(),
  primary key (installation_id, round, job_id, attempt),
  foreign key (installation_id, round)
    references maintenance_fences (installation_id, round) on delete cascade
);

create index maintenance_fence_attempts_machine
  on maintenance_fence_attempts (installation_id, round, machine_id, job_id);
