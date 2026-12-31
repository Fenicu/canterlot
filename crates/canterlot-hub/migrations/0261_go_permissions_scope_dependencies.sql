-- Монотонные зависимости управляемых прав Go. Карточка закрепляет точные
-- видимые идентификаторы области и жизненный цикл; изменения и возврат
-- прежних байтов не должны оживлять старое согласие. Пишущий владельца ставит
-- локальный флаг canterlot.go_permissions_writer, чтобы его собственные
-- отзывы и гашения не отзывали только что проверенное основание.

create function settings_go_permissions_writer_active() returns boolean
language sql stable as $$
    select coalesce(current_setting('canterlot.go_permissions_writer', true), '') = '1'
$$;

create function settings_bump_go_permissions_account(p_owner uuid, p_account text)
returns void language plpgsql as $$
begin
    if p_owner is not null and p_account is not null
       and p_account ~ '^[a-z0-9-]{1,40}$' then
        perform settings_bump_dependency(
            'value:go_permissions_scope:' || p_owner::text || ':' || p_account
        );
    end if;
end;
$$;

create function settings_bump_go_permissions_row(p_kind text, p_id uuid)
returns void language plpgsql as $$
declare
    v_key text;
begin
    if p_id is null then return; end if;
    v_key := 'value:go_permissions_' || p_kind || ':' || p_id::text;
    if p_kind = 'command' then
        if exists (
            select 1 from commands
             where id = p_id and kind in ('go_start', 'go_input', 'go_steer')
        ) then
            perform settings_bump_dependency(v_key);
        else
            delete from settings_dependency_generations where scope_key = v_key;
        end if;
    elsif p_kind = 'binding' then
        if exists (select 1 from conversations where id = p_id) then
            perform settings_bump_dependency(v_key);
        else
            delete from settings_dependency_generations where scope_key = v_key;
        end if;
    elsif p_kind = 'approval' then
        if exists (select 1 from go_explicit_approvals where approval_id = p_id) then
            perform settings_bump_dependency(v_key);
        else
            delete from settings_dependency_generations where scope_key = v_key;
        end if;
    else
        perform settings_bump_dependency(v_key);
    end if;
end;
$$;

create function settings_bump_go_permissions_command_scope(p_command uuid)
returns void language plpgsql as $$
declare
    v_owner uuid;
    v_account text;
begin
    select p.owner_id, b.account
      into v_owner, v_account
      from go_command_policies p
      join go_command_bindings b on b.command_id = p.command_id
     where p.command_id = p_command;
    if v_account is null then
        select b.account into v_account
          from go_command_bindings b
         where b.command_id = p_command;
    end if;
    if v_owner is null then
        select conv.owner_id into v_owner
          from commands c
          join conversations conv on conv.id = c.conversation_id
         where c.id = p_command;
    end if;
    perform settings_bump_go_permissions_account(v_owner, v_account);
end;
$$;

create function settings_go_permissions_account_permissions_dep()
returns trigger language plpgsql as $$
begin
    if settings_go_permissions_writer_active() then
        if tg_op = 'DELETE' then return old; end if;
        return new;
    end if;
    if tg_op = 'DELETE' then
        perform settings_bump_go_permissions_account(old.owner_id, old.account);
        return old;
    elsif tg_op = 'INSERT' then
        perform settings_bump_go_permissions_account(new.owner_id, new.account);
        return new;
    else
        perform settings_bump_go_permissions_account(old.owner_id, old.account);
        if new.owner_id is distinct from old.owner_id
           or new.account is distinct from old.account then
            perform settings_bump_go_permissions_account(new.owner_id, new.account);
        end if;
        return new;
    end if;
end;
$$;

create trigger go_permissions_account_permissions_insdel
  after insert or delete on go_account_permissions
  for each row execute function settings_go_permissions_account_permissions_dep();
