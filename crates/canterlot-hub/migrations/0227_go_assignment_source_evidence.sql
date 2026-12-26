-- Пин и граница принадлежат проверенному источнику платного назначения.
-- Совпадение владельца, источника и поколения проверяет писатель под замком
-- владельца, без блокировки строк подтверждений после блокировки очереди.
alter table quota_turn_assignments
  add column confirmed_source_pin_id bigint,
  add column through_pin_id bigint,
  add constraint quota_turn_confirmed_source_complete check (
    num_nonnulls(confirmed_source_pin_id, through_pin_id) in (0, 2)
    and (confirmed_source_pin_id is null or (
      confirmed_source_pin_id > 0
      and through_pin_id >= confirmed_source_pin_id
      and billing = 'paid'
      and completion_restore_generation is not null
    ))
  );
