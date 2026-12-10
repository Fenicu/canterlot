<script lang="ts">
  import { cardDef } from './registry.js';
  import { toolId } from './toolId.js';
  import { clip } from './copy.js';
  import CardLine from './CardLine.svelte';
  import CardShell from './CardShell.svelte';
  import type { CardProps } from './types';
  import type { ScriptData } from './defs/script';

  let { call, line, link, word, grows, quiet, env }: CardProps<ScriptData> = $props();

  function safeAction(toolName: string | null): string {
    const id = toolId(toolName);
    const family = id.split('.')[0] ?? '';
    const action: Record<string, string> = {
      'canterlot.memory_search': 'Поиск в памяти',
      'canterlot.memory_get': 'Чтение памяти',
      'canterlot.memory_write': 'Запись в память',
      'canterlot.memory_update': 'Обновление памяти',
      'canterlot.memory_delete': 'Удаление из памяти',
      'canterlot.history_search': 'Поиск в истории',
      'canterlot.sessions_list': 'Список сессий',
      'canterlot.session_spawn': 'Запуск сессии',
      'canterlot.session_send': 'Сообщение сессии',
      'canterlot.session_accept': 'Приёмка сессии',
      'canterlot.session_inspect': 'Проверка сессии',
      'canterlot.session_wait': 'Ожидание сессии',
      'canterlot.alarm_set': 'Постановка будильника',
      'canterlot.alarm_list': 'Список будильников',
      'canterlot.alarm_cancel': 'Отмена будильника',
      'canterlot.share_file': 'Передача файла',
      'canterlot.limits': 'Проверка лимитов',
      'canterlot.settings': 'Чтение настроек',
      'canterlot.plan_list': 'Чтение плана',
      'canterlot.plan_add': 'Обновление плана',
      'canterlot.plan_update': 'Обновление плана',
      'canterlot.job_run': 'Запуск задачи',
      'canterlot.job_status': 'Проверка задачи',
      'canterlot.job_log': 'Чтение лога задачи',
      'canterlot.jobs_list': 'Список задач',
      'file.read': 'Чтение файла',
      'file.search': 'Поиск в коде',
      'file.edit': 'Правка файла',
      'file.write': 'Запись файла',
      'file.patch': 'Правка файла',
      'shell.exec': 'Команда',
      'web.search': 'Поиск в интернете',
      'web.fetch': 'Чтение страницы',
      'script.run': 'Скрипт',
      'script.code': 'Скрипт'
    };
    if (action[id]) return action[id];
    if (family === 'context7') return 'Поиск документации';
    if (family === 'taiga') return 'Чтение Taiga';
    if (family === 'gitlab') return 'Чтение GitLab';
    if (family === 'forgejo') return 'Чтение Forgejo';
    if (family === 'browser') return id.includes('open') || id.includes('read') ? 'Чтение страницы' : 'Действие в браузере';
    const label = cardDef(id)?.label;
    if (label) return label;
    return 'Шаг';
  }

  const summary = $derived.by(() => {
    const names = env.links
      .children(call.block.id)
      .filter((child) => child.kind === 'tool_call')
      .map((child) => safeAction(child.toolName));
    if (names.length === 0) return line || 'Скрипт';
    const head = names.slice(0, 2).join(' · ');
    const rest = names.length - 2;
    return rest > 0 ? `${head} · +${rest}` : clip(head, 120);
  });
</script>

<!-- Скрипт Pi (codemode): свёрнутая строка называет действия внутри, раскрытие показывает их и детали скрипта. -->
<CardShell {call} {env} line={summary} {grows} {quiet} status={word?.word ?? ''} tone={word?.tone ?? 'muted'} reveal="детали">
  {#snippet head()}<CardLine line={summary} {link} />{/snippet}
</CardShell>
