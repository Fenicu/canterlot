-- Логическая идентичность предложений настроек и монотонные поколения зависимостей.
-- 0251/0255 остаются без изменений; новые таблицы и триггеры добавляются отдельно.

create table settings_proposal_operations (
    owner_id uuid not null,
    conversation_id uuid not null references conversations(id) on delete cascade,
    operation_key text not null,
    intent_hash text not null,
    request_id uuid not null references requests(id) on delete cascade,
    setting_kind text not null,
    resource_id uuid,
    role_fingerprint text not null,
    access_fingerprint text not null,
    created_at timestamptz not null default clock_timestamp(),
    primary key (owner_id, conversation_id, operation_key),
    unique (request_id)
);
create index settings_proposal_operations_request on settings_proposal_operations (request_id);

create table settings_dependency_generations (
    scope_key text primary key,
    generation bigint not null default 1 check (generation >= 1),
    updated_at timestamptz not null default clock_timestamp()
);

create function settings_bump_dependency(p_key text) returns void language plpgsql as $$
begin
    insert into settings_dependency_generations(scope_key, generation, updated_at)
    values (p_key, 1, clock_timestamp())
    on conflict (scope_key) do update
       set generation = settings_dependency_generations.generation + 1,
           updated_at = clock_timestamp();
end;
$$;

create function settings_bump_row_dependency() returns trigger language plpgsql as $$
declare
    row_json jsonb;
    key_part text;
begin
    if TG_OP = 'DELETE' then
        row_json := to_jsonb(OLD);
    else
        row_json := to_jsonb(NEW);
    end if;
    key_part := row_json ->> TG_ARGV[1];
    if key_part is not null then
        perform settings_bump_dependency(TG_ARGV[0] || ':' || key_part);
    end if;
    if TG_OP = 'DELETE' then
        return OLD;
    end if;
    return NEW;
end;
$$;

create function settings_bump_fixed_dependency() returns trigger language plpgsql as $$
begin
    perform settings_bump_dependency(TG_ARGV[0]);
    if TG_OP = 'DELETE' then
        return OLD;
    end if;
    return NEW;
end;
$$;

create function settings_delete_row_dependency() returns trigger language plpgsql as $$
declare
    row_json jsonb;
    key_part text;
begin
    row_json := to_jsonb(OLD);
    key_part := row_json ->> TG_ARGV[1];
    if key_part is not null then
        delete from settings_dependency_generations
         where scope_key = TG_ARGV[0] || ':' || key_part;
    end if;
    return OLD;
end;
$$;

-- Простые настройки владельца: изменение только служебных отметок времени не двигает поколение.
do $$
declare
    table_name text;
begin
    foreach table_name in array array[
        'provider_billing', 'limit_display', 'hibernate_settings',
        'prompt_suggestion_settings', 'agent_reminder_settings',
        'claude_auto_memory_settings'
    ] loop
        execute format(
            'create trigger %I_dep_insdel after insert or delete on %I for each row
             execute function settings_bump_row_dependency(%L, %L)',
            table_name, table_name, 'value:' || table_name, 'owner_id'
        );
        execute format(
            'create trigger %I_dep_upd after update on %I for each row
             when ((to_jsonb(NEW) - ''updated_at'' - ''created_at'') is distinct from
                   (to_jsonb(OLD) - ''updated_at'' - ''created_at''))
             execute function settings_bump_row_dependency(%L, %L)',
            table_name, table_name, 'value:' || table_name, 'owner_id'
        );
    end loop;
end;
$$;

create trigger limit_settings_thresholds_insdel after insert or delete on limit_settings
for each row execute function settings_bump_row_dependency('setting:limit_thresholds', 'owner_id');
create trigger limit_settings_thresholds_upd after update on limit_settings
for each row when (NEW.warn_remaining_pct is distinct from OLD.warn_remaining_pct
                   or NEW.danger_remaining_pct is distinct from OLD.danger_remaining_pct)
execute function settings_bump_row_dependency('setting:limit_thresholds', 'owner_id');
create trigger limit_settings_reserve_insdel after insert or delete on limit_settings
for each row execute function settings_bump_row_dependency('setting:owner_reserve', 'owner_id');
create trigger limit_settings_reserve_upd after update on limit_settings
for each row when (NEW.reserve_remaining_pct is distinct from OLD.reserve_remaining_pct)
execute function settings_bump_row_dependency('setting:owner_reserve', 'owner_id');

create trigger dictation_terms_dep after insert or update or delete on dictation_terms
for each row execute function settings_bump_row_dependency('setting:dictation_terms', 'owner_id');

create trigger message_snippets_dep_insdel after insert or delete on message_snippets
for each row execute function settings_bump_row_dependency('value:snippet', 'id');
create trigger message_snippets_dep_upd after update on message_snippets
for each row when ((to_jsonb(NEW) - 'updated_at' - 'created_at') is distinct from
                   (to_jsonb(OLD) - 'updated_at' - 'created_at'))
execute function settings_bump_row_dependency('value:snippet', 'id');

