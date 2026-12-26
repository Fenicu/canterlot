-- Удаление машины или отчёта не доказывает завершение её старого опроса.
create table go_legacy_drain (
  owner_id uuid not null,
  machine_id uuid not null,
  account text not null,
  untracked boolean not null,
  historical boolean not null default false,
  exposure_generation uuid not null default gen_random_uuid(),
  request_epoch uuid,
  connection_id uuid,
  request_id uuid,
  drained_epoch uuid,
  primary key (owner_id, account, machine_id)
);

-- Сохраняем известные прежние адреса, в том числе области переведённых пар.
insert into go_legacy_drain (owner_id, machine_id, account, untracked, historical)
select owner_id, machine_id, account, true, true
from (
  select m.owner_id, m.id as machine_id, coalesce(nullif(h.account, ''), 'owner') as account
  from machines m join machine_harnesses h on h.machine_id = m.id
  where h.provider = 'opencode'
  union
  select owner_id, machine_id, account from quota_pair_legacy_scopes
  where provider = 'opencode'
) as known;

-- Последний отчёт не перечисляет прежние адреса. У ранее принятой машины
-- мог остаться опрос любого адреса, даже если OpenCode уже убран из отчёта.
insert into go_legacy_drain (owner_id, machine_id, account, untracked, historical)
select owner_id, machine_id, '', true, true
from (
  select owner_id, id as machine_id from machines
  where not pending_enrollment or cj_journal_id is not null or reported_at is not null
  union
  select owner_id, machine_id from quota_pair_legacy_scopes
  where provider = 'opencode'
) as previously_admitted;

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
