-- Отмена завершает операцию установщика, но не паузу выдачи.
-- У старых записей и запретов только в базе нет обязательства снять запрет воркера.
alter table maintenance_fences
  add column managed boolean not null default false,
  add column abort_released_at timestamptz,
  add constraint maintenance_abort_release_shape
    check (abort_released_at is null or (managed and state = 'aborted'));

alter table maintenance_fences
  add column dispatch_blocked boolean generated always as
    (state = 'held' or (managed and state = 'aborted' and abort_released_at is null)) stored;
