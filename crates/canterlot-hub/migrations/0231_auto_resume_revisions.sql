alter table queue_state
  add column auto_resume_arm_revision bigint not null default 0
    check (auto_resume_arm_revision >= 0),
  add column auto_resume_cancel_revision bigint not null default 0
    check (auto_resume_cancel_revision >= 0);

-- Сортировка оставляет повторы значимыми, а jsonb уже сравнивает объекты без учёта порядка ключей.
create function advance_auto_resume_revisions() returns trigger language plpgsql as $$
begin
  if new.pause_reasons is distinct from old.pause_reasons then
    if (select jsonb_agg(reason order by reason) from jsonb_array_elements(new.pause_reasons) as reasons(reason)
        where reason->>'reason' = 'limit_reached')
      is distinct from
       (select jsonb_agg(reason order by reason) from jsonb_array_elements(old.pause_reasons) as reasons(reason)
        where reason->>'reason' = 'limit_reached')
    then
      new.auto_resume_arm_revision = old.auto_resume_arm_revision + 1;
    end if;
  end if;

  if new.hold_reasons is distinct from old.hold_reasons then
    if (select jsonb_agg(reason order by reason) from jsonb_array_elements(new.hold_reasons) as reasons(reason)
        where reason->>'reason' = 'quota_exhausted')
      is distinct from
       (select jsonb_agg(reason order by reason) from jsonb_array_elements(old.hold_reasons) as reasons(reason)
        where reason->>'reason' = 'quota_exhausted')
    then
      new.auto_resume_cancel_revision = old.auto_resume_cancel_revision + 1;
    end if;
  end if;

  return new;
end;
$$;

create trigger advance_auto_resume_revisions
  before update of pause_reasons, hold_reasons on queue_state
  for each row
  when (new.pause_reasons is distinct from old.pause_reasons or
        new.hold_reasons is distinct from old.hold_reasons)
  execute function advance_auto_resume_revisions();
