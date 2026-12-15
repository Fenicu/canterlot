-- Поколение намерения продолжить после лимита: растёт при отзыве или замене
-- активного намерения и хранится у проверенного недельного пробуждения, чтобы
-- старое задание не тратило новый resume_pending. Старые строки получают ноль.
alter table conversations
  add column resume_intent_generation bigint not null default 0
    check (resume_intent_generation >= 0);

alter table quota_wake_epochs
  add column intent_generation bigint not null default 0
    check (intent_generation >= 0);
