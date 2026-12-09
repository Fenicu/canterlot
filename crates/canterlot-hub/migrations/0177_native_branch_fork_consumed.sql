-- Рецепт нативного форка израсходован первым принятым вводом ветки: ребёнок уже начал
-- свою родную сессию, и форкать источник заново нельзя. Признак отдельный от недоставки:
-- откат убирает сессию ребёнка из продолжения, но рецепт от этого не возвращается.
alter table conversation_branches add column fork_consumed boolean not null default false;

-- Уже принятые первые вводы: до этой миграции расход доказывал сам ввод.
update conversation_branches b set fork_consumed = true
 where exists (select 1 from inputs i where i.id = b.input_id and i.state = 'accepted');
