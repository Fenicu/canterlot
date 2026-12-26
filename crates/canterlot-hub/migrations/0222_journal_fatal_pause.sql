alter table queue_state add column journal_fatal_pause boolean not null default false,
  add constraint journal_fatal_pause_requires_fatal_error check (
    not journal_fatal_pause or pause_reasons @> '[{"reason":"fatal_error"}]'
  );

-- У старых записей диагноз и принудительная остановка привязаны к исполнению,
-- а пауза переживает смену поколения. Последний снимок без ошибки отсекает
-- отказы, после которых очередь уже продолжили.
with paused as (
  select q.conversation_id, reset.scope_seq as reset_seq, oldest.committed_at as oldest_at,
         coalesce(oldest.scope_seq, coalesce(counter.last_seq, 0) + 1) > 1 as prefix_purged
    from queue_state q
    left join scope_counters counter on counter.scope = 'conversation:' || q.conversation_id
    left join lateral (
      select scope_seq, committed_at from events
       where scope = 'conversation:' || q.conversation_id
       order by scope_seq limit 1
    ) oldest on true
    left join lateral (
      select scope_seq from events
       where scope = 'conversation:' || q.conversation_id
         and kind in ('queue_state_changed', 'queue_paused', 'queue_resumed')
         and jsonb_typeof(payload->'pause_reasons') = 'array'
         and not (payload->'pause_reasons' @> '[{"reason":"fatal_error"}]')
       order by scope_seq desc limit 1
    ) reset on true
   where q.pause_reasons @> '[{"reason":"fatal_error"}]'
)
update queue_state q set journal_fatal_pause = true
  from paused p
 where q.conversation_id = p.conversation_id
   and exists (
     select 1 from commands s
     join executions e on e.id = s.execution_id
       and e.conversation_id = s.conversation_id and e.generation = s.execution_generation
      where s.conversation_id = p.conversation_id
        and s.kind = 'stop_execution' and s.payload @> '{"force":true}'
        and exists (
          select 1 from journal_cursors j
           where j.execution_id = e.id and j.machine_id = s.machine_id
             and j.kind = 'sj' and j.committed_seq > 1
             and (
               exists (
                 select 1 from events d
                  where d.scope = 'conversation:' || p.conversation_id
                    and d.execution_id = e.id and d.kind = 'adapter_diagnostic'
                    and d.scope_seq > coalesce(p.reset_seq, 0)
                    and d.committed_at >= s.created_at
                    and (s.completed_at is null or d.committed_at <= s.completed_at)
                    and d.payload->>'kind' = 'journal_record_rejected'
                    and substring(d.payload->>'event_type' from
                        '^(?:invalid_record|rejected_value) seq=([0-9]{1,19})$')::numeric
                        between 2 and j.committed_seq
               )
               -- Если начало ленты удалено и снимка после снятия паузы нет,
               -- старую остановку из этого интервала нельзя уверенно отличить
               -- от отказа журнала. Оставляем владельцу кнопку «Продолжить».
               or (p.reset_seq is null and p.prefix_purged
                   and (p.oldest_at is null or s.created_at <= p.oldest_at))
             )
        )
   );

-- Паузы меняются из нескольких путей, в том числе прямым SQL. Снятие общей
-- причины закрывает и внутреннюю отметку в том же обновлении.
create function clear_journal_fatal_pause() returns trigger language plpgsql as $$
begin
  new.journal_fatal_pause = false;
  return new;
end;
$$;

create trigger clear_journal_fatal_pause before update of pause_reasons on queue_state
  for each row when (new.journal_fatal_pause and
                     not (new.pause_reasons @> '[{"reason":"fatal_error"}]'))
  execute function clear_journal_fatal_pause();