-- Расписание: меняются только значимые поля конфигурации, скрытый выбор Go входит.
create trigger schedules_dep_insdel after insert or delete on schedules
for each row execute function settings_bump_row_dependency('value:schedule', 'id');
create trigger schedules_dep_upd after update on schedules
for each row when (
    NEW.name is distinct from OLD.name
    or NEW.enabled is distinct from OLD.enabled
    or NEW.cron is distinct from OLD.cron
    or NEW.timezone is distinct from OLD.timezone
    or NEW.target is distinct from OLD.target
    or NEW.prompt is distinct from OLD.prompt
    or NEW.precheck is distinct from OLD.precheck
    or NEW.precheck_timeout_seconds is distinct from OLD.precheck_timeout_seconds
    or NEW.catch_up_minutes is distinct from OLD.catch_up_minutes
    or NEW.overlap is distinct from OLD.overlap
    or NEW.title_template is distinct from OLD.title_template
    or NEW.memory_domain is distinct from OLD.memory_domain
    or NEW.go_intent is distinct from OLD.go_intent
    or NEW.go_account is distinct from OLD.go_account
    or NEW.go_native_choice is distinct from OLD.go_native_choice
)
execute function settings_bump_row_dependency('value:schedule', 'id');

create trigger machine_opencode_catalog_dep_insdel after insert or delete on machine_opencode_catalog
for each row execute function settings_bump_row_dependency('value:opencode', 'machine_id');
create trigger machine_opencode_catalog_dep_upd after update on machine_opencode_catalog
for each row when (NEW.setting is distinct from OLD.setting)
execute function settings_bump_row_dependency('value:opencode', 'machine_id');

create trigger instruction_presets_dep_insdel after insert or delete on instruction_presets
for each row execute function settings_bump_row_dependency('value:preset', 'id');
create trigger instruction_presets_dep_upd after update on instruction_presets
for each row when (
    NEW.title is distinct from OLD.title
    or NEW.description is distinct from OLD.description
    or NEW.revision is distinct from OLD.revision
    or NEW.deleted_at is distinct from OLD.deleted_at
    or NEW.purpose is distinct from OLD.purpose
)
execute function settings_bump_row_dependency('value:preset', 'id');
create trigger instruction_preset_revisions_dep after insert or update or delete on instruction_preset_revisions
for each row execute function settings_bump_row_dependency('value:preset', 'preset_id');

create trigger owners_routing_dep after update on owners
for each row when (NEW.routing_policy is distinct from OLD.routing_policy
                   or NEW.routing_policy_revision is distinct from OLD.routing_policy_revision)
execute function settings_bump_row_dependency('value:routing', 'id');
create trigger owners_whitelist_dep after update on owners
for each row when (NEW.spawn_whitelist is distinct from OLD.spawn_whitelist
                   or NEW.spawn_whitelist_revision is distinct from OLD.spawn_whitelist_revision)
execute function settings_bump_row_dependency('value:whitelist', 'id');

create trigger cloud_budget_dep after update on cloud_budget
for each row when (NEW.monthly_budget_kopecks is distinct from OLD.monthly_budget_kopecks
                   or NEW.auto_mode is distinct from OLD.auto_mode
                   or NEW.revision is distinct from OLD.revision)
execute function settings_bump_fixed_dependency('value:cloud_budget');
create trigger cloud_block_dep after update on cloud_budget
for each row when (NEW.provider_block_code is distinct from OLD.provider_block_code
                   or NEW.provider_block_at is distinct from OLD.provider_block_at)
execute function settings_bump_fixed_dependency('value:cloud_block');

-- Роль/область разговора: только значимые поля, не заголовок и не служебные отметки.
create trigger conversations_role_dep_upd after update on conversations
for each row when (
    NEW.permission_mode is distinct from OLD.permission_mode
    or (NEW.pending_settings->>'permission_mode') is distinct from (OLD.pending_settings->>'permission_mode')
    or NEW.harness is distinct from OLD.harness
    or NEW.memory_domain is distinct from OLD.memory_domain
    or NEW.workdir is distinct from OLD.workdir
    or NEW.parent_conversation_id is distinct from OLD.parent_conversation_id
    or NEW.spawn_depth is distinct from OLD.spawn_depth
    or NEW.trashed_at is distinct from OLD.trashed_at
    or NEW.machine_id is distinct from OLD.machine_id
)
execute function settings_bump_row_dependency('role', 'id');
create trigger conversations_role_dep_del after delete on conversations
for each row execute function settings_delete_row_dependency('role', 'id');

-- Доступ к машине/её имя: обновления состояния и метрик не входят.
create trigger machines_access_dep_upd after update on machines
for each row when (
    NEW.owner_id is distinct from OLD.owner_id
    or NEW.name is distinct from OLD.name
    or NEW.allowed_roots is distinct from OLD.allowed_roots
    or NEW.memory_work_roots is distinct from OLD.memory_work_roots
    or NEW.accepts_remote_work is distinct from OLD.accepts_remote_work
    or NEW.capabilities is distinct from OLD.capabilities
)
execute function settings_bump_row_dependency('machine', 'id');
create trigger machines_access_dep_del after delete on machines
for each row execute function settings_bump_row_dependency('machine', 'id');
