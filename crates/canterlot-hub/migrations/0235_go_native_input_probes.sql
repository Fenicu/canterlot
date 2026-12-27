-- Только исходная проба новой выдачи. Команду и попытку задаёт намерение.
-- Версия формата записи не означает согласования протокола сверки.
create table go_native_input_probes (
    issuance_id uuid primary key references go_native_transfer_intents(issuance_id) on delete cascade,
    request_id uuid not null unique check (
        request_id <> '00000000-0000-0000-0000-000000000000' and request_id <> issuance_id
    ),
    format_version smallint not null check (format_version > 0),
    proof_version smallint check (proof_version > 0)
);

create trigger go_native_input_probes_immutable before update on go_native_input_probes
    for each row execute function go_native_reservation_immutable();
