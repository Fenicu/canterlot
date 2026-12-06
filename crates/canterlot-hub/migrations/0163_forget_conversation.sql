-- Команда машине: убрать записи тредов Codex окончательно удалённого разговора. Команда уровня
-- машины (`conversation_id` пуст): строки разговора исчезают в той же транзакции, а команда
-- должна пережить их и дойти до воркера.
alter table commands drop constraint if exists commands_kind_check;
alter table commands add constraint commands_kind_check check (kind in (
  'deliver_input','cancel_input','withdraw_input','interrupt','start_execution',
  'stop_execution','deliver_decision','compact_session','remove_worktree',
  'resolve_owner_lost','steer_input','revoke_secret','goal_command',
  'start_inplace_job','cancel_inplace_job',
  'stage_source','collect_outputs','cleanup_source','owner_job_finished',
  'attach_runner','forget_conversation'
));
