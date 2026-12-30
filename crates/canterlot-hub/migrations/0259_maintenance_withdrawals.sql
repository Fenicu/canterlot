-- Свидетельство явного отзыва команды старта задачи, доказанно не выданной воркеру
-- до передачи обслуживания. Привязано к точному раунду, операции, координатору,
-- задаче, попытке, машине и команде; команда остаётся терминальной и не может быть
-- выбрана или отправлена повторно.
create table maintenance_fence_withdrawals (
  command_id uuid primary key references commands(id),
  installation_id uuid not null,
  round bigint not null,
  operation_id uuid not null,
  coordinator_id uuid not null,
  coordinator_generation uuid not null,
  job_id uuid not null,
  attempt integer not null check (attempt > 0),
  machine_id uuid not null references machines(id),
  command_dispatch_attempt integer not null check (command_dispatch_attempt >= 0),
  reason text not null,
  withdrawn_at timestamptz not null default clock_timestamp(),
  unique (installation_id, round, job_id, attempt),
  foreign key (installation_id, round)
    references maintenance_fences (installation_id, round) on delete cascade,
  foreign key (installation_id, round, job_id, attempt)
    references maintenance_fence_attempts (installation_id, round, job_id, attempt)
    on delete cascade
);
