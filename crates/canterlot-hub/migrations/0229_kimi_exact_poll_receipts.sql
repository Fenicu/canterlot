-- Момент записи точного показания из опроса под замком строки пары.
-- История отсчётов прореживается и не может подтвердить точность проекции.
alter table provider_limits
  add column kimi_five_hour_exact_poll_written_at timestamptz,
  add column kimi_monthly_exact_poll_written_at timestamptz;
