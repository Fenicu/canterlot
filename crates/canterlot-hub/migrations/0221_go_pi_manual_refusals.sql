-- Свидетельство отказа без срока хранится отдельно от эпизода и чата.
-- Смена окна не теряет границу начатых опросов, а осмысленно снятый запрет
-- не привязывает пару к прежней ревизии того же профиля.
create table go_pi_manual_refusals (
  id uuid primary key default gen_random_uuid(),
  owner_id uuid not null references owners(id) on delete cascade,
  account text not null check (account ~ '^[a-z0-9-]{1,40}$'),
  window_kind text not null check (window_kind in ('five_hour', 'weekly', 'monthly')),
  activation_epoch uuid not null,
  confirmation_id uuid not null,
  restore_generation uuid not null,
  machine_id uuid not null,
  profile_id uuid not null,
  refused_at timestamptz not null,
  attempt_floor bigint not null check (attempt_floor >= 0),
  manual_episode_id uuid references quota_episodes(id) on delete set null,
  unique (owner_id, account, window_kind, activation_epoch, confirmation_id,
          restore_generation, machine_id, profile_id)
);

-- Пауза конкретного разговора переживает смену физической метки Pi и
-- завершение проверки пары. Continue снимает её под замком очереди.
create table go_pi_manual_pauses (
  conversation_id uuid not null references conversations(id) on delete cascade,
  account text not null check (account ~ '^[a-z0-9-]{1,40}$'),
  window_kind text not null check (window_kind in ('five_hour', 'weekly', 'monthly')),
  model text not null,
  primary key (conversation_id, account, window_kind, model)
);
