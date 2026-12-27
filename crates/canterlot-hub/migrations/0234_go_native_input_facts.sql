-- Только первое наблюдение каждого вида нативного ввода Go. Строка хранит
-- точную личность журнала и позицию, не содержит текста, причины или данных
-- актора. Удаление следует за неизменяемым резервом.
create table go_native_input_facts (
    command_id uuid not null references go_native_reservations(command_id) on delete cascade,
    fact text not null check (fact in (
        'transmission', 'accepted', 'adapter_rejected', 'unconfirmed',
        'finished', 'withdrawn', 'cancel_won', 'cancel_lost', 'withdraw_refused'
    )),
    journal_id uuid not null,
    seq bigint not null check (seq > 0),
    primary key (command_id, fact)
);

create unique index go_native_input_fact_position
    on go_native_input_facts(journal_id, seq);

create trigger go_native_input_facts_immutable before update on go_native_input_facts
    for each row execute function go_native_reservation_immutable();
