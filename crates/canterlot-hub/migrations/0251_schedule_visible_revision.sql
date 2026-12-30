-- Видимая агенту ревизия расписания не зависит от обрезаемого журнала событий.
-- Сырая ревизия PWA остаётся в revision и по-прежнему проверяется согласованием.
alter table schedules
  add column visible_revision bigint not null default 1
    check (visible_revision >= 1);

-- Для существующих строк сохраняется прежняя сырая ревизия, чтобы обычные
-- согласования и ссылки на base_revision не сломались при переходе.
update schedules set visible_revision = greatest(revision, 1);

-- Счётчик двигают только видимые агенту поля одним сравнением до/после.
-- Предпроверка владельца, служебные времена, происхождение и нативный выбор не входят.
create function bump_schedule_visible_revision() returns trigger language plpgsql as $$
begin
  if new.name is distinct from old.name
     or new.enabled is distinct from old.enabled
     or new.cron is distinct from old.cron
     or new.timezone is distinct from old.timezone
     or new.target is distinct from old.target
     or new.prompt is distinct from old.prompt
     or new.precheck_timeout_seconds is distinct from old.precheck_timeout_seconds
     or new.catch_up_minutes is distinct from old.catch_up_minutes
     or new.overlap is distinct from old.overlap
     or new.title_template is distinct from old.title_template
     or new.go_intent is distinct from old.go_intent
     or new.go_account is distinct from old.go_account
  then
    new.visible_revision := old.visible_revision + 1;
  else
    new.visible_revision := old.visible_revision;
  end if;
  return new;
end;
$$;

create trigger bump_schedule_visible_revision
  before update on schedules
  for each row execute function bump_schedule_visible_revision();
