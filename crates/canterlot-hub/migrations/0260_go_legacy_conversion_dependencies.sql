-- Узкие монотонные поколения для перевода прежнего входа Go.
-- Существующие миграции не меняются: новые триггеры поднимают только ключи,
-- которые читает карточка go_legacy_conversion, и не пишут на служебные
-- обновления, не меняющие её охват.

-- Признак старой области: провайдер opencode или модель opencode-go/*.
create function settings_go_legacy_harness_legacy_match(
    p_provider text,
    p_models jsonb
) returns boolean language sql immutable as $$
    select p_provider = 'opencode'
        or (jsonb_typeof(coalesce(p_models, '[]'::jsonb)) = 'array'
            and exists (
                select 1
                  from jsonb_array_elements(coalesce(p_models, '[]'::jsonb)) model
                 where model->>'id' like 'opencode-go/%'
            ))
$$;

create function settings_go_legacy_manual_rule_present(
    p_owner uuid,
    p_machine uuid,
    p_harness text
) returns boolean language sql stable as $$
    select exists (
        select 1
          from quota_binding_overrides r
         where r.owner_id = p_owner
           and r.machine_id = p_machine
           and r.harness = p_harness
           and r.target_kind = 'pair'
           and r.target_subscription = 'opencode'
    )
$$;

-- Может ли чат с такой моделью попасть в затронутые: opencode-go или
-- подходящая группа ручного правила на эту пару.
create function settings_go_legacy_chat_potential(
    p_owner uuid,
    p_machine uuid,
    p_harness text,
    p_model text,
    p_pending text
) returns boolean language sql stable as $$
    select coalesce(p_model, '') like 'opencode-go/%'
        or coalesce(p_pending, '') like 'opencode-go/%'
        or exists (
            select 1
              from quota_binding_overrides r
             where r.owner_id = p_owner
               and r.machine_id = p_machine
               and r.harness = p_harness
               and r.target_kind = 'pair'
               and r.target_subscription = 'opencode'
               and (
                   case when p_harness in ('opencode', 'pi') then
                       r.group_kind = 'prefix'
                       and coalesce(nullif(p_pending, ''), p_model) like '%/%'
                       and split_part(
                               coalesce(nullif(p_pending, ''), p_model),
                               '/',
                               1
                           ) = r.provider_group
                   else
                       r.group_kind = 'native'
                   end
               )
        )
$$;

-- Состав машины и харнесса определяет старые области и условие метки для чатов.
-- Строка обновляется upsert-ом при обычном отчёте машины; поколение двигают
-- только фактические изменения значимых полей, состава или принадлежности машины.
create function settings_bump_go_harness_dependency() returns trigger language plpgsql as $$
declare
    old_owner uuid;
    new_owner uuid;
    old_key text;
    new_key text;
    old_legacy boolean := false;
    new_legacy boolean := false;
    old_relevant boolean := false;
    new_relevant boolean := false;
    old_state text;
    new_state text;
begin
    if TG_OP = 'INSERT' then
        select owner_id into new_owner from machines where id = NEW.machine_id;
        perform settings_bump_dependency(
            'value:go_scope:' || NEW.machine_id::text || ':' || NEW.harness
        );
        if new_owner is not null and NEW.account ~ '^[a-z0-9-]{1,40}$' then
            new_legacy := settings_go_legacy_harness_legacy_match(
                NEW.provider,
                NEW.models
            );
            new_relevant := new_legacy
                or settings_go_legacy_manual_rule_present(
                    new_owner,
                    NEW.machine_id,
                    NEW.harness
                );
            if new_relevant then
                perform settings_bump_dependency(
                    'value:go_legacy_scopes:' || new_owner::text || ':' || NEW.account
                );
            end if;
        end if;
        return NEW;
    elsif TG_OP = 'DELETE' then
        select owner_id into old_owner from machines where id = OLD.machine_id;
        perform settings_bump_dependency(
            'value:go_scope:' || OLD.machine_id::text || ':' || OLD.harness
        );
        if old_owner is not null and OLD.account ~ '^[a-z0-9-]{1,40}$' then
            old_legacy := settings_go_legacy_harness_legacy_match(
                OLD.provider,
                OLD.models
            );
            old_relevant := old_legacy
                or settings_go_legacy_manual_rule_present(
                    old_owner,
                    OLD.machine_id,
                    OLD.harness
                );
            if old_relevant then
                perform settings_bump_dependency(
                    'value:go_legacy_scopes:' || old_owner::text || ':' || OLD.account
                );
            end if;
        end if;
        return OLD;
    else
        select owner_id into old_owner from machines where id = OLD.machine_id;
        select owner_id into new_owner from machines where id = NEW.machine_id;
        old_key := 'value:go_scope:' || OLD.machine_id::text || ':' || OLD.harness;
        new_key := 'value:go_scope:' || NEW.machine_id::text || ':' || NEW.harness;
        perform settings_bump_dependency(old_key);
        if new_key <> old_key then
            perform settings_bump_dependency(new_key);
        end if;
        old_legacy := settings_go_legacy_harness_legacy_match(
            OLD.provider,
            OLD.models
        );
        new_legacy := settings_go_legacy_harness_legacy_match(
            NEW.provider,
            NEW.models
        );
        if old_owner is not null and OLD.account ~ '^[a-z0-9-]{1,40}$' then
            old_relevant := old_legacy
                or settings_go_legacy_manual_rule_present(
                    old_owner,
                    OLD.machine_id,
                    OLD.harness
                );
        end if;
        if new_owner is not null and NEW.account ~ '^[a-z0-9-]{1,40}$' then
            new_relevant := new_legacy
                or settings_go_legacy_manual_rule_present(
                    new_owner,
                    NEW.machine_id,
                    NEW.harness
                );
        end if;
        if old_relevant then
            old_state := old_owner::text || ':' || OLD.account || ':'
                || OLD.machine_id::text || ':' || OLD.harness || ':'
                || old_legacy::text;
        end if;
        if new_relevant then
            new_state := new_owner::text || ':' || NEW.account || ':'
                || NEW.machine_id::text || ':' || NEW.harness || ':'
                || new_legacy::text;
        end if;
        if old_state is distinct from new_state then
            if old_state is not null then
                perform settings_bump_dependency(
                    'value:go_legacy_scopes:' || old_owner::text || ':' || OLD.account
                );
            end if;
            if new_state is not null then
                perform settings_bump_dependency(
                    'value:go_legacy_scopes:' || new_owner::text || ':' || NEW.account
                );
            end if;
        end if;
        return NEW;
    end if;
end;
$$;

create trigger machine_harnesses_go_membership_dep_ins
  after insert on machine_harnesses
  for each row execute function settings_bump_go_harness_dependency();
create trigger machine_harnesses_go_membership_dep_upd
  after update on machine_harnesses
  for each row
  when (NEW.machine_id is distinct from OLD.machine_id
        or NEW.harness is distinct from OLD.harness
        or NEW.account is distinct from OLD.account
        or NEW.provider is distinct from OLD.provider
        or NEW.models is distinct from OLD.models)
  execute function settings_bump_go_harness_dependency();
create trigger machine_harnesses_go_membership_dep_del
  after delete on machine_harnesses
  for each row execute function settings_bump_go_harness_dependency();

-- Передача машины другому владельцу меняет владельца всех её старых областей.
create function settings_bump_go_machine_owner_dependency() returns trigger language plpgsql as $$
declare
    item record;
    legacy boolean;
begin
    for item in
        select harness, provider, models, account
          from machine_harnesses
         where machine_id = NEW.id
    loop
        if item.account ~ '^[a-z0-9-]{1,40}$' then
            legacy := settings_go_legacy_harness_legacy_match(
                item.provider,
                item.models
            );
            if legacy or settings_go_legacy_manual_rule_present(
                OLD.owner_id,
                NEW.id,
                item.harness
            ) then
                perform settings_bump_dependency(
                    'value:go_legacy_scopes:' || OLD.owner_id::text || ':' || item.account
                );
            end if;
            if legacy or settings_go_legacy_manual_rule_present(
                NEW.owner_id,
                NEW.id,
                item.harness
            ) then
                perform settings_bump_dependency(
                    'value:go_legacy_scopes:' || NEW.owner_id::text || ':' || item.account
                );
            end if;
        end if;
    end loop;
    return NEW;
end;
$$;

create trigger machines_go_membership_owner_dep
  after update of owner_id on machines
  for each row
  when (NEW.owner_id is distinct from OLD.owner_id)
  execute function settings_bump_go_machine_owner_dependency();

-- Ручное правило привязки — часть охвата перевода: даже смена и возврат цели,
-- ключа или ревизии не оживляют старое основание. Отдельные ключи охвата ловят
-- отсутствующее при предпросмотре правило, вошедшее и вышедшее из совпадения.
create function settings_bump_limit_rule_dependency() returns trigger language plpgsql as $$
declare
    old_rule_key text;
    new_rule_key text;
    old_target_key text := '';
    new_target_key text := '';
    old_scope_key text := '';
    new_scope_key text := '';
begin
    if TG_OP in ('UPDATE', 'DELETE') then
        old_rule_key := 'value:limit_rule:' || OLD.owner_id::text || ':'
            || OLD.machine_id::text || ':' || OLD.harness || ':'
            || OLD.group_kind || ':' || OLD.provider_group;
        if OLD.target_kind = 'pair'
            and OLD.target_subscription = 'opencode'
            and OLD.target_account ~ '^[a-z0-9-]{1,40}$'
        then
            old_target_key := 'value:go_legacy_rules:' || OLD.owner_id::text
                || ':' || OLD.target_account;
        end if;
        if (OLD.group_kind = 'prefix' and OLD.provider_group = 'opencode-go')
            or (OLD.group_kind = 'native' and OLD.harness = 'opencode')
        then
            old_scope_key := 'value:go_legacy_rules_scope:' || OLD.owner_id::text
                || ':' || OLD.machine_id::text || ':' || OLD.harness;
        end if;
    end if;
    if TG_OP in ('INSERT', 'UPDATE') then
        new_rule_key := 'value:limit_rule:' || NEW.owner_id::text || ':'
            || NEW.machine_id::text || ':' || NEW.harness || ':'
            || NEW.group_kind || ':' || NEW.provider_group;
        if NEW.target_kind = 'pair'
            and NEW.target_subscription = 'opencode'
            and NEW.target_account ~ '^[a-z0-9-]{1,40}$'
        then
            new_target_key := 'value:go_legacy_rules:' || NEW.owner_id::text
                || ':' || NEW.target_account;
        end if;
        if (NEW.group_kind = 'prefix' and NEW.provider_group = 'opencode-go')
            or (NEW.group_kind = 'native' and NEW.harness = 'opencode')
        then
            new_scope_key := 'value:go_legacy_rules_scope:' || NEW.owner_id::text
                || ':' || NEW.machine_id::text || ':' || NEW.harness;
        end if;
    end if;
    if old_rule_key is not null then
        perform settings_bump_dependency(old_rule_key);
    end if;
    if new_rule_key is not null
        and (old_rule_key is null or new_rule_key <> old_rule_key)
    then
        perform settings_bump_dependency(new_rule_key);
    end if;
    if old_target_key is distinct from new_target_key then
        if old_target_key <> '' then
            perform settings_bump_dependency(old_target_key);
        end if;
        if new_target_key <> '' then
            perform settings_bump_dependency(new_target_key);
        end if;
    end if;
    if old_scope_key is distinct from new_scope_key then
        if old_scope_key <> '' then
            perform settings_bump_dependency(old_scope_key);
        end if;
        if new_scope_key <> '' then
            perform settings_bump_dependency(new_scope_key);
        end if;
    end if;
    if TG_OP = 'DELETE' then
        return OLD;
    end if;
    return NEW;
end;
$$;

create trigger quota_binding_overrides_dep_ins
  after insert on quota_binding_overrides
  for each row execute function settings_bump_limit_rule_dependency();
create trigger quota_binding_overrides_dep_upd
  after update on quota_binding_overrides
  for each row
  when (NEW.owner_id is distinct from OLD.owner_id
        or NEW.machine_id is distinct from OLD.machine_id
        or NEW.harness is distinct from OLD.harness
        or NEW.group_kind is distinct from OLD.group_kind
        or NEW.provider_group is distinct from OLD.provider_group
        or NEW.target_kind is distinct from OLD.target_kind
        or NEW.target_subscription is distinct from OLD.target_subscription
        or NEW.target_account is distinct from OLD.target_account
        or NEW.revision is distinct from OLD.revision)
  execute function settings_bump_limit_rule_dependency();
create trigger quota_binding_overrides_dep_del
  after delete on quota_binding_overrides
  for each row execute function settings_bump_limit_rule_dependency();

-- Старые бесплатные запреты переносятся в именованную пару. Следим только за
-- legacy-областью (`account = ''`), чтобы запись именованной копии тем же
-- писателем не отзывала собственное основание.
create function settings_bump_go_legacy_free_dependency() returns trigger language plpgsql as $$
declare
    row_json jsonb;
begin
    if TG_OP = 'INSERT' then
        if NEW.account = '' then
            row_json := to_jsonb(NEW);
            perform settings_bump_dependency(
                'value:go_legacy_free:' || (row_json->>'machine_id') || ':' ||
                (row_json->>'harness') || ':' || (row_json->>'provider')
            );
        end if;
        return NEW;
    elsif TG_OP = 'UPDATE' then
        if OLD.account = '' then
            row_json := to_jsonb(OLD);
            perform settings_bump_dependency(
                'value:go_legacy_free:' || (row_json->>'machine_id') || ':' ||
                (row_json->>'harness') || ':' || (row_json->>'provider')
            );
        elsif NEW.account = '' then
            row_json := to_jsonb(NEW);
            perform settings_bump_dependency(
                'value:go_legacy_free:' || (row_json->>'machine_id') || ':' ||
                (row_json->>'harness') || ':' || (row_json->>'provider')
            );
        end if;
        return NEW;
    else
        if OLD.account = '' then
            row_json := to_jsonb(OLD);
            perform settings_bump_dependency(
                'value:go_legacy_free:' || (row_json->>'machine_id') || ':' ||
                (row_json->>'harness') || ':' || (row_json->>'provider')
            );
        end if;
        return OLD;
    end if;
end;
$$;

create trigger free_tier_exhaustions_go_legacy_dep_ins
  after insert on free_tier_exhaustions
  for each row when (NEW.account = '')
  execute function settings_bump_go_legacy_free_dependency();
create trigger free_tier_exhaustions_go_legacy_dep_upd
  after update on free_tier_exhaustions
  for each row
  when ((OLD.account = '' or NEW.account = '')
        and (NEW.machine_id is distinct from OLD.machine_id
             or NEW.harness is distinct from OLD.harness
             or NEW.provider is distinct from OLD.provider
             or NEW.model is distinct from OLD.model
             or NEW.resets_at is distinct from OLD.resets_at
             or NEW.observed_at is distinct from OLD.observed_at
             or NEW.account is distinct from OLD.account))
  execute function settings_bump_go_legacy_free_dependency();
create trigger free_tier_exhaustions_go_legacy_dep_del
  after delete on free_tier_exhaustions
  for each row when (OLD.account = '')
  execute function settings_bump_go_legacy_free_dependency();

-- Затронутые чаты: смена модели, ожидаемой модели, машины или привязки может
-- добавить или убрать чат из охвата. Несовпадающие модели без подходящего
-- ручного правила поколение не двигают.
create function settings_bump_go_legacy_chat_dependency() returns trigger language plpgsql as $$
declare
    old_key text;
    new_key text;
begin
    if TG_OP = 'INSERT' then
        if settings_go_legacy_chat_potential(
            NEW.owner_id,
            NEW.machine_id,
            NEW.harness,
            NEW.model,
            NEW.pending_settings->>'model'
        ) then
            perform settings_bump_dependency(
                'value:go_legacy_chats:' || NEW.owner_id::text || ':'
                || NEW.machine_id::text || ':' || NEW.harness
            );
        end if;
        return NEW;
    elsif TG_OP = 'DELETE' then
        if settings_go_legacy_chat_potential(
            OLD.owner_id,
            OLD.machine_id,
            OLD.harness,
            OLD.model,
            OLD.pending_settings->>'model'
        ) then
            perform settings_bump_dependency(
                'value:go_legacy_chats:' || OLD.owner_id::text || ':'
                || OLD.machine_id::text || ':' || OLD.harness
            );
        end if;
        return OLD;
    else
        if NEW.model is not distinct from OLD.model
            and NEW.pending_settings->>'model' is not distinct from OLD.pending_settings->>'model'
            and NEW.machine_id is not distinct from OLD.machine_id
            and NEW.harness is not distinct from OLD.harness
            and NEW.owner_id is not distinct from OLD.owner_id
        then
            return NEW;
        end if;
        if settings_go_legacy_chat_potential(
            OLD.owner_id,
            OLD.machine_id,
            OLD.harness,
            OLD.model,
            OLD.pending_settings->>'model'
        ) then
            old_key := 'value:go_legacy_chats:' || OLD.owner_id::text || ':'
                || OLD.machine_id::text || ':' || OLD.harness;
            perform settings_bump_dependency(old_key);
        end if;
        if settings_go_legacy_chat_potential(
            NEW.owner_id,
            NEW.machine_id,
            NEW.harness,
            NEW.model,
            NEW.pending_settings->>'model'
        ) then
            new_key := 'value:go_legacy_chats:' || NEW.owner_id::text || ':'
                || NEW.machine_id::text || ':' || NEW.harness;
            if old_key is null or new_key <> old_key then
                perform settings_bump_dependency(new_key);
            end if;
        end if;
        return NEW;
    end if;
end;
$$;

create trigger conversations_go_legacy_chat_dep_ins
  after insert on conversations
  for each row execute function settings_bump_go_legacy_chat_dependency();
create trigger conversations_go_legacy_chat_dep_upd
  after update of model, pending_settings, machine_id, harness, owner_id on conversations
  for each row execute function settings_bump_go_legacy_chat_dependency();
create trigger conversations_go_legacy_chat_dep_del
  after delete on conversations
  for each row execute function settings_bump_go_legacy_chat_dependency();

-- Скрытая боковая копия меняет видимость конкретного чата.
create trigger conversations_go_legacy_side_dep
  after update of side_of on conversations
  for each row
  when (NEW.side_of is distinct from OLD.side_of)
  execute function settings_bump_row_dependency('role', 'id');

-- Именованная привязка исключает чат из старого охвата.
create function settings_bump_go_legacy_binding_dependency() returns trigger language plpgsql as $$
declare
    model text;
    pending text;
    old_key text;
    new_key text;
begin
    if TG_OP = 'INSERT' then
        select c.model, c.pending_settings->>'model'
          into model, pending
          from conversations c
         where c.id = NEW.conversation_id and c.owner_id = NEW.owner_id
           and c.machine_id = NEW.machine_id and c.harness = NEW.harness;
        if found and settings_go_legacy_chat_potential(
            NEW.owner_id,
            NEW.machine_id,
            NEW.harness,
            model,
            pending
        ) then
            perform settings_bump_dependency(
                'value:go_legacy_chats:' || NEW.owner_id::text || ':'
                || NEW.machine_id::text || ':' || NEW.harness
            );
        end if;
        return NEW;
    elsif TG_OP = 'DELETE' then
        select c.model, c.pending_settings->>'model'
          into model, pending
          from conversations c
         where c.id = OLD.conversation_id and c.owner_id = OLD.owner_id
           and c.machine_id = OLD.machine_id and c.harness = OLD.harness;
        if found and settings_go_legacy_chat_potential(
            OLD.owner_id,
            OLD.machine_id,
            OLD.harness,
            model,
            pending
        ) then
            perform settings_bump_dependency(
                'value:go_legacy_chats:' || OLD.owner_id::text || ':'
                || OLD.machine_id::text || ':' || OLD.harness
            );
        end if;
        return OLD;
    else
        if NEW.conversation_id is not distinct from OLD.conversation_id
            and NEW.owner_id is not distinct from OLD.owner_id
            and NEW.machine_id is not distinct from OLD.machine_id
            and NEW.harness is not distinct from OLD.harness
        then
            return NEW;
        end if;
        select c.model, c.pending_settings->>'model'
          into model, pending
          from conversations c
         where c.id = OLD.conversation_id and c.owner_id = OLD.owner_id
           and c.machine_id = OLD.machine_id and c.harness = OLD.harness;
        if found and settings_go_legacy_chat_potential(
            OLD.owner_id,
            OLD.machine_id,
            OLD.harness,
            model,
            pending
        ) then
            old_key := 'value:go_legacy_chats:' || OLD.owner_id::text || ':'
                || OLD.machine_id::text || ':' || OLD.harness;
            perform settings_bump_dependency(old_key);
        end if;
        select c.model, c.pending_settings->>'model'
          into model, pending
          from conversations c
         where c.id = NEW.conversation_id and c.owner_id = NEW.owner_id
           and c.machine_id = NEW.machine_id and c.harness = NEW.harness;
        if found and settings_go_legacy_chat_potential(
            NEW.owner_id,
            NEW.machine_id,
            NEW.harness,
            model,
            pending
        ) then
            new_key := 'value:go_legacy_chats:' || NEW.owner_id::text || ':'
                || NEW.machine_id::text || ':' || NEW.harness;
            if old_key is null or new_key <> old_key then
                perform settings_bump_dependency(new_key);
            end if;
        end if;
        return NEW;
    end if;
end;
$$;

create trigger go_chat_bindings_go_legacy_dep_ins
  after insert on go_chat_bindings
  for each row execute function settings_bump_go_legacy_binding_dependency();
create trigger go_chat_bindings_go_legacy_dep_upd
  after update of conversation_id, owner_id, machine_id, harness on go_chat_bindings
  for each row execute function settings_bump_go_legacy_binding_dependency();
create trigger go_chat_bindings_go_legacy_dep_del
  after delete on go_chat_bindings
  for each row execute function settings_bump_go_legacy_binding_dependency();

-- Расписания: новая, удалённая или перенацеленная запись на затронутый чат или
-- машину меняет охват. Правки имени, cron, enabled и прочих полей сюда не входят.
create function settings_bump_go_legacy_schedule_dependency() returns trigger language plpgsql as $$
declare
    old_key text;
    new_key text;
    old_owner uuid;
    old_target jsonb;
    new_owner uuid;
    new_target jsonb;
    derived_owner uuid;
    derived_target jsonb;
    raw_id text;
    canonical_id text;
    candidate_key text;
    slot integer;
begin
    if TG_OP = 'UPDATE' then
        if NEW.target is not distinct from OLD.target
            and NEW.go_intent is not distinct from OLD.go_intent
            and NEW.go_account is not distinct from OLD.go_account
            and NEW.owner_id is not distinct from OLD.owner_id
        then
            return NEW;
        end if;
    end if;
    -- Старый ключ существует только у UPDATE/DELETE, новый — у INSERT/UPDATE.
    if TG_OP in ('UPDATE', 'DELETE') then
        old_owner := OLD.owner_id;
        old_target := OLD.target;
    end if;
    if TG_OP in ('INSERT', 'UPDATE') then
        new_owner := NEW.owner_id;
        new_target := NEW.target;
    end if;
    for slot in 1..2 loop
        if slot = 1 then
            derived_owner := old_owner;
            derived_target := old_target;
        else
            derived_owner := new_owner;
            derived_target := new_target;
        end if;
        raw_id := null;
        canonical_id := null;
        candidate_key := null;
        if derived_target is not null and jsonb_typeof(derived_target) = 'object' then
            -- Распознаём только известные виды цели и канонизируем UUID так же, как ключи Rust.
            if derived_target->>'kind' in ('existing_session', 'session_report') then
                if jsonb_typeof(derived_target->'conversation_id') = 'string' then
                    raw_id := lower(derived_target->>'conversation_id');
                end if;
            elsif derived_target->>'kind' = 'new_session' then
                if jsonb_typeof(derived_target->'machine_id') = 'string' then
                    raw_id := lower(derived_target->>'machine_id');
                end if;
            end if;
            if raw_id ~ '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$' then
                canonical_id := raw_id;
            elsif raw_id ~ '^[0-9a-f]{32}$' then
                canonical_id := substr(raw_id, 1, 8) || '-' || substr(raw_id, 9, 4) || '-'
                    || substr(raw_id, 13, 4) || '-' || substr(raw_id, 17, 4) || '-'
                    || substr(raw_id, 21, 12);
            elsif raw_id ~ '^\{[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\}$' then
                canonical_id := substr(raw_id, 2, 36);
            elsif raw_id ~ '^urn:uuid:[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$' then
                canonical_id := substr(raw_id, 10, 36);
            end if;
            if canonical_id is not null then
                if derived_target->>'kind' in ('existing_session', 'session_report') then
                    candidate_key := 'value:go_legacy_schedules_chat:'
                        || derived_owner::text || ':' || canonical_id;
                elsif derived_target->>'kind' = 'new_session' then
                    candidate_key := 'value:go_legacy_schedules_machine:'
                        || derived_owner::text || ':' || canonical_id;
                end if;
            end if;
        end if;
        if slot = 1 then
            old_key := candidate_key;
        else
            new_key := candidate_key;
        end if;
    end loop;
    if old_key is not null then
        perform settings_bump_dependency(old_key);
    end if;
    if new_key is not null and (old_key is null or new_key <> old_key) then
        perform settings_bump_dependency(new_key);
    end if;
    if TG_OP = 'DELETE' then
        return OLD;
    end if;
    return NEW;
end;
$$;

create trigger schedules_go_legacy_dep_ins
  after insert on schedules
  for each row execute function settings_bump_go_legacy_schedule_dependency();
create trigger schedules_go_legacy_dep_upd
  after update of target, go_intent, go_account, owner_id on schedules
  for each row execute function settings_bump_go_legacy_schedule_dependency();
create trigger schedules_go_legacy_dep_del
  after delete on schedules
  for each row execute function settings_bump_go_legacy_schedule_dependency();
