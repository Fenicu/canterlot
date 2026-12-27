-- Только первое наблюдение каждого вида. Старые курсоры не доказывают
-- ни получение команды, ни запуск. Удаление следует за резервом.
create table go_native_journal_facts (
    command_id uuid not null references go_native_reservations(command_id) on delete cascade,
    fact text not null check (fact in ('stored','rejected','unissued','disputed','opened','starting','running')),
    journal_id uuid not null,
    seq bigint not null check (seq > 0),
    primary key (command_id, fact),
    check (fact <> 'opened' or seq = 1),
    check (fact <> 'starting' or seq = 2),
    check (fact <> 'running' or seq > 2)
);

-- Несовпадение повтора относится к позиции исходного факта.
create unique index go_native_journal_position on go_native_journal_facts(journal_id,seq)
    where fact <> 'disputed';

create trigger go_native_journal_facts_immutable before update on go_native_journal_facts
    for each row execute function go_native_reservation_immutable();
