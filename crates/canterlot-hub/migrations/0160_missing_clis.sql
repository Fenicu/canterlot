-- CLI, обещанные образом контейнера и не установленные: `[{id, title, error}]` из последнего
-- отчёта машины. Отдельно от `machine_harnesses`, чтобы ни запуск, ни маршрутизация их не видели.
alter table machines add column missing_harnesses jsonb not null default '[]'::jsonb;
