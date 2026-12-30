-- Ожидание собственного итога job_run: durable-связь задачи с входом итога,
-- отметки обработки и терминальной недоставки, резерв удержанного простоя.
alter table jobs
  add column result_input_id uuid references inputs(id) on delete set null,
  add column result_handled_at timestamptz,
  add column result_closed_at timestamptz,
  add column result_close_reason text;

create index jobs_result_wait on jobs (conversation_id)
  where conversation_id is not null
    and result_closed_at is null and result_handled_at is null;
create index jobs_result_input on jobs (result_input_id)
  where result_input_id is not null;

create table job_wait_reservations (
  conversation_id uuid primary key references conversations(id) on delete cascade,
  owner_id uuid not null references owners(id) on delete cascade,
  fingerprint text not null,
  state text not null default 'held' check (state in ('held', 'drained')),
  created_at timestamptz not null default clock_timestamp(),
  updated_at timestamptz not null default clock_timestamp()
);

-- Связать уже существующие задачи с их входами итога.
update jobs j set result_input_id = i.id
from inputs i
where j.result_input_id is null
  and j.conversation_id is not null
  and j.delivery = 'message'
  and i.owner_id = j.owner_id
  and i.conversation_id = j.conversation_id
  and i.idempotency_key = 'note:job:' || j.id::text;

-- Старые окончательные отказы доставки закрываются с причиной.
update jobs j
set result_closed_at = clock_timestamp(),
    result_close_reason = case
      when i.state = 'cancelled' then 'delivery_cancelled'
      else left('delivery_rejected:' || coalesce(nullif(i.reject_reason, ''), 'rejected'), 200)
    end
from inputs i
where i.id = j.result_input_id
  and j.result_closed_at is null and j.result_handled_at is null
  and i.state in ('rejected', 'cancelled');

-- Обработанным считается только принятый вход с независимым доказательством
-- обработки (блок, законченный ход, квитанция конца или терминальное исполнение
-- именно его команды). Сам приём со слотом и незаконченным runs не считается.
update jobs j
set result_handled_at = clock_timestamp()
where j.result_input_id is not null
  and j.result_closed_at is null and j.result_handled_at is null
  and j.state in ('succeeded', 'failed', 'timed_out', 'canceled', 'lost')
  and j.delivery = 'message'
  and exists (
    select 1 from inputs i
    where i.id = j.result_input_id and i.state = 'accepted'
      and (
        exists (select 1 from blocks b where b.input_command_id = i.command_id)
        or exists (select 1 from runs r
                   where r.input_command_id = i.command_id and r.finished_at is not null)
        or exists (select 1 from events e
                   where e.conversation_id = i.conversation_id
                     and e.kind = 'run_finished'
                     and e.payload->>'input_command_id' = i.command_id::text)
        or exists (select 1 from commands c
                   join executions x on x.id = c.execution_id
                   where c.id = i.command_id
                     and x.conversation_id = i.conversation_id
                     and x.state in ('stopped', 'failed', 'owner_lost'))
      )
  );

-- Старые задачи без входа, чья доставка итога уже окончательно сорвалась, закрываются
-- с ограниченной причиной из задания.
update jobs j
set result_closed_at = clock_timestamp(),
    result_close_reason = left(coalesce(
      (select nullif(coalesce(nullif(s.result->>'error', ''), nullif(s.result->>'reason', '')), '')
       from scheduled_jobs s
       where s.kind = 'session_task' and s.conversation_id = j.conversation_id
         and s.payload->>'action' = 'job_result' and s.payload->>'job_id' = j.id::text
         and s.state in ('failed', 'cancelled')
       order by s.created_at desc, s.id desc limit 1),
      (select case when s.state = 'cancelled' then 'delivery_cancelled'
                   else 'delivery_failed' end
       from scheduled_jobs s
       where s.kind = 'session_task' and s.conversation_id = j.conversation_id
         and s.payload->>'action' = 'job_result' and s.payload->>'job_id' = j.id::text
         and s.state in ('failed', 'cancelled')
       order by s.created_at desc, s.id desc limit 1),
      'delivery_failed'
    ), 200)
where j.result_handled_at is null and j.result_closed_at is null
  and j.conversation_id is not null and not j.owner_job
  and j.delivery = 'message'
  and j.state in ('succeeded', 'failed', 'timed_out', 'canceled', 'lost')
  and j.result_input_id is null
  and exists (
    select 1 from scheduled_jobs s
    where s.kind = 'session_task' and s.conversation_id = j.conversation_id
      and s.payload->>'action' = 'job_result' and s.payload->>'job_id' = j.id::text
      and s.state in ('failed', 'cancelled')
  );

-- Старые терминальные задачи без входа и без живого/окончательно сорвавшегося задания
-- доставки (уже сработавшего или утраченного до 0253) завершены.
update jobs j set result_handled_at = clock_timestamp()
where j.result_handled_at is null and j.result_closed_at is null
  and j.conversation_id is not null and not j.owner_job
  and j.delivery = 'message'
  and j.state in ('succeeded', 'failed', 'timed_out', 'canceled', 'lost')
  and j.result_input_id is null
  and not exists (
    select 1 from scheduled_jobs s
    where s.kind = 'session_task' and s.conversation_id = j.conversation_id
      and s.payload->>'action' = 'job_result' and s.payload->>'job_id' = j.id::text
      and s.state in ('pending', 'failed', 'cancelled')
  );
