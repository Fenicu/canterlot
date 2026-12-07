-- Настройка «Модели OpenCode» машины из приложения. Нет строки — действуют `[opencode]` в
-- worker.toml (и переменные compose). Хранится один jsonb: форму проверяет хаб, а
-- применяет воркер, которому хаб присылает её по потоку управления.
create table machine_opencode_catalog (
    machine_id uuid primary key references machines(id) on delete cascade,
    setting jsonb not null,
    updated_at timestamptz not null default clock_timestamp()
);
