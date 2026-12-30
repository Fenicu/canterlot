-- Узкие монотонные поколения для перевода прежнего входа Go.
-- Существующие миграции не меняются: новые триггеры поднимают только ключи,
-- которые читает карточка go_legacy_conversion, и не пишут на служебные
-- обновления, не меняющие её охват.

-- Состав машины и харнесса определяет старые области Go. Меняются только
-- значимые поля; заголовок и прочие описания поколение не двигают.
create function settings_bump_go_scope_dependency() returns trigger language plpgsql as $$
declare
    row_json jsonb;
begin
    row_json := case when TG_OP = 'DELETE' then to_jsonb(OLD) else to_jsonb(NEW) end;
    if row_json->>'machine_id' is not null and row_json->>'harness' is not null then
        perform settings_bump_dependency(
            'value:go_scope:' || (row_json->>'machine_id') || ':' || (row_json->>'harness')
        );
    end if;
    if TG_OP = 'DELETE' then
        return OLD;
    end if;
    return NEW;
end;
$$;

create trigger machine_harnesses_go_scope_dep_ins
  after insert on machine_harnesses
  for each row execute function settings_bump_go_scope_dependency();
create trigger machine_harnesses_go_scope_dep_upd
  after update on machine_harnesses
  for each row
  when (NEW.machine_id is distinct from OLD.machine_id
        or NEW.harness is distinct from OLD.harness
        or NEW.account is distinct from OLD.account
        or NEW.provider is distinct from OLD.provider
        or NEW.models is distinct from OLD.models)
  execute function settings_bump_go_scope_dependency();
create trigger machine_harnesses_go_scope_dep_del
  after delete on machine_harnesses
  for each row execute function settings_bump_go_scope_dependency();

-- Ручное правило привязки — часть охвата перевода: даже смена и возврат цели
-- или ревизии не оживляют старое основание.
create function settings_bump_limit_rule_dependency() returns trigger language plpgsql as $$
declare
    row_json jsonb;
begin
    row_json := case when TG_OP = 'DELETE' then to_jsonb(OLD) else to_jsonb(NEW) end;
    perform settings_bump_dependency(
        'value:limit_rule:' || (row_json->>'owner_id') || ':' ||
        (row_json->>'machine_id') || ':' || (row_json->>'harness') || ':' ||
        (row_json->>'group_kind') || ':' || coalesce(row_json->>'provider_group', '')
    );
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
