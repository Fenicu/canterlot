-- Название тарифа подписки, как его назвал источник: последнее по времени наблюдения на пару
-- (провайдер, учётная запись). Только название, без данных учётной записи.
create table provider_plans (
    provider text not null,
    account text not null,
    plan text not null,
    observed_at timestamptz not null,
    updated_at timestamptz not null default clock_timestamp(),
    primary key (provider, account)
);

-- Названия подписок, заданные владельцем: id реестра → имя.
alter table limit_display add column names jsonb not null default '{}';
