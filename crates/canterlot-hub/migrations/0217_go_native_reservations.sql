-- Резерв существует вне состояний, которые поднимает обычная доставка.
alter table commands drop constraint commands_delivery_state_check;
alter table commands add constraint commands_delivery_state_check
  check (delivery_state in ('held','pending','stored_on_machine','completed','native_reserved'));
alter table commands drop constraint commands_kind_check;
alter table commands add constraint commands_kind_check check (kind in (
  'deliver_input','cancel_input','withdraw_input','interrupt','start_execution',
  'stop_execution','deliver_decision','compact_session','remove_worktree',
  'resolve_owner_lost','steer_input','revoke_secret','goal_command',
  'start_inplace_job','cancel_inplace_job',
  'stage_source','collect_outputs','cleanup_source','owner_job_finished',
  'attach_runner','forget_conversation',
  'go_start','go_input','go_steer',
  'go_native_start','go_native_input','go_native_steer','go_native_compact'
));

alter table commands add constraint commands_native_reservation_state check (
  (kind in ('go_native_start','go_native_input','go_native_steer','go_native_compact'))
  = (delivery_state = 'native_reserved')
);

-- Квитанция и доказательство хранятся независимо от текущего одобрения.
-- Тело команды хранится только в commands.payload.
create table go_native_reservations (
  command_id uuid primary key references commands(id) on delete cascade,
  owner_id uuid not null references owners(id),
  operation_id uuid not null,
  conversation_id uuid not null,
  execution_id uuid not null,
  execution_generation bigint not null check (execution_generation > 0),
  machine_id uuid not null,
  harness text not null,
  binding bytea not null,
  activation_epoch uuid not null,
  confirmation_id uuid not null,
  provenance jsonb not null,
  start_anchor boolean not null,
  input_id uuid,
  target_command_id uuid,
  running_command_id uuid,
  unique (owner_id, operation_id),
  foreign key (conversation_id, owner_id, machine_id, harness)
    references conversations(id, owner_id, machine_id, harness) on delete cascade,
  foreign key (execution_id, conversation_id, execution_generation)
    references executions(id, conversation_id, generation) on delete cascade,
  foreign key (command_id, conversation_id, execution_id, execution_generation, machine_id)
    references commands(id, conversation_id, execution_id, execution_generation, machine_id)
    on delete cascade,
  check ((target_command_id is null) = (running_command_id is null)),
  check (target_command_id is null or input_id is not null)
);

create unique index go_native_reservations_start on go_native_reservations(execution_id)
  where start_anchor;
create unique index go_native_reservations_input on go_native_reservations(input_id)
  where target_command_id is null and input_id is not null;
create unique index go_native_reservations_steer on go_native_reservations(target_command_id)
  where target_command_id is not null;

create function go_native_reservation_immutable() returns trigger
  language plpgsql as $$
begin
  raise exception 'native Go reservation is immutable';
end;
$$;
create trigger go_native_reservations_immutable before update on go_native_reservations
  for each row execute function go_native_reservation_immutable();
create trigger go_native_reserved_commands_immutable before update on commands
  for each row when (old.delivery_state = 'native_reserved')
  execute function go_native_reservation_immutable();
