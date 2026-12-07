-- Область памяти расписания и происхождение агентской карточки.
--
-- `memory_domain` сужает чтение расписаний агентом тем же правилом, что и разговоры: две
-- неизвестные области не равны. Старые строки остаются с NULL и агенту не видны.
-- `agent_origin` и поля рядом запоминают сессию, которая предложила расписание, и её режим:
-- при каждом запуске хаб сверяет с ними выбранный маршрут и удалённый допуск машины.
alter table schedules
  add column memory_domain text check (memory_domain in ('work', 'personal')),
  add column agent_origin boolean not null default false,
  add column agent_origin_harness text,
  add column agent_origin_mode text,
  add column agent_origin_machine_id uuid;
