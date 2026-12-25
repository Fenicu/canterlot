-- Удаление машины или отчёта не доказывает завершение её старого опроса.
create table go_legacy_drain (
  owner_id uuid not null,
  machine_id uuid not null,
  account text not null,
  untracked boolean not null,
  request_epoch uuid,
  connection_id uuid,
  request_id uuid,
  drained_epoch uuid,
  primary key (owner_id, account, machine_id)
);

insert into go_legacy_drain (owner_id, machine_id, account, untracked)
select distinct m.owner_id, m.id, coalesce(nullif(h.account, ''), 'owner'), true
from machines m join machine_harnesses h on h.machine_id = m.id
where h.provider = 'opencode';
