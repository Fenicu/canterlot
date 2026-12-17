-- Именованная доставка OpenCode Go на хабе: устойчивая привязка чата, точная
-- привязка каждого исполнения и команды, а также неизменяемая печать назначения.
-- Таблицы не зависят от последующих миграций квот и опроса: объявление профиля
-- здесь не даёт прав, а только называет проверенное состояние машины.

-- Составные ключи нужны, чтобы внешние ключи ниже не допускали чужой разговор,
-- исполнение или команду в строке привязки. Это не новые данные, только гарантия
-- согласованности существующих колонок.
alter table conversations
  add constraint conversations_named_identity_key
  unique (id, owner_id, machine_id, harness);
alter table executions
  add constraint executions_named_identity_key
  unique (id, conversation_id, generation);
alter table commands
  add constraint commands_named_identity_key
  unique (id, conversation_id, execution_id, execution_generation, machine_id);

-- Именованные команды не прячутся в обычных видах: старый хаб или воркер не
-- должен принять их за deliver_input/start_execution/steer_input.
alter table commands drop constraint commands_kind_check;
alter table commands add constraint commands_kind_check check (kind in (
  'deliver_input','cancel_input','withdraw_input','interrupt','start_execution',
  'stop_execution','deliver_decision','compact_session','remove_worktree',
  'resolve_owner_lost','steer_input','revoke_secret','goal_command',
  'start_inplace_job','cancel_inplace_job',
  'stage_source','collect_outputs','cleanup_source','owner_job_finished',
  'attach_runner','forget_conversation',
  'go_start','go_input','go_steer'
));

-- Именованные вливания входят в тот же частичный индекс гашения, что и
-- обычные: срок просроченного вливания не должен перебирать всю таблицу команд.
drop index if exists commands_steer_open;
create index commands_steer_open on commands (created_at, id)
  where kind in ('steer_input','go_steer') and delivery_state <> 'completed';

-- Стабильная привязка чата: машина, харнесс и (account, profile_id) не меняются
-- никогда. Текущая ревизия и монотонные ревизии объявления двигаются только при
-- безопасном новом исполнении; старая ревизия не оживает.
create table go_chat_bindings (
  conversation_id uuid primary key references conversations(id) on delete cascade,
  owner_id uuid not null references owners(id) on delete cascade,
  machine_id uuid not null references machines(id) on delete cascade,
  harness text not null check (harness in ('pi', 'opencode')),
  account text not null check (account ~ '^[a-z0-9-]{1,40}$'),
  profile_id uuid not null
    check (profile_id <> '00000000-0000-0000-0000-000000000000'::uuid),
  current_binding_revision uuid not null
    check (current_binding_revision <> '00000000-0000-0000-0000-000000000000'::uuid),
  last_account_revision bigint not null check (last_account_revision > 0),
  last_catalog_generation bigint not null check (last_catalog_generation > 0),
  created_at timestamptz not null default clock_timestamp(),
  updated_at timestamptz not null default clock_timestamp(),
  foreign key (conversation_id, owner_id, machine_id, harness)
    references conversations(id, owner_id, machine_id, harness) on delete cascade,
  unique (conversation_id, machine_id, harness, account, profile_id)
);
create index go_chat_bindings_owner on go_chat_bindings (owner_id);

-- Точная привязка исполнения. Строка неизменяема; новая ревизия после ротации
-- получает новое исполнение, а не переписывает старое.
create table go_execution_bindings (
  execution_id uuid primary key references executions(id) on delete cascade,
  conversation_id uuid not null,
  execution_generation bigint not null check (execution_generation > 0),
  machine_id uuid not null,
  harness text not null check (harness in ('pi', 'opencode')),
  account text not null check (account ~ '^[a-z0-9-]{1,40}$'),
  profile_id uuid not null
    check (profile_id <> '00000000-0000-0000-0000-000000000000'::uuid),
  binding_revision uuid not null
    check (binding_revision <> '00000000-0000-0000-0000-000000000000'::uuid),
  account_revision bigint not null check (account_revision > 0),
  catalog_generation bigint not null check (catalog_generation > 0),
  model text not null check (char_length(model) between 1 and 256),
  pricing text not null check (pricing in ('free', 'paid')),
  created_at timestamptz not null default clock_timestamp(),
  foreign key (execution_id, conversation_id, execution_generation)
    references executions(id, conversation_id, generation) on delete cascade,
  foreign key (conversation_id, machine_id, harness, account, profile_id)
    references go_chat_bindings(conversation_id, machine_id, harness, account, profile_id)
    on delete cascade,
  unique (execution_id, conversation_id, execution_generation, machine_id,
          harness, account, profile_id, binding_revision)
);
create index go_execution_bindings_conversation
  on go_execution_bindings (conversation_id, execution_generation);

