-- Исчерпанный бесплатный лимит провайдера моделей на машине (бесплатный лимит OpenCode). Он общий для
-- всех бесплатных моделей входа OpenCode этой машины, поэтому ключ: машина, харнесс и
-- провайдер моделей (часть id до `/`). `model` — та, что упёрлась в лимит, для подписи.
-- Строка живёт до `resets_at`; маршрутизация пропускает бесплатных кандидатов, пока она
-- не истекла.
create table free_tier_exhaustions (
    machine_id uuid not null references machines(id) on delete cascade,
    harness text not null,
    provider text not null,
    model text not null,
    resets_at timestamptz not null,
    observed_at timestamptz not null,
    primary key (machine_id, harness, provider)
);
