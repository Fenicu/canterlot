-- Явная сверка после намерения передачи: терминальный исход хранится в строке
-- запрета отдельно от отмены до передачи, а очередь открывается только после
-- подтверждённой сверки и снятия точных запретов воркеров.
-- Имена двух заменяемых проверок из 0250 фиксированы в PostgreSQL 18:
-- maintenance_fences_state_check и maintenance_fences_check2. Остальные
-- ограничения и уникальный индекс не пересоздаются.
alter table maintenance_fences
  add column terminal_outcome text,
  add column reconciled_at timestamptz;

alter table maintenance_fences
  drop constraint maintenance_fences_state_check,
  drop constraint maintenance_fences_check2;

alter table maintenance_fences
  add constraint maintenance_fences_state_check
    check (state in ('held', 'aborted', 'reconciled')),
  add constraint maintenance_fences_reconciled_shape check (
    (state = 'reconciled'
      and handoff = 'unknown'
      and terminal_outcome is not null
      and terminal_outcome in ('updated', 'rolled_back')
      and reconciled_at is not null)
    or (state = 'held'
      and terminal_outcome is null
      and reconciled_at is null)
    or (state = 'aborted'
      and handoff = 'none'
      and terminal_outcome is null
      and reconciled_at is null)
  );
