-- Серия одинаковых отказов хода хранится рядом с очередью: её обновляет приём
-- конца хода под уже взятой очередью. Хвост `runs` для этого не годится: поздний
-- конец старого хода и приписанный ход меняют только часть полей, а удачный
-- приписанный ход должен начинать серию заново.
alter table queue_state
    add column failure_signature text,
    add column failure_count integer not null default 0,
    add column failure_run_command uuid,
    add column failure_finish_count integer not null default 0,
    add column failure_finish_ms bigint not null default 0;
