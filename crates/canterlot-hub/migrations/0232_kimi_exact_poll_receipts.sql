-- Момент записи точного показания из опроса под замком строки пары.
-- История отсчётов прореживается и не может подтвердить точность проекции.
alter table provider_limits
  add column kimi_five_hour_exact_poll_written_at timestamptz,
  add column kimi_monthly_exact_poll_written_at timestamptz;

-- Переписанное окно может перестать быть исчерпанным. Отмечаем изменение
-- приоритета под тем же замком, чтобы старый отказ не получил другой срок.
alter table provider_limits add column kimi_exhaustion_selection_changed_at timestamptz;
