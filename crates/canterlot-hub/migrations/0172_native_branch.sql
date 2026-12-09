-- «Ветка отсюда» нативно: точка разреза родной сессии и рецепт форка.
--
-- Точку разреза сообщает воркер в квитанции принятия (`fork_at_v1`). Она привязана к
-- исполнению, родной сессии и команде ввода, поэтому хранится рядом с вводом, а не в
-- разговоре: у влитого ввода точки нет, у принятого обычным путём она одна.
create table input_fork_cuts (
  input_id uuid primary key references inputs(id) on delete cascade,
  command_id uuid not null references commands(id) on delete cascade,
  execution_id uuid not null references executions(id) on delete cascade,
  -- Харнесс, чей формат точки: claude_code или codex.
  harness text not null,
  native_session_id text not null,
  -- parentUuid у Claude Code, turnId у Codex.
  cut text not null,
  created_at timestamptz not null default clock_timestamp()
);
create index input_fork_cuts_execution on input_fork_cuts (execution_id);
create index input_fork_cuts_command on input_fork_cuts (command_id);

-- Решение «нативно или текстом» фиксируется при создании ветки и перепроверяется перед
-- отправкой старта. Части первого ввода хранятся раздельно: строка родословной с историей
-- (`preface`), выдержка (`excerpt`), слова владельца и вложения — в самом вводе. Нативная
-- ветка доставляет только слова и вложения, текстовая — предисловие целиком.
alter table conversation_branches
  add column start_path text not null default 'text'
    check (start_path in ('native', 'text')),
  add column start_reason text not null default '',
  add column preface text not null default '',
  add column fork_harness text,
  add column fork_native_session_id text,
  add column fork_cut text;

-- Рецепт форка вместе с исполнением, которое его использовало: пока первый ввод не принят,
-- пересоздание старта идёт по нему же; после приёма рецепт больше не нужен.
alter table executions add column fork_recipe jsonb;
