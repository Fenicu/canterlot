-- Смена конкретной модели сессии: строка ленты и прежнее разрешение для шапки.
-- `model_previous` — с чем сравнивать разрешение исполнения: прежняя модель этой сессии
-- на том же псевдониме, а в её первый ход — прежнее разрешение псевдонима на машине.
alter table executions add column model_previous text;
alter table conversation_derived add column effective_model_previous text not null default '';
create table model_changes (
  id uuid primary key,
  conversation_id uuid not null references conversations(id) on delete cascade,
  execution_id uuid not null references executions(id) on delete cascade,
  previous text not null,
  resolved text not null,
  direction text not null check (direction in ('upgrade', 'downgrade', 'unknown')),
  created_seq bigint not null,
  created_at timestamptz not null
);
create index model_changes_timeline on model_changes (conversation_id, created_seq desc);
create index model_changes_execution on model_changes (execution_id);
