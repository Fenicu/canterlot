-- Владельческий чат именованного профиля Go помнит выбранное намерение
-- (explicit/auto) и после создания без старта, до первой команды. Старые
-- привязки остаются с пустым значением и читают намерение из политики команд.
alter table go_chat_bindings
  add column intent text
  check (intent is null or intent in ('explicit', 'auto'));
