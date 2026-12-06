-- Снимок облачного профиля для расстановки задач. Расстановка работает только по базе и не
-- ходит к провайдеру за ценой, поэтому служба облачных окон на каждом проходе кладёт сюда то,
-- что нужно, чтобы решить, запустится ли окно для ожидающей задачи: ранг и метки места,
-- последнюю цену часа и сроки доработки и сноса для резерва. Снимок старше трёх минут не
-- считается: служба остановилась, облако не настроено или провайдер не отвечает.
alter table cloud_budget
    add column quote_carrier uuid,
    add column quote_rank integer,
    add column quote_labels text[],
    add column quote_hourly_kopecks bigint,
    add column quote_drain_minutes bigint,
    add column quote_teardown_minutes bigint,
    add column quote_at timestamptz;