create trigger go_permissions_account_permissions_upd
  after update on go_account_permissions
  for each row
  when (new.owner_id is distinct from old.owner_id
        or new.provider is distinct from old.provider
        or new.account is distinct from old.account
        or new.auto_enabled is distinct from old.auto_enabled
        or new.delegates_allowed is distinct from old.delegates_allowed
        or new.revision is distinct from old.revision
        or new.auto_epoch is distinct from old.auto_epoch
        or new.delegate_epoch is distinct from old.delegate_epoch)
  execute function settings_go_permissions_account_permissions_dep();

create function settings_go_permissions_approval_dep()
returns trigger language plpgsql as $$
begin
    if settings_go_permissions_writer_active() then
        if tg_op = 'DELETE' then return old; end if;
        return new;
    end if;
    if tg_op = 'DELETE' then
        perform settings_bump_go_permissions_account(old.owner_id, old.account);
        perform settings_bump_go_permissions_row('approval', old.approval_id);
        return old;
    elsif tg_op = 'INSERT' then
        perform settings_bump_go_permissions_account(new.owner_id, new.account);
        perform settings_bump_go_permissions_row('approval', new.approval_id);
        return new;
    else
        perform settings_bump_go_permissions_account(old.owner_id, old.account);
        perform settings_bump_go_permissions_row('approval', old.approval_id);
        if new.owner_id is distinct from old.owner_id
           or new.account is distinct from old.account
           or new.approval_id is distinct from old.approval_id then
            perform settings_bump_go_permissions_account(new.owner_id, new.account);
            perform settings_bump_go_permissions_row('approval', new.approval_id);
        end if;
        return new;
    end if;
end;
$$;

create trigger go_permissions_approvals_insdel
  after insert or delete on go_explicit_approvals
  for each row execute function settings_go_permissions_approval_dep();
create trigger go_permissions_approvals_upd
  after update on go_explicit_approvals
  for each row
  when (new.approval_id is distinct from old.approval_id
        or new.owner_id is distinct from old.owner_id
        or new.operation_key is distinct from old.operation_key
        or new.requested_by_conversation_id is distinct from old.requested_by_conversation_id
        or new.target_conversation_id is distinct from old.target_conversation_id
        or new.machine_id is distinct from old.machine_id
        or new.harness is distinct from old.harness
        or new.account is distinct from old.account
        or new.profile_id is distinct from old.profile_id
        or new.binding_revision is distinct from old.binding_revision
        or new.account_revision is distinct from old.account_revision
        or new.catalog_generation is distinct from old.catalog_generation
        or new.model is distinct from old.model
        or new.pricing is distinct from old.pricing
        or new.state is distinct from old.state
        or new.decided_at is distinct from old.decided_at)
  execute function settings_go_permissions_approval_dep();

create function settings_go_permissions_chat_binding_dep()
returns trigger language plpgsql as $$
begin
    if settings_go_permissions_writer_active() then
        if tg_op = 'DELETE' then return old; end if;
        return new;
    end if;
    if tg_op = 'DELETE' then
        perform settings_bump_go_permissions_account(old.owner_id, old.account);
        perform settings_bump_go_permissions_row('binding', old.conversation_id);
        return old;
    elsif tg_op = 'INSERT' then
        perform settings_bump_go_permissions_account(new.owner_id, new.account);
        perform settings_bump_go_permissions_row('binding', new.conversation_id);
        return new;
    else
        perform settings_bump_go_permissions_account(old.owner_id, old.account);
        perform settings_bump_go_permissions_row('binding', old.conversation_id);
        if new.conversation_id is distinct from old.conversation_id
           or new.owner_id is distinct from old.owner_id
           or new.account is distinct from old.account then
            perform settings_bump_go_permissions_account(new.owner_id, new.account);
            perform settings_bump_go_permissions_row('binding', new.conversation_id);
        end if;
        return new;
    end if;
end;
$$;

create trigger go_permissions_chat_bindings_insdel
  after insert or delete on go_chat_bindings
  for each row execute function settings_go_permissions_chat_binding_dep();
