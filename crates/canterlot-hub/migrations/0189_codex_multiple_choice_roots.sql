-- Долговечное происхождение обычного корневого разговора владельца для Codex
-- multiple-choice: строка создаётся только при интерактивном создании нового
-- корня и не заполняется задним числом. Переносить запись между разговорами
-- или восстанавливать из истории нельзя: она привязана к конкретному разговору.
create table codex_multiple_choice_roots (
  conversation_id uuid primary key references conversations(id) on delete cascade,
  owner_id uuid not null,
  machine_id uuid not null,
  created_at timestamptz not null default clock_timestamp()
);
