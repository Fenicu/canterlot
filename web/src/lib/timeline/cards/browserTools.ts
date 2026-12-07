// Имена инструментов MCP-сервера Agent F. Список общий для разбора имён (`toolId`)
// и карточек ленты: сервер может называться `agent-f-<метка>`, а OpenCode склеивает
// его имя с инструментом через `_`, и без списка такую склейку не разобрать.

/** Действия, которые видны владельцу: каждое своей строкой. */
export const BROWSER_ACTIONS = [
  'open_tab',
  'open_window',
  'navigate',
  'click',
  'hover',
  'type',
  'press_key',
  'scroll',
  'select_option',
  'upload_file',
  'drag',
  'close_tab',
  'close_window',
  'add_bookmark',
  'set_prefs',
  'focus_tab',
  'restore_closed',
  'unload_tab',
  'eval_page',
  'eval_browser',
  'screenshot'
] as const;

/** Чтения и служебные вызовы: сворачиваются в строку сводки. */
export const BROWSER_READS = [
  'read_page',
  'snapshot',
  'find',
  'find_in_page',
  'get_html',
  'wait_for',
  'list_tabs',
  'list_browsers',
  'list_containers',
  'search_history',
  'search_bookmarks',
  'list_downloads',
  'recently_closed',
  'get_console',
  'get_network',
  'get_prefs',
  'set_capture',
  'set_dialog_policy',
  'label_browser',
  'reload_extension'
] as const;