create trigger go_permissions_chat_bindings_upd
  after update on go_chat_bindings
  for each row
  when (new.conversation_id is distinct from old.conversation_id
        or new.owner_id is distinct from old.owner_id
        or new.machine_id is distinct from old.machine_id
        or new.harness is distinct from old.harness
        or new.account is distinct from old.account
        or new.profile_id is distinct from old.profile_id
        or new.current_binding_revision is distinct from old.current_binding_revision
        or new.last_account_revision is distinct from old.last_account_revision
        or new.last_catalog_generation is distinct from old.last_catalog_generation)
  execute function settings_go_permissions_chat_binding_dep();

-- Отслеживаются только именованные команды Go: обычный трафик воркера не создаёт строк.
create function settings_go_permissions_command_dep()
returns trigger language plpgsql as $$
declare
    v_old_tracked boolean := false;
    v_new_tracked boolean := false;
begin
    if settings_go_permissions_writer_active() then
        if tg_op = 'DELETE' then return old; end if;
        return new;
    end if;
    if tg_op in ('UPDATE', 'DELETE') then
        v_old_tracked := old.kind in ('go_start', 'go_input', 'go_steer');
    end if;
    if tg_op in ('INSERT', 'UPDATE') then
        v_new_tracked := new.kind in ('go_start', 'go_input', 'go_steer');
    end if;
    if v_old_tracked then
        perform settings_bump_go_permissions_row('command', old.id);
        perform settings_bump_go_permissions_command_scope(old.id);
    end if;
    if v_new_tracked then
        if not v_old_tracked then
            perform settings_bump_go_permissions_row('command', new.id);
            perform settings_bump_go_permissions_command_scope(new.id);
        elsif tg_op = 'UPDATE' and new.id is distinct from old.id then
            perform settings_bump_go_permissions_row('command', new.id);
            perform settings_bump_go_permissions_command_scope(new.id);
        end if;
    end if;
    if tg_op = 'DELETE' then return old; end if;
    return new;
end;
$$;

create trigger go_permissions_commands_insdel
  after insert or delete on commands
  for each row execute function settings_go_permissions_command_dep();
create trigger go_permissions_commands_upd
  after update on commands
  for each row
  when ((new.id is distinct from old.id
         or new.machine_id is distinct from old.machine_id
         or new.conversation_id is distinct from old.conversation_id
         or new.kind is distinct from old.kind
         or new.delivery_state is distinct from old.delivery_state
         or new.dispatch_claimed_at is distinct from old.dispatch_claimed_at)
        and (old.kind in ('go_start', 'go_input', 'go_steer')
             or new.kind in ('go_start', 'go_input', 'go_steer')))
  execute function settings_go_permissions_command_dep();

create function settings_go_permissions_conversation_del()
returns trigger language plpgsql as $$
begin
    delete from settings_dependency_generations
     where scope_key = 'value:go_permissions_binding:' || old.id::text;
    return old;
end;
$$;

create trigger go_permissions_conversations_del
  after delete on conversations
  for each row execute function settings_go_permissions_conversation_del();

create function settings_go_permissions_command_policy_dep()
returns trigger language plpgsql as $$
declare
    v_account text;
begin
    if settings_go_permissions_writer_active() then
        if tg_op = 'DELETE' then return old; end if;
        return new;
    end if;
    if tg_op = 'DELETE' then
        perform settings_bump_go_permissions_row('command', old.command_id);
        select b.account into v_account
          from go_command_bindings b where b.command_id = old.command_id;
        perform settings_bump_go_permissions_account(old.owner_id, v_account);
        return old;
    elsif tg_op = 'INSERT' then
        perform settings_bump_go_permissions_row('command', new.command_id);
        select b.account into v_account
          from go_command_bindings b where b.command_id = new.command_id;
        perform settings_bump_go_permissions_account(new.owner_id, v_account);
        return new;
    else
        perform settings_bump_go_permissions_row('command', old.command_id);
        select b.account into v_account
          from go_command_bindings b where b.command_id = old.command_id;
        perform settings_bump_go_permissions_account(old.owner_id, v_account);
        if new.command_id is distinct from old.command_id
           or new.owner_id is distinct from old.owner_id then
            perform settings_bump_go_permissions_row('command', new.command_id);
            select b.account into v_account
              from go_command_bindings b where b.command_id = new.command_id;
            perform settings_bump_go_permissions_account(new.owner_id, v_account);
        end if;
        return new;
    end if;
