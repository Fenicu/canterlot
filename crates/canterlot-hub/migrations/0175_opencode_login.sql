-- Вход OpenCode из приложения: одна попытка на машину, эпизоды потерянного входа
-- провайдера и продолжение упавших сессий после входа.

-- Последнее состояние попытки входа: ссылка и код живут только до её конца.
create table machine_login_attempts (
  machine_id uuid primary key references machines(id) on delete cascade,
  request_id uuid not null,
  state text not null check (state in ('pending', 'complete', 'failed', 'expired', 'cancelled')),
  url text,
  user_code text,
  expires_at timestamptz,
  account_label text,
  reason text,
  -- Переключатель «Продолжить упавшие сессии»; по умолчанию включён.
  resume boolean not null default true,
  -- Продолжение после этого входа уже поставлено: повторный POST не ставит его снова.
  resume_scheduled boolean not null default false,
  started_at timestamptz not null default clock_timestamp(),
  ended_at timestamptz,
  updated_at timestamptz not null default clock_timestamp()
);

-- Эпизод потерянного входа: своя строка на машину, харнесс и интеграцию. Вход Console
-- общий для провайдеров OpenCode, поэтому пометки `opencode` и `opencode-go` — один
-- эпизод. Открывается пометкой воркера и закрывается её снятием; пуш — один на эпизод.
create table harness_auth_episodes (
  id uuid primary key,
  machine_id uuid not null references machines(id) on delete cascade,
  harness text not null,
  integration text not null,
  provider text not null default '',
  opened_at timestamptz not null default clock_timestamp(),
  closed_at timestamptz,
  pushed_at timestamptz,
  reason text not null default ''
);
create unique index harness_auth_episodes_open
  on harness_auth_episodes (machine_id, harness, integration) where closed_at is null;
create index harness_auth_episodes_machine
  on harness_auth_episodes (machine_id, harness, opened_at desc);

-- Пометка воркера о потерянном входе провайдера: из неё выводится `auth` харнесса.
alter table machine_harnesses
  add column auth_required jsonb not null default '[]'::jsonb;

-- Категория отказа хода: после входа хаб продолжает ходы, упавшие на входе.
alter table runs add column error_category text;

-- Одно задание продолжения после входа на конец хода: повтор того же конца ничего не ставит.
create unique index scheduled_jobs_login_resume_once
  on scheduled_jobs ((payload->>'trigger_run_id'), (payload->>'finish'))
  where kind = 'session_task' and payload->>'action' = 'login_resume';
