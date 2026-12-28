-- Запрос остановки сам не создаёт право запуска старого опроса.
alter table go_legacy_drain
  add column exposed boolean not null default true,
  add column request_incarnation uuid,
  add column request_retirement uuid,
  add column drained_incarnation uuid,
  add column drained_retirement uuid;

-- Наблюдения хранятся отдельно от обязательств, включая неизвестный адрес.
create table go_legacy_retirement (
  sequence bigint generated always as identity primary key,
  challenge uuid not null unique,
  owner_id uuid not null,
  machine_id uuid not null,
  installation_id uuid not null,
  restore_generation uuid not null,
  hub_instance uuid not null,
  database_oid oid not null,
  postmaster_start timestamptz not null,
  journal_id uuid,
  generations jsonb not null,
  verifier_evidence_id uuid,
  verified_at timestamptz,
  check ((verified_at is null) = (verifier_evidence_id is null))
);

create index go_legacy_retirement_scope
  on go_legacy_retirement(owner_id, machine_id, hub_instance, sequence desc);

create function go_legacy_exposure_generations(scope_owner uuid, scope_machine uuid)
returns jsonb language sql stable as $$
  select coalesce(jsonb_object_agg(d.account, d.exposure_generation), '{}'::jsonb)
  from go_legacy_drain d
  where d.owner_id=scope_owner and d.machine_id=scope_machine and d.exposed
$$;

-- Один и тот же снимок сверяется при приёме и при каждом использовании.
create function go_legacy_current_check(scope_owner uuid, scope_machine uuid, instance uuid)
returns setof go_legacy_retirement language sql stable as $$
  select r.* from (
    select * from go_legacy_retirement
    where owner_id=scope_owner and machine_id=scope_machine and hub_instance=instance
    order by sequence desc limit 1
  ) r
  join machines m on m.id=r.machine_id and m.owner_id=r.owner_id
  join installation i on i.owner_id=r.owner_id
  join go_legacy_admission_closed c on c.owner_id=r.owner_id
  where r.installation_id=i.installation_id and r.restore_generation=i.restore_generation
    and r.database_oid=(select oid from pg_database where datname=current_database())
    and r.postmaster_start=pg_postmaster_start_time()
    and r.journal_id is not distinct from m.cj_journal_id
    and r.generations=go_legacy_exposure_generations(r.owner_id, r.machine_id)
$$;

create function go_legacy_current_retirement(scope_owner uuid, scope_machine uuid, instance uuid)
returns uuid language sql stable as $$
  select challenge from go_legacy_current_check(scope_owner, scope_machine, instance)
  where verified_at is not null
$$;