end;
$$;

create trigger go_permissions_command_policies_insdel
  after insert or delete on go_command_policies
  for each row execute function settings_go_permissions_command_policy_dep();
create trigger go_permissions_command_policies_upd
  after update on go_command_policies
  for each row
  when (new.command_id is distinct from old.command_id
        or new.owner_id is distinct from old.owner_id
        or new.conversation_id is distinct from old.conversation_id
        or new.actor is distinct from old.actor
        or new.origin is distinct from old.origin
        or new.intent is distinct from old.intent
        or new.approval_id is distinct from old.approval_id
        or new.auto_epoch is distinct from old.auto_epoch
        or new.delegate_epoch is distinct from old.delegate_epoch)
  execute function settings_go_permissions_command_policy_dep();

create function settings_go_permissions_command_binding_dep()
returns trigger language plpgsql as $$
declare
    v_owner uuid;
begin
    if settings_go_permissions_writer_active() then
        if tg_op = 'DELETE' then return old; end if;
        return new;
    end if;
    if tg_op = 'DELETE' then
        perform settings_bump_go_permissions_row('command', old.command_id);
        select p.owner_id into v_owner
          from go_command_policies p where p.command_id = old.command_id;
        if v_owner is null then
            select conv.owner_id into v_owner
              from conversations conv where conv.id = old.conversation_id;
        end if;
        perform settings_bump_go_permissions_account(v_owner, old.account);
        return old;
    elsif tg_op = 'INSERT' then
        perform settings_bump_go_permissions_row('command', new.command_id);
        select p.owner_id into v_owner
          from go_command_policies p where p.command_id = new.command_id;
        if v_owner is null then
            select conv.owner_id into v_owner
              from conversations conv where conv.id = new.conversation_id;
        end if;
        perform settings_bump_go_permissions_account(v_owner, new.account);
        return new;
    else
        perform settings_bump_go_permissions_row('command', old.command_id);
        select p.owner_id into v_owner
          from go_command_policies p where p.command_id = old.command_id;
        if v_owner is null then
            select conv.owner_id into v_owner
              from conversations conv where conv.id = old.conversation_id;
        end if;
        perform settings_bump_go_permissions_account(v_owner, old.account);
        if new.command_id is distinct from old.command_id
           or new.account is distinct from old.account
           or new.conversation_id is distinct from old.conversation_id then
            perform settings_bump_go_permissions_row('command', new.command_id);
            select p.owner_id into v_owner
              from go_command_policies p where p.command_id = new.command_id;
            if v_owner is null then
                select conv.owner_id into v_owner
                  from conversations conv where conv.id = new.conversation_id;
            end if;
            perform settings_bump_go_permissions_account(v_owner, new.account);
        end if;
        return new;
    end if;
end;
$$;

create trigger go_permissions_command_bindings_insdel
  after insert or delete on go_command_bindings
  for each row execute function settings_go_permissions_command_binding_dep();
create trigger go_permissions_command_bindings_upd
  after update on go_command_bindings
  for each row
  when (new.command_id is distinct from old.command_id
        or new.conversation_id is distinct from old.conversation_id
        or new.execution_id is distinct from old.execution_id
        or new.execution_generation is distinct from old.execution_generation
        or new.machine_id is distinct from old.machine_id
        or new.harness is distinct from old.harness
        or new.account is distinct from old.account
        or new.profile_id is distinct from old.profile_id
        or new.binding_revision is distinct from old.binding_revision
        or new.account_revision is distinct from old.account_revision
        or new.catalog_generation is distinct from old.catalog_generation
        or new.model is distinct from old.model
        or new.pricing is distinct from old.pricing
        or new.kind is distinct from old.kind)
  execute function settings_go_permissions_command_binding_dep();

