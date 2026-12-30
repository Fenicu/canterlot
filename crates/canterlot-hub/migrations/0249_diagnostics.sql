-- Отдельная граница доверия: перезапуск не является обрывом связи.
alter table machine_metrics
    alter column observed_at drop not null,
    add column received_at timestamptz,
    add column sample_link uuid,
    add column invalidated boolean not null default false;

-- У прежних строк нет доказательства времени приёма или текущего сеанса.
update machine_metrics set invalidated=true,
    observed_at=case when machine_time_ms<>0 then observed_at end;

-- Случайная ссылка: в истории нет ни токена, ни его отпечатка.
alter table machine_credentials add column diagnostic_authority uuid not null default gen_random_uuid();

create table diagnostic_episodes (
    machine_id uuid not null references machines(id) on delete cascade,
    connection_id uuid not null,
    journal_id uuid not null,
    restore_generation uuid not null,
    authority uuid not null,
    observer uuid not null default gen_random_uuid(),
    opened_at timestamptz not null default clock_timestamp(),
    coverage_lost_at timestamptz,
    closed_at timestamptz,
    close_reason text,
    primary key(machine_id, connection_id)
);
create index diagnostic_episodes_age on diagnostic_episodes(machine_id,(coalesce(closed_at,coverage_lost_at)) desc,connection_id);

-- Курсор не зависит от очистки истории. Для одного источника разрешён
-- только один неподтверждённый пакет, поэтому достаточно последнего исхода.
create table diagnostic_cursors (
    machine_id uuid not null references machines(id) on delete cascade,
    restore_generation uuid not null,
    journal_id uuid not null,
    seq bigint not null check(seq > 0),
    accepted boolean not null,
    lost bigint not null check(lost >= 0),
    primary key(machine_id,restore_generation,journal_id)
);

create table diagnostic_facts (
    id uuid primary key default gen_random_uuid(),
    machine_id uuid not null references machines(id) on delete cascade,
    connection_id uuid,
    restore_generation uuid,
    code text not null,
    occurrences bigint not null default 1,
    observed_at_ms bigint,
    received_at timestamptz not null default clock_timestamp(),
    late boolean not null default false
);
create index diagnostic_facts_age on diagnostic_facts(machine_id,received_at desc,id);
create index diagnostic_facts_expiry on diagnostic_facts(received_at);
create index diagnostic_episodes_expiry on diagnostic_episodes((coalesce(closed_at,coverage_lost_at)));
