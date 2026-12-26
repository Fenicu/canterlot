create function go_ordinary_model_command(command_kind text, body jsonb)
returns boolean language sql immutable as $$
  select command_kind in ('start_execution','deliver_input','steer_input','compact_session',
                          'deliver_decision','go_start','go_input','go_steer')
      or (command_kind = 'goal_command' and coalesce(body->>'action','') in ('set','resume'))
$$;

create function go_native_execution_pinned(execution uuid)
returns boolean language sql stable as $$
  select exists (select 1 from go_native_reservations
                  where execution_id = execution and start_anchor)
$$;

create function go_native_chat_pinned(conversation uuid)
returns boolean language sql stable as $$
  select exists (
    select 1 from executions e
    where e.conversation_id = conversation and e.state not in ('stopped','failed')
      and go_native_execution_pinned(e.id)
  )
$$;

create function go_native_execution_conflicts(execution uuid)
returns boolean language sql stable as $$
  select exists (select 1 from commands
                  where execution_id = execution and go_ordinary_model_command(kind,payload))
      or exists (select 1 from go_execution_bindings where execution_id = execution)
      or exists (
        select 1 from go_command_bindings
         where conversation_id = (select conversation_id from executions where id = execution)
           and execution_id = execution
      )
$$;

-- Записи 0217 могут содержать конфликт. Остановить обновление до исправления данных.
do $$
begin
  if exists (
    select 1 from go_native_reservations r where r.start_anchor
      and go_native_execution_conflicts(r.execution_id)
  ) or exists (
    select 1 from go_chat_bindings b where go_native_chat_pinned(b.conversation_id)
  ) then
    raise exception 'existing native Go execution mode conflict'
      using errcode = 'check_violation', constraint = 'go_native_mode_conflict';
  end if;
end;
$$;

-- Замок режима не мешает телеметрии менять строку исполнения, пока
-- диспетчер держит счётчик событий разговора.
create function go_native_lock_execution_mode(execution uuid)
returns void language sql volatile as $$
  select pg_advisory_xact_lock(hashtextextended('canterlot:go-native-execution:' || execution::text,0))
$$;

-- Замок и проверка идут отдельными запросами. В READ COMMITTED проверка
-- видит запись писателя, завершившегося за время ожидания замка.
create function go_native_guard_anchor() returns trigger language plpgsql as $$
begin
  perform id from conversations where id = new.conversation_id for no key update;
  perform go_native_lock_execution_mode(new.execution_id);
  if exists (select 1 from go_chat_bindings where conversation_id = new.conversation_id)
     or go_native_execution_conflicts(new.execution_id) then
    raise exception 'native Go execution mode conflict'
      using errcode = 'check_violation', constraint = 'go_native_mode_conflict';
  end if;
  return new;
end;
$$;

create trigger go_native_guard_anchor before insert on go_native_reservations
  for each row when (new.start_anchor) execute function go_native_guard_anchor();

create function go_native_guard_chat_binding() returns trigger language plpgsql as $$
begin
  perform id from conversations where id = new.conversation_id for no key update;
  if go_native_chat_pinned(new.conversation_id) then
    raise exception 'native Go execution mode conflict'
      using errcode = 'check_violation', constraint = 'go_native_mode_conflict';
  end if;
  return new;
end;
$$;

create trigger go_native_guard_chat_binding before insert or update of conversation_id
  on go_chat_bindings for each row execute function go_native_guard_chat_binding();

create function go_native_require_ordinary_execution(execution uuid)
returns void language plpgsql as $$
begin
  perform go_native_lock_execution_mode(execution);
  if go_native_execution_pinned(execution) then
    raise exception 'native Go execution mode conflict'
      using errcode = 'check_violation', constraint = 'go_native_mode_conflict';
  end if;
end;
$$;

create function go_native_guard_v1_target() returns trigger language plpgsql as $$
begin
  perform go_native_require_ordinary_execution(new.execution_id);
  return new;
end;
$$;

create trigger go_native_guard_execution_binding before insert
  on go_execution_bindings for each row execute function go_native_guard_v1_target();

create trigger go_native_guard_command_binding before insert or update of execution_id, execution_generation
  on go_command_bindings for each row when (new.execution_id is not null)
  execute function go_native_guard_v1_target();

create function go_native_guard_model_command() returns trigger language plpgsql as $$
begin
  if tg_op = 'UPDATE' then
    if (new.kind, new.execution_id, new.execution_generation) is not distinct from
       (old.kind, old.execution_id, old.execution_generation)
       and go_ordinary_model_command(old.kind,old.payload) then
      return new;
    end if;
  end if;
  perform go_native_require_ordinary_execution(new.execution_id);
  return new;
end;
$$;

create trigger go_native_guard_model_command before insert or update of kind, payload, execution_id, execution_generation
  on commands for each row
  when (new.execution_id is not null and go_ordinary_model_command(new.kind,new.payload))
  execute function go_native_guard_model_command();
