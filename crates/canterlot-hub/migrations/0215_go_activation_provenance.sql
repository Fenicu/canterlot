-- Снимки и попытки старого хаба остаются без отметки происхождения.
alter table quota_pair_lifecycle
  add column activation_epoch uuid,
  add column activation_attempt_floor bigint check (activation_attempt_floor >= 0),
  add column activation_established_at timestamptz;

-- Существующие писатели меняют жизненный цикл под замком пары. Триггер
-- также отделяет повторную активацию с тем же идентификатором подтверждения.
create function stamp_go_activation() returns trigger language plpgsql as $$
begin
  if tg_op = 'UPDATE' then
    if old.mode = new.mode
       and old.confirmation_id is not distinct from new.confirmation_id
       and old.polling_machine_id is not distinct from new.polling_machine_id
       and old.converted_at is not distinct from new.converted_at
       and old.activation_epoch is not null then
      return new;
    end if;
  end if;

  if new.mode = 'named' then
    new.activation_epoch := gen_random_uuid();
    new.activation_attempt_floor := coalesce((
      select latest_attempt from go_usage_poll_state
       where owner_id = new.owner_id and provider = new.provider and account = new.account
    ), 0);
    new.activation_established_at := clock_timestamp();
  else
    new.activation_epoch := null;
    new.activation_attempt_floor := null;
    new.activation_established_at := null;
  end if;
  return new;
end;
$$;

create trigger go_activation_provenance
  before insert or update of mode, confirmation_id, polling_machine_id, converted_at
  on quota_pair_lifecycle for each row execute function stamp_go_activation();

update quota_pair_lifecycle set mode = mode where mode = 'named';

alter table go_usage_poll_state
  add column attempt_provenance_attempt bigint check (attempt_provenance_attempt > 0),
  add column attempt_poll_kind text check (attempt_poll_kind in ('trial', 'named')),
  add column attempt_activation_epoch uuid,
  add column attempt_confirmation_id uuid,
  add column attempt_source_revision bigint check (attempt_source_revision > 0);

alter table go_usage_snapshots
  add column poll_kind text check (poll_kind in ('trial', 'named')),
  add column activation_epoch uuid,
  add column confirmation_id uuid,
  add column source_revision bigint check (source_revision > 0);
