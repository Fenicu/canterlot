-- Счётчики прежних версий остаются без свидетельства. Номера подтверждений
-- берутся из назначения того же владельца, без повторного чтения источника.
alter table go_purged_paid_workload
  add column confirmed_source_pin_id bigint,
  add column through_pin_id bigint,
  add constraint go_purged_paid_workload_evidence check (
    num_nonnulls(confirmed_source_pin_id, through_pin_id) in (0, 2)
    and (confirmed_source_pin_id is null or (
      confirmed_source_pin_id > 0 and through_pin_id >= confirmed_source_pin_id
    ))
  );

alter table go_completed_paid_workload
  add column confirmed_source_pin_id bigint,
  add column through_pin_id bigint,
  add constraint go_completed_paid_workload_evidence check (
    num_nonnulls(confirmed_source_pin_id, through_pin_id) in (0, 2)
    and (confirmed_source_pin_id is null or (
      confirmed_source_pin_id > 0 and through_pin_id >= confirmed_source_pin_id
      and restore_generation is not null and not synthetic
    ))
  );

-- Имена прежних ограничений сгенерированы PostgreSQL. В каждой из этих
-- таблиц до замены ровно одно ограничение уникальности.
do $$
declare
  workload regclass;
  old_key name;
begin
  foreach workload in array array['go_purged_paid_workload'::regclass,
                                  'go_completed_paid_workload'::regclass] loop
    select conname into strict old_key
      from pg_constraint where conrelid = workload and contype = 'u';
    execute format('alter table %s drop constraint %I', workload, old_key);
  end loop;
end;
$$;

alter table go_purged_paid_workload
  add constraint go_purged_paid_workload_cohort unique nulls not distinct
    (owner_id, subscription, account, source_profile_id, confirmed_source_pin_id, through_pin_id);

alter table go_completed_paid_workload
  add constraint go_completed_paid_workload_cohort unique nulls not distinct
    (owner_id, provider, account, source_machine_id, source_profile_id, activation_epoch,
     restore_generation, synthetic, confirmed_source_pin_id, through_pin_id);