create function settings_go_permissions_schedule_dep()
returns trigger language plpgsql as $$
begin
    if settings_go_permissions_writer_active() then
        if tg_op = 'DELETE' then return old; end if;
        return new;
    end if;
    if tg_op = 'DELETE' then
        perform settings_bump_go_permissions_account(old.owner_id, old.go_account);
        return old;
    elsif tg_op = 'INSERT' then
        perform settings_bump_go_permissions_account(new.owner_id, new.go_account);
        return new;
    else
        perform settings_bump_go_permissions_account(old.owner_id, old.go_account);
        if new.owner_id is distinct from old.owner_id
           or new.go_account is distinct from old.go_account then
            perform settings_bump_go_permissions_account(new.owner_id, new.go_account);
        end if;
        return new;
    end if;
end;
$$;

create trigger go_permissions_schedules_insdel
  after insert or delete on schedules
  for each row execute function settings_go_permissions_schedule_dep();
create trigger go_permissions_schedules_upd
  after update on schedules
  for each row
  when (new.owner_id is distinct from old.owner_id
        or new.go_account is distinct from old.go_account
        or new.memory_domain is distinct from old.memory_domain
        or new.target is distinct from old.target
        or new.enabled is distinct from old.enabled
        or new.go_intent is distinct from old.go_intent)
  execute function settings_go_permissions_schedule_dep();

create function settings_go_permissions_rule_dep()
returns trigger language plpgsql as $$
begin
    if settings_go_permissions_writer_active() then
        if tg_op = 'DELETE' then return old; end if;
        return new;
    end if;
    if tg_op = 'DELETE' then
        if old.target_kind = 'pair' and old.target_subscription = 'opencode' then
            perform settings_bump_go_permissions_account(old.owner_id, old.target_account);
        end if;
        return old;
    elsif tg_op = 'INSERT' then
        if new.target_kind = 'pair' and new.target_subscription = 'opencode' then
            perform settings_bump_go_permissions_account(new.owner_id, new.target_account);
        end if;
        return new;
    else
        if old.target_kind = 'pair' and old.target_subscription = 'opencode' then
            perform settings_bump_go_permissions_account(old.owner_id, old.target_account);
        end if;
        if new.owner_id is distinct from old.owner_id
           or new.target_kind is distinct from old.target_kind
           or new.target_subscription is distinct from old.target_subscription
           or new.target_account is distinct from old.target_account then
            if new.target_kind = 'pair' and new.target_subscription = 'opencode' then
                perform settings_bump_go_permissions_account(new.owner_id, new.target_account);
            end if;
        end if;
        return new;
    end if;
end;
$$;

create trigger go_permissions_rules_insdel
  after insert or delete on quota_binding_overrides
  for each row execute function settings_go_permissions_rule_dep();
create trigger go_permissions_rules_upd
  after update on quota_binding_overrides
  for each row
  when (new.owner_id is distinct from old.owner_id
        or new.machine_id is distinct from old.machine_id
        or new.harness is distinct from old.harness
        or new.group_kind is distinct from old.group_kind
        or new.provider_group is distinct from old.provider_group
        or new.target_kind is distinct from old.target_kind
        or new.target_subscription is distinct from old.target_subscription
        or new.target_account is distinct from old.target_account
        or new.revision is distinct from old.revision)
  execute function settings_go_permissions_rule_dep();

create function settings_go_permissions_lifecycle_dep()
returns trigger language plpgsql as $$
begin
    if settings_go_permissions_writer_active() then
        if tg_op = 'DELETE' then return old; end if;
        return new;
    end if;
    if tg_op = 'DELETE' then
        perform settings_bump_go_permissions_account(old.owner_id, old.account);
        return old;
    elsif tg_op = 'INSERT' then
        perform settings_bump_go_permissions_account(new.owner_id, new.account);
        return new;
    else
        perform settings_bump_go_permissions_account(old.owner_id, old.account);
        if new.owner_id is distinct from old.owner_id
           or new.account is distinct from old.account then
            perform settings_bump_go_permissions_account(new.owner_id, new.account);
        end if;
        return new;
    end if;
