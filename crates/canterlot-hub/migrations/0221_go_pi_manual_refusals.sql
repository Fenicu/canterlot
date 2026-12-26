-- Свидетельство ставится только на новый эпизод отказа именованного платного
-- хода Pi без срока. Старые эпизоды без срока не получают нового допуска.
-- Привязка живёт с эпизодом, независимо от удаления чата, команды или машины.
create table go_pi_manual_refusals (
  episode_id uuid primary key references quota_episodes(id) on delete cascade,
  activation_epoch uuid not null,
  confirmation_id uuid not null,
  restore_generation uuid not null,
  machine_id uuid not null,
  profile_id uuid not null,
  binding_revision uuid not null,
  account_revision bigint not null check (account_revision > 0),
  attempt_floor bigint not null check (attempt_floor >= 0)
);
