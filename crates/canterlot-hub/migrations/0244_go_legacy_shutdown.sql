-- Запрет переживает удаление машины, истечение запроса и перезапуск хаба.
-- Адрес может быть пустым только при явном отсутствии прежнего опросчика.
create table go_legacy_shutdown (
    owner_id uuid not null,
    machine_id uuid primary key,
    shutdown_id uuid not null default gen_random_uuid(),
    started_at timestamptz not null default clock_timestamp(),
    obligations jsonb not null,
    request_id uuid,
    request_incarnation uuid,
    request_account text,
    request_challenge uuid,
    request_verified boolean,
    worker_fence uuid,
    acknowledged_at timestamptz
);

alter table go_legacy_retirement
    add column shutdown_id uuid,
    add column check_incarnation uuid,
    add column check_account text,
    add column expires_at timestamptz,
    add column worker_fence uuid,
    add constraint go_owner_shutdown_scope check (shutdown_id is null or (
        poll_route is null and check_incarnation is not null and check_account is not null
        and expires_at is not null and (verified_at is null or worker_fence is not null)
    ));

-- Если потеряна текущая запись запрета, уже предъявленные владельцу
-- обязательства всё равно закрывают старый канал и блокируют переход.
create index go_legacy_owner_checks on go_legacy_retirement(machine_id)
    where shutdown_id is not null;

create view go_legacy_shutdown_scope as
    select owner_id, machine_id, obligations from go_legacy_shutdown
    union all
    select owner_id, machine_id, generations from go_legacy_retirement
        where shutdown_id is not null;

-- Замена соединения после решения требует новой квитанции уже для этого
-- решения. Предыдущая квитанция позволяла только предъявить запрос владельцу.
create function go_legacy_shutdown_check(scope_owner uuid, scope_machine uuid, instance uuid)
returns table (challenge uuid, verified boolean, expires_at timestamptz,
    check_incarnation uuid, check_account text, acknowledged boolean)
language sql stable as $$
    select r.challenge, r.verified_at is not null, r.expires_at,
           r.check_incarnation, r.check_account,
           s.acknowledged_at is not null and s.worker_fence is not null
           and s.request_challenge=r.challenge and s.request_verified=(r.verified_at is not null)
    from go_legacy_current_check(scope_owner,scope_machine,instance) r
    join go_legacy_shutdown s on s.machine_id=r.machine_id and s.owner_id=r.owner_id
        and s.shutdown_id=r.shutdown_id
    where r.poll_route is null and (r.verified_at is null or r.worker_fence=s.worker_fence)
      and r.generations ?& array(select jsonb_object_keys(s.obligations))
$$;