end;
$$;

create trigger go_permissions_lifecycle_insdel
  after insert or delete on quota_pair_lifecycle
  for each row execute function settings_go_permissions_lifecycle_dep();
create trigger go_permissions_lifecycle_upd
  after update on quota_pair_lifecycle
  for each row
  when (new.owner_id is distinct from old.owner_id
        or new.account is distinct from old.account
        or new.mode is distinct from old.mode
        or new.origin is distinct from old.origin
        or new.converted_at is distinct from old.converted_at
        or new.confirmation_id is distinct from old.confirmation_id
        or new.polling_machine_id is distinct from old.polling_machine_id
        or new.activation_epoch is distinct from old.activation_epoch
        or new.activation_attempt_floor is distinct from old.activation_attempt_floor
        or new.activation_established_at is distinct from old.activation_established_at)
  execute function settings_go_permissions_lifecycle_dep();

create function settings_go_permissions_source_dep()
returns trigger language plpgsql as $$
declare
    v_owner uuid;
begin
    if settings_go_permissions_writer_active() then
        if tg_op = 'DELETE' then return old; end if;
        return new;
    end if;
    if tg_op = 'DELETE' then
        select m.owner_id into v_owner from machines m where m.id = old.machine_id;
        perform settings_bump_go_permissions_account(v_owner, old.account);
        return old;
    elsif tg_op = 'INSERT' then
        select m.owner_id into v_owner from machines m where m.id = new.machine_id;
        perform settings_bump_go_permissions_account(v_owner, new.account);
        return new;
    else
        select m.owner_id into v_owner from machines m where m.id = old.machine_id;
        perform settings_bump_go_permissions_account(v_owner, old.account);
        if new.machine_id is distinct from old.machine_id
           or new.account is distinct from old.account then
            select m.owner_id into v_owner from machines m where m.id = new.machine_id;
            perform settings_bump_go_permissions_account(v_owner, new.account);
        end if;
        return new;
    end if;
end;
$$;

create trigger go_permissions_profile_sources_insdel
  after insert or delete on go_profile_sources
  for each row execute function settings_go_permissions_source_dep();
create trigger go_permissions_profile_sources_upd
  after update on go_profile_sources
  for each row
  when (new.machine_id is distinct from old.machine_id
        or new.account is distinct from old.account
        or new.profile_id is distinct from old.profile_id
        or new.binding_revision is distinct from old.binding_revision
        or new.source_state is distinct from old.source_state
        or new.account_revision is distinct from old.account_revision
        or new.restore_generation is distinct from old.restore_generation
        or new.declaration_lineage is distinct from old.declaration_lineage)
  execute function settings_go_permissions_source_dep();

create function settings_go_permissions_launch_dep()
returns trigger language plpgsql as $$
declare
    v_owner uuid;
begin
    if settings_go_permissions_writer_active() then
        if tg_op = 'DELETE' then return old; end if;
        return new;
    end if;
    if tg_op = 'DELETE' then
        select m.owner_id into v_owner from machines m where m.id = old.machine_id;
        perform settings_bump_go_permissions_account(v_owner, old.account);
        return old;
    elsif tg_op = 'INSERT' then
        select m.owner_id into v_owner from machines m where m.id = new.machine_id;
        perform settings_bump_go_permissions_account(v_owner, new.account);
        return new;
    else
        select m.owner_id into v_owner from machines m where m.id = old.machine_id;
        perform settings_bump_go_permissions_account(v_owner, old.account);
        if new.machine_id is distinct from old.machine_id
           or new.account is distinct from old.account then
            select m.owner_id into v_owner from machines m where m.id = new.machine_id;
            perform settings_bump_go_permissions_account(v_owner, new.account);
        end if;
        return new;
    end if;