-- Точная привязка команды. Целевое исполнение и поколение пусты до первой
-- выдачи и после неё не меняются: повтор с большим номером попытки не может
-- перенацелить тот же command_id на другое исполнение или другое назначение.
create table go_command_bindings (
  command_id uuid primary key references commands(id) on delete cascade,
  conversation_id uuid not null,
  execution_id uuid,
  execution_generation bigint,
  machine_id uuid not null,
  harness text not null check (harness in ('pi', 'opencode')),
  account text not null check (account ~ '^[a-z0-9-]{1,40}$'),
  profile_id uuid not null
    check (profile_id <> '00000000-0000-0000-0000-000000000000'::uuid),
  binding_revision uuid not null
    check (binding_revision <> '00000000-0000-0000-0000-000000000000'::uuid),
  account_revision bigint not null check (account_revision > 0),
  catalog_generation bigint not null check (catalog_generation > 0),
  model text not null check (char_length(model) between 1 and 256),
  pricing text not null check (pricing in ('free', 'paid')),
  kind text not null check (kind in ('go_start', 'go_input', 'go_steer')),
  created_at timestamptz not null default clock_timestamp(),
  check ((execution_id is null) = (execution_generation is null)),
  check (execution_generation is null or execution_generation > 0),
  foreign key (command_id, conversation_id, execution_id, execution_generation, machine_id)
    references commands(id, conversation_id, execution_id, execution_generation, machine_id)
    on delete cascade,
  foreign key (conversation_id, machine_id, harness, account, profile_id)
    references go_chat_bindings(conversation_id, machine_id, harness, account, profile_id)
    on delete cascade,
  foreign key (execution_id, conversation_id, execution_generation, machine_id,
              harness, account, profile_id, binding_revision)
    references go_execution_bindings(execution_id, conversation_id, execution_generation,
              machine_id, harness, account, profile_id, binding_revision)
    on delete cascade
);
create index go_command_bindings_conversation
  on go_command_bindings (conversation_id, command_id);

create function go_execution_binding_immutable() returns trigger
  language plpgsql as $$
begin
  raise exception 'go execution binding is immutable';
end;
$$;
create trigger go_execution_bindings_immutable
  before update on go_execution_bindings
  for each row execute function go_execution_binding_immutable();

-- Первая выдача заполняет цель исполнения один раз; после этого меняются только
-- неизменяемые поля? Нет: вся строка заморожена, а цель нельзя перенацелить.
create function go_command_binding_guard() returns trigger
  language plpgsql as $$
begin
  if old.command_id <> new.command_id
     or old.conversation_id <> new.conversation_id
     or old.machine_id <> new.machine_id
     or old.harness <> new.harness
     or old.account <> new.account
     or old.profile_id <> new.profile_id
     or old.binding_revision <> new.binding_revision
     or old.account_revision <> new.account_revision
     or old.catalog_generation <> new.catalog_generation
     or old.model <> new.model
     or old.pricing <> new.pricing
     or old.kind <> new.kind
     or old.created_at <> new.created_at then
    raise exception 'go command binding is immutable';
  end if;
  if old.execution_id is not null
     and (old.execution_id, old.execution_generation)
         is distinct from (new.execution_id, new.execution_generation) then
    raise exception 'go command target is immutable';
  end if;
  return new;
end;
$$;
create trigger go_command_bindings_guard
  before update on go_command_bindings
  for each row execute function go_command_binding_guard();
