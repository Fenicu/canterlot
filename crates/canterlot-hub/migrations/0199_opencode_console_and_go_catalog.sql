-- Отдельный статус Console API в ленте OpenCode: не смешивается с уровнем поколения Go.
alter table provider_status
  add column console jsonb,
  add column announced_console jsonb;

-- Что хаб уже знает о принятом каталоге OpenCode машины: был ли в нём Go и пропал ли
-- сейчас. Строка живёт независимо от отчётов без OpenCode и пустых списков загрузки.
create table machine_catalog_state (
  machine_id uuid primary key references machines(id) on delete cascade,
  opencode_go_seen boolean not null default false,
  opencode_go_missing boolean not null default false,
  opencode_go_missing_since timestamptz,
  updated_at timestamptz not null default clock_timestamp()
);
