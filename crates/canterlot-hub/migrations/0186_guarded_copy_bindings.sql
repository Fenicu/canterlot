-- Долговечная защита родной копии Pi/OpenCode: неизменяемая привязка ребёнка к точному
-- выбору источника (миграция только создаёт таблицу, существующих строк не переосмысляет).
-- Ребёнок — единственный внешний ключ: очистка разговора удаляет привязку явно, как прочие
-- его строки. Источник, владелец и машина хранятся снимком без ссылок, чтобы удаление или
-- потеря источника никогда не снимали защиту и не блокировали чужую очистку.
create table guarded_copy_bindings (
  child_conversation_id uuid primary key references conversations(id),
  purpose text not null check (purpose in ('branch', 'side')),
  owner_id uuid not null,
  machine_id uuid not null,
  source_conversation_id uuid not null,
  harness text not null check (harness in ('pi', 'opencode')),
  expected_execution_id uuid not null,
  expected_generation bigint not null check (expected_generation > 0),
  accepting_execution_id uuid not null,
  accepting_generation bigint not null check (accepting_generation > 0),
  boundary_input_id uuid not null,
  boundary_command_id uuid not null,
  boundary_dispatch_attempt integer not null check (boundary_dispatch_attempt > 0),
  boundary_input_seq bigint not null,
  boundary_feed_seq bigint not null,
  -- Ключ воркера c2:<64 строчных hex> хранится байт в байт; хаб его не пересчитывает.
  worker_cut_key text not null
    check (length(worker_cut_key) = 67 and worker_cut_key like 'c2:%'),
  visible_prefix_input_count bigint not null check (visible_prefix_input_count >= 0),
  active_input_id uuid,
  active_command_id uuid,
  active_dispatch_attempt integer,
  active_input_seq bigint,
  active_feed_seq bigint,
  -- Канонические параметры политики ребёнка на момент привязки и их отпечатки.
  policy_model text not null,
  policy_effort text not null,
  policy_permission_mode text not null,
  policy_instruction_profile text not null,
  policy_instruction_revision bigint,
  policy_digest text not null check (length(policy_digest) = 64),
  -- Отдельный от ключа воркера отпечаток всего рецепта с ребёнком и политикой.
  recipe_digest text not null check (length(recipe_digest) = 64),
  created_at timestamptz not null default clock_timestamp(),
  check (
    (purpose = 'branch' and active_input_id is null and active_command_id is null
       and active_dispatch_attempt is null and active_input_seq is null
       and active_feed_seq is null)
    or (purpose = 'side' and active_input_id is not null and active_command_id is not null
       and active_dispatch_attempt > 0 and active_input_seq is not null
       and active_feed_seq is not null)
  )
);
create index guarded_copy_bindings_source on guarded_copy_bindings (source_conversation_id);

-- Привязка неизменяема: повторная регистрация той же идентичности возвращает строку,
-- несовместимая отклоняется вызывающим кодом, а не правится на месте. Удаление строки
-- возможно только вместе с очисткой самого ребёнка.
create function guarded_copy_binding_immutable() returns trigger
  language plpgsql as $$
begin
  raise exception 'guarded copy binding is immutable';
end;
$$;
create trigger guarded_copy_bindings_immutable
  before update on guarded_copy_bindings
  for each row execute function guarded_copy_binding_immutable();
