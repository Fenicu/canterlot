-- Жизненный цикл квоты OpenCode Go: область учётной записи у бесплатных
-- запретов, режим источника пары, подтверждённое переключение старого входа и
-- устойчивые назначения ходов для ещё не отражённого расхода.

-- Бесплатный запрет теперь принадлежит учётной записи. Старые строки остаются
-- в отдельной legacy-области `account = ''`: она не назначается `owner` и
-- читается/пишется только прежним путём.
alter table free_tier_exhaustions
  add column account text not null default '';
alter table free_tier_exhaustions
  drop constraint free_tier_exhaustions_pkey;
alter table free_tier_exhaustions
  add constraint free_tier_exhaustions_pkey
  primary key (machine_id, harness, provider, account);
alter table free_tier_exhaustions
  add constraint free_tier_exhaustions_account_valid
  check (account = '' or account ~ '^[a-z0-9-]{1,40}$');

-- Режим источника пары (владелец, подписка, учётная запись). Отсутствие строки —
-- прежний канал. Именованный режим включает только явное подтверждение владельца
-- после первого успешного прямого опроса; здесь нет привязок попыток 0202.
create table quota_pair_lifecycle (
  owner_id uuid not null references owners(id) on delete cascade,
  provider text not null check (provider = 'opencode'),
  account text not null check (account ~ '^[a-z0-9-]{1,40}$'),
  mode text not null check (mode in ('legacy', 'named')),
  origin text not null default 'converted' check (origin in ('converted', 'fresh')),
  converted_at timestamptz,
  confirmation_id uuid,
  polling_machine_id uuid,
  updated_at timestamptz not null default clock_timestamp(),
  primary key (owner_id, provider, account),
  check ((mode = 'named') = (converted_at is not null)),
  check ((mode = 'named') = (confirmation_id is not null))
);

-- Какие старые области (машина, харнесс) подтверждённо переведены в именованную
-- пару. Одна старая область принадлежит не больше чем одной паре: иначе
-- перенос бесплатного запрета был бы догадкой, и путь остаётся закрытым до
-- выяснения или истечения запрета.
create table quota_pair_legacy_scopes (
  owner_id uuid not null references owners(id) on delete cascade,
  provider text not null check (provider = 'opencode'),
  account text not null check (account ~ '^[a-z0-9-]{1,40}$'),
  machine_id uuid not null,
  harness text not null check (harness ~ '^[a-z0-9_-]{1,40}$'),
  created_at timestamptz not null default clock_timestamp(),
  primary key (owner_id, provider, account, machine_id, harness),
  unique (owner_id, provider, machine_id, harness),
  foreign key (owner_id, provider, account)
    references quota_pair_lifecycle (owner_id, provider, account) on delete cascade
);

-- Назначение хода именованной паре. Устойчивый идентификатор — идентификатор
-- команды хода, без нового dispatch_id и без параллельного журнала доставки.
-- Пара и тарификация неизменяемы с момента назначения; состояние ведёт ровно
-- один переход за подтверждённый исход. Строки legacy-трафика не создаются.
create table quota_turn_assignments (
  turn_id uuid primary key references commands(id) on delete cascade,
  owner_id uuid not null references owners(id) on delete cascade,
  conversation_id uuid not null references conversations(id) on delete cascade,
  harness text not null check (harness ~ '^[a-z0-9_-]{1,40}$'),
  subscription text not null check (subscription = 'opencode'),
  account text not null check (account ~ '^[a-z0-9-]{1,40}$'),
  billing text not null check (billing in ('paid', 'free')),
  state text not null
    check (state in ('assigned', 'active', 'uncertain', 'completed', 'cancelled')),
  completion_seq bigint check (completion_seq is null or completion_seq > 0),
  registered_at timestamptz not null default clock_timestamp(),
  transmission_started_at timestamptz,
  completed_at timestamptz,
  cancelled_at timestamptz,
  updated_at timestamptz not null default clock_timestamp(),
  check ((state = 'completed') = (completed_at is not null)),
  check ((state = 'cancelled') = (cancelled_at is not null)),
  check (state in ('assigned', 'cancelled') or transmission_started_at is not null),
  check (state <> 'completed' or billing = 'free' or completion_seq is not null),
  check (state <> 'cancelled' or completion_seq is null)
);

create unique index quota_turn_assignments_completion
  on quota_turn_assignments (owner_id, subscription, account, completion_seq)
  where completion_seq is not null;
create index quota_turn_assignments_pair
  on quota_turn_assignments (owner_id, subscription, account, state);
create index quota_turn_assignments_conversation
  on quota_turn_assignments (conversation_id);

-- Последний реальный отказ окна: без него нельзя доказать, что прямой опрос
-- снятия удержания был инициирован после отказа. Null у старых эпизодов значит,
-- что граница отказа неизвестна и автоматическое пробуждение не доказывается.
alter table quota_episodes add column last_refusal_at timestamptz;
