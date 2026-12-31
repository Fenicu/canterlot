-- Явная сверка после намерения передачи: терминальный исход хранится в строке
-- запрета отдельно от отмены до передачи, а очередь открывается только после
-- подтверждённой сверки и снятия точных запретов воркеров.
alter table maintenance_fences
  add column terminal_outcome text,
  add column reconciled_at timestamptz;

do $$
declare c record;
begin
  for c in
    select conname
      from pg_constraint
     where conrelid = 'maintenance_fences'::regclass and contype = 'c'
  loop
    execute format('alter table maintenance_fences drop constraint %I', c.conname);
  end loop;
end $$;

alter table maintenance_fences
  add constraint maintenance_fences_round_check check (round > 0),
  add constraint maintenance_fences_state_check
    check (state in ('held', 'aborted', 'reconciled')),
  add constraint maintenance_fences_handoff_check
    check (handoff in ('none', 'unknown')),
  add constraint maintenance_fences_aborted_shape
    check ((state = 'aborted') = (aborted_at is not null)),
  add constraint maintenance_fences_unknown_shape
    check ((handoff = 'unknown') = (handoff_unknown_at is not null)),
  add constraint maintenance_fences_terminal_shape check (
    (state = 'reconciled'
      and terminal_outcome in ('updated', 'rolled_back')
      and reconciled_at is not null)
    or (state <> 'reconciled'
      and terminal_outcome is null
      and reconciled_at is null)
  ),
  add constraint maintenance_fences_handoff_state
    check (state in ('held', 'reconciled') or handoff = 'none');
