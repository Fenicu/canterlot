-- Точка обрезки журнала, о которой сообщил воркер (`Hello.truncated`): записи выше неё
-- он потерял. Хаб различает по ней потерянный номер, выданный заново, и обычный повтор
-- уже закоммиченной записи после потерянного ACK: только первый считается расхождением.
create table journal_losses (
    journal_id uuid primary key,
    last_intact_seq bigint not null check (last_intact_seq >= 0),
    reported_at timestamptz not null default clock_timestamp()
);
