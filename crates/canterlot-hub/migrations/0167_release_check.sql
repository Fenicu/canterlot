-- Последний известный выпуск canterlot: одна строка на установку.
--
-- `checked_at` — время последней попытки проверки (не только удачной): по нему хаб решает,
-- проверять ли выпуски при старте, а PWA показывает давность. `version`, `tag`,
-- `published_at` и `notes` остаются от последнего выпуска, который стоит показать: сбой
-- сети или ответ 403/429 их не стирает. `last_error` — код последней неудачи, `null` после
-- удачной проверки. `etag` — условный запрос к GitHub, чтобы не тратить лимит API.
create table release_check (
    id smallint primary key default 1 check (id = 1),
    version text,
    tag text,
    published_at timestamptz,
    notes text,
    checked_at timestamptz not null,
    etag text,
    last_error text,
    check (
        (version is null and tag is null and published_at is null and notes is null)
        or (version is not null and tag is not null and published_at is not null and notes is not null)
    )
);
