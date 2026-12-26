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

-- Пустой адрес означает, что старый воркер мог выбрать любую пару владельца.
insert into go_legacy_drain (owner_id, machine_id, account, untracked)
select owner_id, id, '', true
from machines m
where cj_journal_id is not null
  and not exists (select 1 from machine_harnesses h where h.machine_id = m.id);

-- Начатый именованный опрос закрывает допуск соединений, которые могут
-- самостоятельно начать старый опрос с ещё неизвестным адресом.
create table go_legacy_admission_closed (owner_id uuid primary key);

insert into go_legacy_admission_closed (owner_id)
select distinct p.owner_id
from go_usage_poll_state p
where p.attempt_poll_kind = 'named'
   or (p.latest_attempt > 0 and exists (
     select 1 from quota_pair_lifecycle l
      where l.owner_id = p.owner_id and l.provider = p.provider
        and l.account = p.account and l.mode = 'named'
   ));
