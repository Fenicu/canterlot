-- Согласие владельца на подсказки следующего сообщения для новых CLI (Pi, Codex, OpenCode).
-- Строки нет — выключено, ревизия 0. Ревизия только растёт; выключение строку не удаляет.
-- Включение требует подтверждения действующей версии предупреждения (1); выключение — нет.
create table suggestion_consent (
  owner_id uuid not null references owners(id),
  harness text not null,
  enabled boolean not null,
  revision bigint not null,
  notice_version integer,
  updated_at timestamptz not null default clock_timestamp(),
  primary key (owner_id, harness),
  constraint suggestion_consent_harness check (harness in ('pi', 'codex', 'opencode')),
  constraint suggestion_consent_revision check (revision > 0),
  constraint suggestion_consent_notice check (notice_version is null or notice_version = 1),
  constraint suggestion_consent_enable_notice check
    (not enabled or (notice_version is not null and notice_version = 1))
);
