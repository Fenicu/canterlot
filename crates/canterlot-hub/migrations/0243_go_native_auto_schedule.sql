-- В 0241 имя проверки выбрал PostgreSQL. Ищем её по столбцу, чтобы не
-- зависеть от нумерации остальных проверок расписания.
do $$
declare previous_check name;
begin
  select conname into strict previous_check from pg_constraint
   where conrelid='schedules'::regclass and contype='c'
     and (select attnum from pg_attribute where attrelid=conrelid and attname='go_native_choice')=any(conkey);
  execute format('alter table schedules drop constraint %I', previous_check);
end $$;

alter table schedules
  drop constraint schedules_go_intent_shape,
  add constraint schedules_go_intent_shape check (
    (go_intent is null and go_account is null and go_native_choice is null)
    or (go_intent is not null and go_intent='explicit'
        and go_account is not null and go_account ~ '^[a-z0-9-]{1,40}$'
        and (go_native_choice is null or jsonb_typeof(go_native_choice)='object'))
    or (go_intent is not null and go_intent='auto' and go_account is null and go_native_choice is null)
    or (go_intent is not null and go_intent='native_auto' and go_account is null
        and go_native_choice is not null
        and go_native_choice->'version' is not distinct from '1'::jsonb
        and jsonb_typeof(go_native_choice->'choices') is not distinct from 'array'
        and jsonb_array_length(go_native_choice->'choices')>0)
  );
