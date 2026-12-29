-- Отдельная граница доверия: перезапуск не является обрывом связи.
alter table machine_metrics
    alter column observed_at drop not null,
    add column received_at timestamptz,
    add column sample_link uuid,
    add column invalidated boolean not null default false;

-- У прежних строк нет доказательства времени приёма или текущего сеанса.
update machine_metrics set invalidated=true,
    observed_at=case when machine_time_ms<>0 then observed_at end;
