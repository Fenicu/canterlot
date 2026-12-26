-- Единственная исходная запись о возможной передаче. Полезная нагрузка
-- и полномочия остаются в команде и резерве.
create table go_native_transfer_intents (
  command_id uuid primary key references go_native_reservations(command_id) on delete cascade,
  issuance_id uuid not null unique check (issuance_id <> '00000000-0000-0000-0000-000000000000'),
  dispatch_attempt integer not null check (dispatch_attempt > 0),
  connection_id uuid not null,
  control_incarnation uuid not null,
  report_generation numeric not null check (
    report_generation = trunc(report_generation)
    and report_generation between 0 and 18446744073709551615
  ),
  restore_generation uuid not null,
  source_profile_id uuid not null,
  created_at timestamptz not null default clock_timestamp()
);

create trigger go_native_transfer_intents_immutable before update on go_native_transfer_intents
  for each row execute function go_native_reservation_immutable();
