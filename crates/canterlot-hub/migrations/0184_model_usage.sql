-- Архив расхода моделей владельца: недатированный перенос старых свёрток здесь,
-- датированные суммы добавляет удаление разговора перед очисткой его строк.
-- Свёртки разбираются один раз на этой миграции и после неё общим чтением не читаются;
-- сами строки conversation_usage_rollup не меняются и продолжают обслуживать
-- прежнюю экранную статистику сессий.
-- Противоречия в источнике проверяются до создания таблицы: миграция падает атомарно
-- и без пользовательских данных в диагностике, её можно повторить после исправления.
do $$
begin
  if exists (
    select 1
      from conversation_usage_rollup r
      join conversations c on c.id = r.source_id
  ) then
    raise exception 'inconsistent conversation usage rollup';
  end if;
  if exists (
    select 1
      from conversation_usage_rollup
     group by source_id
    having count(*) > 1
  ) then
    raise exception 'inconsistent conversation usage rollup';
  end if;
  if exists (
    select 1
      from conversation_usage_rollup r
      join conversations p on p.id = r.parent_id
      join conversation_tombstones t on t.conversation_id = r.source_id
     where t.owner_id <> p.owner_id
  ) then
    raise exception 'inconsistent conversation usage rollup';
  end if;
  if exists (
    select 1 from conversation_usage_rollup r
     where jsonb_typeof(r.models) is distinct from 'array'
  ) then
    raise exception 'inconsistent conversation usage rollup';
  end if;
  if exists (
    select 1
      from conversation_usage_rollup r,
           lateral jsonb_array_elements(r.models) elem
     where jsonb_typeof(elem) is distinct from 'object'
        or jsonb_typeof(elem -> 'model') is distinct from 'string'
        or exists (
             select 1
               from unnest(array['input_tokens', 'output_tokens',
                                 'cache_read_tokens', 'cache_write_tokens']) as k(name)
              where jsonb_typeof(elem -> k.name) is distinct from 'number'
                 or (case when jsonb_typeof(elem -> k.name) = 'number'
                          then (elem ->> k.name)::numeric end) < 0
                 or (case when jsonb_typeof(elem -> k.name) = 'number'
                          then (elem ->> k.name)::numeric end)
                    <> trunc(case when jsonb_typeof(elem -> k.name) = 'number'
                                  then (elem ->> k.name)::numeric end)
           )
  ) then
    raise exception 'inconsistent conversation usage rollup';
  end if;
end $$;

create table model_usage_archive (
  owner_id uuid not null references owners(id),
  minute timestamptz,
  model text not null,
  input_tokens numeric not null check (input_tokens >= 0),
  output_tokens numeric not null check (output_tokens >= 0),
  cache_read_tokens numeric not null check (cache_read_tokens >= 0),
  cache_write_tokens numeric not null check (cache_write_tokens >= 0),
  constraint model_usage_archive_key
    unique nulls not distinct (owner_id, minute, model),
  constraint model_usage_archive_minute_aligned check
    (minute is null
     or minute = date_trunc('minute', minute at time zone 'UTC') at time zone 'UTC')
);

-- Недатированный перенос: минуты нет, потому что folded_at — время сворачивания,
-- а не использования. Группировка по владельцу родителя и полному записанному id модели;
-- строки из одних нулей не переносятся.
insert into model_usage_archive
  (owner_id, minute, model, input_tokens, output_tokens,
   cache_read_tokens, cache_write_tokens)
select p.owner_id,
       null,
       elem ->> 'model',
       trunc(sum((elem ->> 'input_tokens')::numeric))::numeric(78, 0),
       trunc(sum((elem ->> 'output_tokens')::numeric))::numeric(78, 0),
       trunc(sum((elem ->> 'cache_read_tokens')::numeric))::numeric(78, 0),
       trunc(sum((elem ->> 'cache_write_tokens')::numeric))::numeric(78, 0)
  from conversation_usage_rollup r
  join conversations p on p.id = r.parent_id
  cross join lateral jsonb_array_elements(r.models) elem
 group by p.owner_id, elem ->> 'model'
having sum((elem ->> 'input_tokens')::numeric) > 0
    or sum((elem ->> 'output_tokens')::numeric) > 0
    or sum((elem ->> 'cache_read_tokens')::numeric) > 0
    or sum((elem ->> 'cache_write_tokens')::numeric) > 0;
