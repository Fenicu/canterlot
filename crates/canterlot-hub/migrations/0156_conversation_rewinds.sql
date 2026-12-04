-- «Откатить сюда»: разговор продолжается в новой родной сессии CLI с одного из сообщений
-- владельца, историю до него хаб отдаёт текстом. Строка отката — и состояние, и строка
-- ленты «Откат». Ссылки на вводы без внешних ключей: они удаляются вместе с разговором.
create table conversation_rewinds (
  id uuid primary key,
  conversation_id uuid not null references conversations(id) on delete cascade,
  -- Сообщение, на котором нажали «Откатить сюда», и ввод, по которому разрезано: у влитого
  -- в идущий ход это ввод, открывший ход.
  input_id uuid not null,
  cut_input_id uuid not null,
  -- Место разреза в ленте (`feed_seq` ввода разреза).
  from_seq bigint not null,
  -- Старшее поколение исполнения на момент отката: оно и всё младше знают откаченное.
  fence_generation bigint not null,
  excerpt text not null,
  -- Часть истории, ушедшая принятой выдаче: под пределы выдачи начало могли обрезать ещё.
  sent_excerpt text,
  -- Начало истории опущено по пределу размера.
  truncated boolean not null default false,
  git_summary jsonb,
  -- Что вернуть в поле ввода.
  restore_text text not null,
  restore_attachments jsonb not null default '[]',
  state text not null check (state in ('pending', 'dispatched', 'seeded', 'undone')),
  seeded_execution_id uuid,
  created_seq bigint not null,
  created_at timestamptz not null default clock_timestamp(),
  undone_at timestamptz,
  -- Название, взятое из откаченного сообщения, и то, на что откат его заменил: отмена
  -- возвращает прежнее.
  previous_title text,
  replaced_title text,
  -- Видимых сообщений владельца не осталось: название даст следующее.
  title_pending boolean not null default false
);
create unique index conversation_rewinds_unresolved on conversation_rewinds (conversation_id)
  where state in ('pending', 'dispatched');
create index conversation_rewinds_conversation on conversation_rewinds (conversation_id, created_seq);

-- Исполнение, остановку которого заказал откат или его отмена: ему не уходит работа, а его
-- конец не пауза очереди. Значение становится исходом остановленного исполнения.
alter table executions add column retired_reason text
  check (retired_reason in ('rewound', 'rewind_undone'));
-- Запуск после конца отгороженного исполнения отложен: строка провайдера была занята, а
-- ждать её под замком очереди нельзя.
alter table executions add column restart_due boolean not null default false;
create index executions_restart_due on executions (conversation_id) where restart_due;

-- Сообщение написал сам владелец: пришло из его композера (сразу или отложенным), а не из
-- расписания, будильника, толчка, другой сессии или уведомления хаба.
alter table inputs add column owner_authored boolean not null default false;
update inputs set owner_authored = true
 where origin is null and not service_note
   and idempotency_key not like 'scheduled-input:%'
   and idempotency_key not like 'secret:%';

-- Откат, которому принадлежит запись ленты: новейший из не отменённых. Ввод судится по месту
-- в ленте (`feed_seq`).
create function canterlot_rewound_input(conversation uuid, seq bigint) returns uuid
language sql stable as $$
  select r.id from conversation_rewinds r
   where r.conversation_id = conversation and r.state <> 'undone'
     and seq >= r.from_seq and seq < r.created_seq
   order by r.created_seq desc limit 1
$$;

-- Запись не ввод и не блок: по своему месту в ленте, а запись отгороженного исполнения,
-- пришедшая после отметки отката, — тоже.
create function canterlot_rewound_item(conversation uuid, seq bigint, execution uuid) returns uuid
language sql stable as $$
  select r.id from conversation_rewinds r
   where r.conversation_id = conversation and r.state <> 'undone'
     and ((seq >= r.from_seq and seq < r.created_seq)
          or (seq > r.created_seq
              and (select e.generation from executions e where e.id = execution)
                  <= r.fence_generation))
   order by r.created_seq desc limit 1
$$;

-- Блок: по вводу своего хода, по любому предку, по позднему приходу от отгороженного
-- исполнения; без ввода хода во всей цепочке — по своему месту в ленте.
create function canterlot_rewound_block(target uuid) returns uuid
language sql stable as $$
  with recursive chain(block_id, parent_block_id, conversation_id, input_command_id,
                       execution_id, created_seq, depth) as (
    select b.block_id, b.parent_block_id, b.conversation_id, b.input_command_id,
           b.execution_id, b.created_seq, 0
      from blocks b
     where b.block_id = target
       and exists(select 1 from conversation_rewinds r
                   where r.conversation_id = b.conversation_id and r.state <> 'undone')
    union all
    select b.block_id, b.parent_block_id, b.conversation_id, b.input_command_id,
           b.execution_id, b.created_seq, c.depth + 1
      from blocks b join chain c on b.block_id = c.parent_block_id
     where b.conversation_id = c.conversation_id and c.depth < 32
  ),
  link as (
    select c.conversation_id, c.created_seq, c.depth, e.generation, i.feed_seq turn_seq
      from chain c
      join executions e on e.id = c.execution_id
      left join inputs i on i.command_id = c.input_command_id
                        and i.conversation_id = c.conversation_id
  )
  select r.id from conversation_rewinds r
   where r.state <> 'undone'
     and r.conversation_id = (select l.conversation_id from link l where l.depth = 0)
     and (exists(select 1 from link l
                  where (l.turn_seq >= r.from_seq and l.turn_seq < r.created_seq)
                     or (l.generation <= r.fence_generation and l.created_seq > r.created_seq))
          or (not exists(select 1 from link l where l.turn_seq is not null)
              and exists(select 1 from link l
                          where l.depth = 0
                            and l.created_seq >= r.from_seq and l.created_seq < r.created_seq)))
   order by r.created_seq desc limit 1
$$;

-- Откат записи ленты, о которой говорит событие: по ней же размечаются и поздние
-- обновления (дельты, вложения, запросы, сжатия). `at` — место самого события: запись,
-- открытая им, своего места ещё не получила.
create function canterlot_rewound_event(conversation uuid, kind text, payload jsonb, at bigint) returns uuid
language sql stable as $$
  select case
    when kind like 'block\_%' then canterlot_rewound_block((payload->>'block_id')::uuid)
    when kind like 'request\_%' then
      (select canterlot_rewound_item(q.conversation_id, coalesce(q.created_seq, at), q.execution_id)
         from requests q
        where q.id = (payload->>'request_id')::uuid and q.conversation_id = conversation)
    when kind like 'compaction\_%' then
      (select canterlot_rewound_item(c.conversation_id, coalesce(c.created_seq, at), c.execution_id)
         from compactions c
        where c.id = (payload->>'id')::uuid and c.conversation_id = conversation)
    else
      (select canterlot_rewound_input(i.conversation_id, i.feed_seq)
         from inputs i
        where i.id = (payload->>'input_id')::uuid and i.conversation_id = conversation)
  end
$$;
