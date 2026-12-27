-- Результат исходной сверки. Границы ответа и проверенные головы различны.
-- Старые намерения не получают результат при обновлении схемы.
create table go_native_input_observations (
    issuance_id uuid primary key references go_native_input_probes(issuance_id) on delete cascade,
    observation_id uuid not null unique check (
        observation_id <> '00000000-0000-0000-0000-000000000000' and observation_id <> issuance_id
    ),
    receipt text not null check (receipt in ('absent', 'pending', 'exact_handoff')),
    cj_through bigint not null check (cj_through > 0),
    sj_through bigint check (sj_through > 0),
    frame_observed boolean,
    cj_head bigint not null check (cj_head >= cj_through),
    sj_head bigint not null check (sj_head > 0 and sj_head >= sj_through),
    stored_seq bigint check (stored_seq > 0 and stored_seq <= cj_through),
    check ((receipt = 'absent') = (stored_seq is null)),
    check ((receipt = 'exact_handoff') = (sj_through is not null)),
    check ((sj_through is null) = (frame_observed is null))
);

create trigger go_native_input_observations_immutable before update on go_native_input_observations
    for each row execute function go_native_reservation_immutable();
