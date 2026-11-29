-- День ежемесячной оплаты подписки провайдера. Провайдеры дату списания не отдают,
-- поэтому владелец вводит её сам. Строки нет — день не задан.
-- Отметки `warned_*_on` хранят дату оплаты, о которой уже ушло напоминание: повторный
-- проход и перезапуск хаба второго пуша не дают.
create table provider_billing (
  owner_id uuid not null references owners(id),
  provider text not null check (provider in ('claude', 'codex', 'opencode')),
  pay_day smallint not null check (pay_day between 1 and 31),
  warned_before_on date,
  warned_due_on date,
  updated_at timestamptz not null default clock_timestamp(),
  primary key (owner_id, provider)
);

alter table owner_pushes drop constraint owner_pushes_kind_check;
alter table owner_pushes add constraint owner_pushes_kind_check check (
  (kind in ('waiting', 'turn_finished', 'failure', 'routine_report') and conversation_id is not null)
  or (kind in ('sign_in', 'sign_in_failures', 'sign_in_lock', 'session_country',
               'credential_expiry', 'credential_auth', 'schedule_failed', 'cloud_alert',
               'billing_reminder')
      and conversation_id is null)
);
