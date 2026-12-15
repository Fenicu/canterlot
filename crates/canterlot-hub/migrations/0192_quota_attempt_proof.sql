-- Непрерывный префикс попыток, доказанно не переданных воркеру локальной
-- блокировкой до захвата или снятием доказанно несостоявшейся отправки.
-- Не заполняется задним числом: старые строки остаются без доказательства.
alter table commands add column proven_unsent_through integer not null default 0;
alter table commands add constraint commands_proven_unsent_through_valid
  check (proven_unsent_through >= 0 and proven_unsent_through <= dispatch_attempt);
