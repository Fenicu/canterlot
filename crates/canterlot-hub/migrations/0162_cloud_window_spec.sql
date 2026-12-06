-- Несущая, ранг и метки облака, с которыми создано окно. Расстановка ждёт идущее окно и
-- после перезапуска хаба, когда снимок цены ещё не обновлён: профиль окна не должен зависеть
-- от свежести цены. У окон, созданных до этой миграции, значений нет.
alter table cloud_windows
    add column cloud_carrier uuid,
    add column cloud_rank integer,
    add column cloud_labels text[];
