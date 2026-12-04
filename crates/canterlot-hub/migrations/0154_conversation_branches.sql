-- «Ветка отсюда»: откуда взята новая сессия. Строка одна на ветку и служит её первой
-- строкой ленты. Ссылка на источник без внешнего ключа: ветка переживает его, а
-- окончательное удаление источника обнуляет ссылку и название приложением.
create table conversation_branches (
  conversation_id uuid primary key references conversations(id) on delete cascade,
  id uuid not null unique,
  source_conversation_id uuid,
  source_input_id uuid,
  source_title text not null,
  -- Первый ввод ветки: предисловие с историей и слова владельца.
  input_id uuid not null,
  base_commit text,
  base_source text not null check (base_source in ('message', 'current_head')),
  -- История, ушедшая в первый ввод: ветка от ветки берёт её отсюда, а не из текста ввода.
  excerpt text not null,
  created_seq bigint not null,
  created_at timestamptz not null
);
create index conversation_branches_source on conversation_branches (source_conversation_id)
  where source_conversation_id is not null;
