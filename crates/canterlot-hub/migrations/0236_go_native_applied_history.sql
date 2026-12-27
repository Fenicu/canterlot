-- Начало и конец проверенного непрерывного отрезка. Предшествующее
-- содержимое курсора после обновления не считается проверенным.
alter table journal_cursors
    add column native_screen_floor bigint,
    add column native_screen_head bigint,
    add constraint journal_cursors_native_screen_range check (
        (native_screen_floor is null and native_screen_head is null)
        or (native_screen_floor is not null and native_screen_head is not null
            and native_screen_floor > 0 and native_screen_floor <= native_screen_head
            and native_screen_head <= committed_seq)
    );

-- Свидетельство принадлежит резерву ввода либо якорю исполнения Start.
-- Спор хранится отдельно от исходного прохождения позиции.
create table go_native_screened_records (
    command_id uuid not null references go_native_reservations(command_id) on delete cascade,
    journal_id uuid not null,
    seq bigint not null check (seq > 0),
    class text not null check (class in (
        'stored', 'rejected', 'deferred', 'transmission', 'accepted', 'unconfirmed',
        'input_rejected', 'cancel', 'withdraw', 'finished', 'named_limit', 'status',
        'opened', 'state', 'closed', 'control_receipt', 'unknown'
    )),
    outcome text not null check (outcome in ('applied', 'ignored', 'noop', 'contained', 'disputed')),
    dispute boolean generated always as (outcome = 'disputed') stored,
    equality_tag bytea check (equality_tag is null or
        (class in ('stored', 'opened', 'state') and not dispute and octet_length(equality_tag) = 32)),
    primary key (command_id, journal_id, seq, dispute)
);

create index go_native_screened_position
    on go_native_screened_records(journal_id, seq) where not dispute;

create trigger go_native_screened_records_immutable before update on go_native_screened_records
    for each row execute function go_native_reservation_immutable();