end;
$$;

create trigger go_permissions_launch_declarations_insdel
  after insert or delete on go_launch_declarations
  for each row execute function settings_go_permissions_launch_dep();
create trigger go_permissions_launch_declarations_upd
  after update on go_launch_declarations
  for each row
  when (new.machine_id is distinct from old.machine_id
        or new.harness is distinct from old.harness
        or new.account is distinct from old.account
        or new.profile_id is distinct from old.profile_id
        or new.binding_revision is distinct from old.binding_revision
        or new.catalog_state is distinct from old.catalog_state
        or new.catalog_generation is distinct from old.catalog_generation
        or new.restore_generation is distinct from old.restore_generation)
  execute function settings_go_permissions_launch_dep();

create function settings_go_permissions_account_revision_dep()
returns trigger language plpgsql as $$
declare
    v_owner uuid;
begin
    if settings_go_permissions_writer_active() then
        if tg_op = 'DELETE' then return old; end if;
        return new;
    end if;
    if tg_op = 'DELETE' then
        select m.owner_id into v_owner from machines m where m.id = old.machine_id;
        perform settings_bump_go_permissions_account(v_owner, old.account);
        return old;
    elsif tg_op = 'INSERT' then
        select m.owner_id into v_owner from machines m where m.id = new.machine_id;
        perform settings_bump_go_permissions_account(v_owner, new.account);
        return new;
    else
        select m.owner_id into v_owner from machines m where m.id = old.machine_id;
        perform settings_bump_go_permissions_account(v_owner, old.account);
        if new.machine_id is distinct from old.machine_id
           or new.account is distinct from old.account then
            select m.owner_id into v_owner from machines m where m.id = new.machine_id;
            perform settings_bump_go_permissions_account(v_owner, new.account);
        end if;
        return new;
    end if;
end;
$$;

create trigger go_permissions_account_revisions_insdel
  after insert or delete on go_account_revisions
  for each row execute function settings_go_permissions_account_revision_dep();
create trigger go_permissions_account_revisions_upd
  after update on go_account_revisions
  for each row
  when (new.machine_id is distinct from old.machine_id
        or new.account is distinct from old.account
        or new.revision is distinct from old.revision)
  execute function settings_go_permissions_account_revision_dep();

create function settings_go_permissions_catalog_dep()
returns trigger language plpgsql as $$
declare
    v_owner uuid;
begin
    if settings_go_permissions_writer_active() then
        if tg_op = 'DELETE' then return old; end if;
        return new;
    end if;
    if tg_op = 'DELETE' then
        select m.owner_id into v_owner from machines m where m.id = old.machine_id;
        perform settings_bump_go_permissions_account(v_owner, old.account);
        return old;
    elsif tg_op = 'INSERT' then
        select m.owner_id into v_owner from machines m where m.id = new.machine_id;
        perform settings_bump_go_permissions_account(v_owner, new.account);
        return new;
    else
        select m.owner_id into v_owner from machines m where m.id = old.machine_id;
        perform settings_bump_go_permissions_account(v_owner, old.account);
        if new.machine_id is distinct from old.machine_id
           or new.account is distinct from old.account then
            select m.owner_id into v_owner from machines m where m.id = new.machine_id;
            perform settings_bump_go_permissions_account(v_owner, new.account);
        end if;
        return new;
    end if;
end;
$$;

create trigger go_permissions_catalog_generations_insdel
  after insert or delete on go_catalog_generations
  for each row execute function settings_go_permissions_catalog_dep();
create trigger go_permissions_catalog_generations_upd
  after update on go_catalog_generations
  for each row
  when (new.machine_id is distinct from old.machine_id
        or new.harness is distinct from old.harness
        or new.account is distinct from old.account
        or new.generation is distinct from old.generation)
  execute function settings_go_permissions_catalog_dep();
