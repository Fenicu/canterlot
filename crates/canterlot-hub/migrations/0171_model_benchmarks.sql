-- Справочные данные Artificial Analysis: одна строка на слаг модели и время
-- снимка. Снимок заменяется целиком после удачного запроса; сбой оставляет прежний.
create table model_benchmarks (
    slug text primary key,
    name text not null,
    intelligence_index double precision,
    output_tokens_per_second double precision,
    time_to_first_token_seconds double precision,
    price_input_per_1m double precision,
    price_output_per_1m double precision,
    fetched_at timestamptz not null
);
