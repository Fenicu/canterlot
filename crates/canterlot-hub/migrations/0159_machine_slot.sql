-- Назначенное место машины в установке. `aio-worker` — воркер compose-установки:
-- `canterlot-hub bootstrap` находит по нему уже заведённую машину и не заводит вторую.
alter table machines add column slot text unique;
