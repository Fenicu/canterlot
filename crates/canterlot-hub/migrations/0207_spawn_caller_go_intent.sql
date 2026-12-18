-- Неизменяемое намерение вызывающего в session_spawn для точного повтора вызова.
-- SQL NULL — прежняя строка, где исходное поле не сохранялось; jsonb null —
-- новый запуск без go_intent. Закреплённая пара и её разрешённое намерение
-- остаются в go-таблицах и здесь не дублируются.
alter table conversations
  add column spawn_caller_go_intent jsonb;
