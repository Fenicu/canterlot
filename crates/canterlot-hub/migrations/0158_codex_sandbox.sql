-- Почему песочница харнесса не работает на машине (сейчас только Codex): пусто — работает,
-- и так же у воркера, который поле не шлёт. Хаб по нему отказывает в `read_only` и боковом чате.
alter table machine_harnesses add column sandbox_unavailable text not null default '';
