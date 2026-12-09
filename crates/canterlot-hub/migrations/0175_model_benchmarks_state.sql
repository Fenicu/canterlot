-- Состояние обновления справочных данных Artificial Analysis: одна строка на хаб.
-- Остаток и сброс квоты API переживают перезапуск, а последняя попытка и её ошибка
-- видны в статусе и решают, можно ли обновить вручную.
create table model_benchmarks_state (
    singleton boolean primary key default true check (singleton),
    last_attempt_at timestamptz,
    last_error text,
    rate_limit_remaining bigint,
    rate_limit_reset_at timestamptz,
    page_count integer,
    updated_at timestamptz not null default now()
);
insert into model_benchmarks_state(singleton) values(true);
