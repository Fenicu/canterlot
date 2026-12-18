-- Эпохи отзыва постоянных прав пары Go и привязка ожидающих карточек к
-- эпохам: повторное включение Авто или делегатов не оживляет старые
-- неисполненные назначения и карточки. Существующие строки получают 0.
alter table go_account_permissions
  add column auto_epoch bigint not null default 0 check (auto_epoch >= 0),
  add column delegate_epoch bigint not null default 0 check (delegate_epoch >= 0);

alter table go_command_policies
  add column auto_epoch bigint not null default 0 check (auto_epoch >= 0),
  add column delegate_epoch bigint not null default 0 check (delegate_epoch >= 0);

create table go_request_permission_pins (
  request_id uuid primary key references requests(id) on delete cascade,
  owner_id uuid not null references owners(id) on delete cascade,
  account text check (account is null or account ~ '^[a-z0-9-]{1,40}$'),
  auto_epoch bigint check (auto_epoch is null or auto_epoch >= 0),
  delegate_epoch bigint check (delegate_epoch is null or delegate_epoch >= 0),
  created_at timestamptz not null default clock_timestamp()
);
create index go_request_permission_pins_owner on go_request_permission_pins (owner_id);
