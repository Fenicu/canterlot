-- Журнал использования общей памяти: как агенты ищут и читают записи.
-- Нужен, чтобы решать про семантический поиск по числам, а не по ощущениям.
-- Все запросы к этим таблицам живут в `crate::memory`.

-- Один поиск агента. Пустой запрос тоже пишется: он показывает, что агент листал новое.
create table memory_searches (
  id bigint generated always as identity primary key,
  domain text not null check (domain in ('work', 'personal')),
  -- Проект вызывающего; NULL у разговора без проекта.
  project text,
  conversation_id uuid,
  -- Обрезанный запрос как его искали; NULL, если детектор секретов нашёл в нём секрет.
  query text,
  kind text,
  widened boolean not null,
  match text not null check (match in ('newest', 'all_words', 'any_word')),
  result_count integer not null,
  at timestamptz not null default now()
);
-- Держим 90 дней; чистка идёт той же транзакцией, что и вставка, по этому индексу.
create index memory_searches_domain_at on memory_searches (domain, at desc);

-- Использование записи: чтения агентом и попадания в выдачу поиска.
create table memory_entry_usage (
  entry_id uuid primary key references memory_entries(id) on delete cascade,
  reads integer not null default 0,
  last_read_at timestamptz,
  hits integer not null default 0,
  last_hit_at timestamptz
);
