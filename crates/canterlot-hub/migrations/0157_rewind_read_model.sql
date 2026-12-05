-- Число скрытых сообщений и ответов фиксируется при создании отката: подгрузка старых
-- страниц и поздние записи не меняют подпись уже показанной строки.
alter table conversation_rewinds add column hidden_items bigint not null default 0;

-- Откат, отгородивший запись с указанным поколением исполнения. Тот же предикат, что
-- исключает прежнюю родную сессию, задачи и напоминания о них; отменённый откат не считается.
create function canterlot_rewound_generation(conversation uuid, generation bigint) returns uuid
language sql stable as $$
  -- Старейший накрывающий: отмена более нового отката не меняет отметку спрятанного раньше.
  select r.id from conversation_rewinds r
   where r.conversation_id = canterlot_rewound_generation.conversation
     and r.state <> 'undone' and r.fence_generation >= generation
   order by r.created_seq asc limit 1
$$;
