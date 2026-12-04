-- Каталог исходной сессии вне git: ветка работает в нём же, без рабочей копии, и
-- коммита у неё нет.
alter table conversation_branches drop constraint conversation_branches_base_source_check;
alter table conversation_branches add constraint conversation_branches_base_source_check
  check (base_source in ('message', 'current_head', 'no_git'));
