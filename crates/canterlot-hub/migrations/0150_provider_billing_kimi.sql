-- Подписка Kimi пополняет оплату подписок: день оплаты вводится в настройках,
-- как у остальных провайдеров. Лимитов у Kimi нет, строка в `provider_limits` не нужна.
alter table provider_billing drop constraint provider_billing_provider_check;
alter table provider_billing add constraint provider_billing_provider_check
  check (provider in ('claude', 'codex', 'opencode', 'kimi'));
