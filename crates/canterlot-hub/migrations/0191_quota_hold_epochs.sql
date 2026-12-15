-- Эпохи ожиданий квоты: номер поколения разговора и отдельного удержания.
-- Общий эпизод окна остаётся принадлежностью пары, а разрешение владельца,
-- намерение продолжить и задание пробуждения привязаны к разговору и причине.

create table quota_conversation_state (
  conversation_id uuid primary key references conversations(id) on delete cascade,
  owner_id uuid not null references owners(id) on delete cascade,
  hold_generation bigint not null default 0 check (hold_generation >= 0),
  effective_key text not null default '',
  updated_at timestamptz not null default clock_timestamp()
);
create index quota_conversation_state_owner on quota_conversation_state (owner_id);

-- Поколение конкретной причины ожидания разговора (ключ удержания): растёт при
-- новом удержании, входе/выходе из резерва, смене порога и замене причины.
create table quota_hold_epochs (
  owner_id uuid not null references owners(id) on delete cascade,
  conversation_id uuid not null references conversations(id) on delete cascade,
  reason_key text not null check (char_length(reason_key) between 1 and 200),
  generation bigint not null default 0 check (generation >= 0),
  updated_at timestamptz not null default clock_timestamp(),
  primary key (conversation_id, reason_key)
);

-- Доказательство задания пробуждения: какое поколение разговора и причины оно
-- обслуживает. Старые задания без строки сохраняют прежний ограниченный путь.
create table quota_wake_epochs (
  job_id uuid primary key references scheduled_jobs(id) on delete cascade,
  owner_id uuid not null references owners(id) on delete cascade,
  conversation_id uuid not null references conversations(id) on delete cascade,
  reason_key text not null check (char_length(reason_key) between 1 and 200),
  conversation_generation bigint not null default 0 check (conversation_generation >= 0),
  hold_generation bigint not null default 0 check (hold_generation >= 0),
  created_at timestamptz not null default clock_timestamp()
);
create index quota_wake_epochs_conversation on quota_wake_epochs (conversation_id);

alter table quota_reserve_grants
  add column conversation_generation bigint not null default 0
    check (conversation_generation >= 0),
  add column hold_generation bigint not null default 0
    check (hold_generation >= 0);

-- Конкурентное новое удержание может создавать новое пробуждение, пока прежнее
-- задание ещё захвачено планировщиком: уникальность ожидающего задания по ключу
-- удержания заменяется обычным индексом, а устаревшее задание гасится по эпохе.
drop index if exists scheduled_jobs_wake_once;
create index scheduled_jobs_wake_pending
  on scheduled_jobs (conversation_id, (payload->>'hold_key'))
  where kind='wake' and state='pending';
