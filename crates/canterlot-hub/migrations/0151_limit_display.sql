-- Показ лимитов в PWA на владельца: вид, порядок, скрытые подписки и пометки. Строки нет —
-- умолчания хаба. Отдельно от limit_settings: сброс порогов удаляет их строку.
create table limit_display (
  owner_id uuid primary key references owners(id),
  view text not null check (view in ('icons', 'line', 'cards', 'hidden')),
  order_ids text[] not null,
  hidden text[] not null,
  payment_enabled boolean not null,
  payment_days smallint not null check (payment_days between 1 and 31),
  login_enabled boolean not null,
  login_days smallint not null check (login_days between 1 and 30),
  credits_enabled boolean not null,
  updated_at timestamptz not null default clock_timestamp()
);
