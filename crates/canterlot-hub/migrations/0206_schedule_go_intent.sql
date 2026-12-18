-- Намерение именованного OpenCode Go у расписания. Пустое значение — прежний
-- путь расписания, а не Авто; старые строки не переписываются. Явное значение
-- хранит только публичное имя аккаунта, без профиля, ревизий и секретов.
alter table schedules
  add column go_intent text,
  add column go_account text,
  add constraint schedules_go_intent_shape check (
    (go_intent is null and go_account is null)
    or (go_intent is not null and go_account is not null
        and go_intent = 'explicit' and go_account ~ '^[a-z0-9-]{1,40}$')
    or (go_intent is not null and go_account is null and go_intent = 'auto')
  );
