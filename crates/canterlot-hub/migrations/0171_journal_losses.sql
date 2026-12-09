-- Точка обрезки журнала, о которой сообщил воркер (`Hello.truncated`): записи выше неё
-- он потерял. Хаб различает по ней потерянный номер, выданный заново, и обычный повтор
-- уже закоммиченной записи после потерянного ACK: расхождением считается только номер
-- выше точки и не выше курсора хаба на момент отчёта. `machine_id` не даёт чужой машине
-- завести строку для чужого журнала; строки снимаются со сбросом локального состояния.
create table journal_losses (
    journal_id uuid primary key,
    machine_id uuid not null,
    last_intact_seq bigint not null check (last_intact_seq >= 0),
    committed_seq bigint not null check (committed_seq >= 0),
    reported_at timestamptz not null default clock_timestamp()
);

create index journal_losses_machine on journal_losses (machine_id);
