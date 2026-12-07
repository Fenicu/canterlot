-- Автоматическое продолжение после временной ошибки API. Состояния серии нет: задание
-- `session_task` с действием `continuation` проверяет историю разговора при срабатывании.

create table continuation_settings (
  owner_id uuid primary key references owners(id) on delete cascade,
  enabled boolean not null,
  updated_at timestamptz not null default clock_timestamp()
);

-- Номер конца хода: обычный конец и каждый приписанный запуск. Задание продолжения
-- помнит номер, после которого его поставили, и не срабатывает, если ход кончился снова.
alter table runs add column finish_count integer not null default 0;

-- Последний уход машины по живому реестру сеансов. Первый проход после старта хаба
-- реестра не знает и это поле не пишет: перезапуск хаба не считается обрывом.
alter table machines add column disconnected_at timestamptz;

-- Последняя смена состояния архива разговора. Задание продолжения помнит время
-- создания и не срабатывает, если разговор успели снять с архива.
alter table conversations add column archive_changed_at timestamptz;

-- Одно задание продолжения на конец хода: повтор того же конца ничего не ставит.
create unique index scheduled_jobs_continuation_once
  on scheduled_jobs ((payload->>'trigger_run_id'), (payload->>'finish'))
  where kind = 'session_task' and payload->>'action' = 'continuation';
