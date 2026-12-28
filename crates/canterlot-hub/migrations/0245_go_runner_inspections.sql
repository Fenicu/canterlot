-- Решение владельца о раннере хранится независимо от квитанций воркеров.
-- Облачный раннер может вернуться с новым журналом и пустым диском.
create table go_runner_inspections (
    sequence bigint generated always as identity primary key,
    challenge uuid not null unique default gen_random_uuid(),
    owner_id uuid not null,
    machine_id uuid not null,
    shutdown_id uuid not null,
    fence uuid not null,
    installation_id uuid not null,
    restore_generation uuid not null,
    database_oid oid not null,
    postmaster_start timestamptz not null default pg_postmaster_start_time(),
    scope jsonb not null,
    obligations jsonb not null,
    expires_at timestamptz not null default clock_timestamp() + interval '15 minutes',
    verified_at timestamptz
);
create index go_runner_inspections_machine on go_runner_inspections(machine_id,sequence desc);
create index go_runner_opencode_history on limit_snapshots(machine_id) where provider='opencode';

create or replace view go_legacy_shutdown_scope as
    select owner_id, machine_id, obligations from go_legacy_shutdown
    union all
    select owner_id, machine_id, generations from go_legacy_retirement where shutdown_id is not null
    union all
    select owner_id, machine_id, obligations from go_runner_inspections;

-- Только общий адрес из 0216. Явное назначение, отчёт или расход
-- требуют обычной проверки машины с живой квитанцией.
create view go_managed_runner_scope as
    select m.owner_id, m.id as machine_id,
           jsonb_build_array(m.parent_machine_id,m.root_dir,b.cloud_machine_id is not distinct from m.id,
                             d.exposure_generation) as scope,
           b.cloud_machine_id is not distinct from m.id as cloud,
           b.cloud_machine_id is distinct from m.id or not exists (
               select from cloud_windows where state not in ('ended','failed','gone')
           ) as inspectable
    from machines m
    join machines p on p.id=m.parent_machine_id and p.owner_id=m.owner_id and p.role='worker' and p.is_carrier
    join go_legacy_drain d on d.machine_id=m.id and d.owner_id=m.owner_id and d.account=''
       and d.exposed and d.historical and d.untracked
    cross join cloud_budget b
    where m.role='runner' and not m.is_carrier
      and not exists(select from machine_harnesses where machine_id=m.id)
      and not exists(select from go_account_revisions where machine_id=m.id)
      and not exists(select from go_launch_declarations where machine_id=m.id)
      and not exists(select from go_profile_sources where machine_id=m.id)
      and not exists(select from quota_pair_legacy_scopes where machine_id=m.id and provider='opencode')
      and not exists(select from limit_snapshots where machine_id=m.id and provider='opencode')
      and not exists(select from go_legacy_drain where machine_id=m.id and account<>'' and exposed);

create view go_current_runner_inspection as
    select r.* from go_managed_runner_scope m
    join lateral (select * from go_runner_inspections where machine_id=m.machine_id
                  order by sequence desc limit 1) r on r.scope=m.scope and r.owner_id=m.owner_id
    join go_legacy_shutdown s on s.machine_id=r.machine_id and s.owner_id=r.owner_id
        and s.shutdown_id=r.shutdown_id and s.obligations=r.obligations
    join installation i on i.owner_id=r.owner_id and i.installation_id=r.installation_id
        and i.restore_generation=r.restore_generation
    join go_legacy_admission_closed f on f.owner_id=r.owner_id and f.fence=r.fence
    where r.database_oid=(select oid from pg_database where datname=current_database())
      and r.postmaster_start=pg_postmaster_start_time()
      and r.obligations=go_legacy_exposure_generations(r.owner_id,r.machine_id);
