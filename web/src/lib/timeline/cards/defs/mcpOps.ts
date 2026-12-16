// Названия и признаки операций MCP-семейств SolidCraft и OrcaSlicer.
// Один список на нормализатор, реестр карточек и компактный поиск инструментов.

export const SOLIDCRAFT_LABELS = {
  find_commands: 'Поиск команд',
  call_command: 'Вызов команды',
  batch: 'Пакет команд',
  inspect_design: 'Осмотр модели',
  measure: 'Измерение',
  body_topology: 'Топология тела',
  screenshot: 'Снимок SolidCraft',
  pending: 'Ожидающие операции',
  skill_reference: 'Справка SolidCraft'
} as const;

export type SolidcraftOp = keyof typeof SOLIDCRAFT_LABELS;

/** Служебные чтения SolidCraft: сворачиваются в свою строку, пока идут подряд. */
export const SOLIDCRAFT_READ: ReadonlySet<string> = new Set(['find_commands', 'pending', 'skill_reference']);

export const ORCASLICER_LABELS = {
  get_status: 'Состояние OrcaSlicer',
  get_config: 'Конфигурация OrcaSlicer',
  set_config: 'Изменение конфигурации OrcaSlicer',
  slice: 'Запуск слайсинга OrcaSlicer',
  get_slice_status: 'Статус слайсинга OrcaSlicer',
  get_slice_warnings: 'Предупреждения слайсинга OrcaSlicer',
  get_slice_breakdown: 'Разбор слайсинга OrcaSlicer',
  cancel_slice: 'Отмена слайсинга OrcaSlicer',
  slice_and_wait: 'Нарезка OrcaSlicer',
  apply_and_slice: 'Правка и нарезка OrcaSlicer',
  compare_settings: 'Сравнение настроек OrcaSlicer',
  compare_slices: 'Сравнение вариантов OrcaSlicer',
  list_objects: 'Объекты на столе OrcaSlicer',
  set_object_config: 'Настройки объекта OrcaSlicer',
  duplicate_object: 'Дублирование объекта OrcaSlicer',
  delete_object: 'Удаление объекта OrcaSlicer',
  transform_object: 'Преобразование объекта OrcaSlicer',
  arrange_plate: 'Расстановка объектов на столе OrcaSlicer',
  auto_orient: 'Автоориентация объектов OrcaSlicer',
  list_plates: 'Столы OrcaSlicer',
  get_printer_slots: 'Слоты принтера OrcaSlicer',
  get_filament_slot_mapping: 'Сопоставление филамента OrcaSlicer',
  set_filament_slot_mapping: 'Изменение сопоставления филамента OrcaSlicer',
  list_printers: 'Принтеры OrcaSlicer',
  select_printer: 'Выбор принтера OrcaSlicer',
  add_plate: 'Добавление стола OrcaSlicer',
  select_plate: 'Выбор стола OrcaSlicer',
  delete_plate: 'Удаление стола OrcaSlicer',
  move_object_to_plate: 'Перенос объекта на стол OrcaSlicer',
  get_project: 'Проект OrcaSlicer',
  save_project: 'Сохранение проекта OrcaSlicer',
  open_project: 'Открытие проекта OrcaSlicer',
  open_recent_project: 'Открытие недавнего проекта OrcaSlicer',
  new_project: 'Новый проект OrcaSlicer',
  list_recent_projects: 'Недавние проекты OrcaSlicer',
  forget_recent_project: 'Удаление из недавних OrcaSlicer',
  browse_projects: 'Просмотр проектов OrcaSlicer',
  move_project_file: 'Перемещение файла проекта OrcaSlicer',
  delete_project_file: 'Удаление файла проекта OrcaSlicer',
  get_job_status: 'Статус задания OrcaSlicer',
  watch_events: 'Наблюдение за событиями OrcaSlicer',
  find_config_keys: 'Поиск ключей настроек OrcaSlicer',
  diagnose_plate: 'Диагностика стола OrcaSlicer',
  check_placement: 'Проверка размещения OrcaSlicer',
  consult: 'Консультация OrcaSlicer',
  check_profile_physics: 'Проверка физики профиля OrcaSlicer',
  remember: 'Заметка OrcaSlicer',
  describe_setting: 'Описание настройки OrcaSlicer',
  search_settings: 'Поиск настроек OrcaSlicer',
  load_model: 'Загрузка модели OrcaSlicer',
  select_preset: 'Выбор пресета OrcaSlicer',
  save_preset: 'Сохранение пресета OrcaSlicer',
  get_filament_slots: 'Слоты филамента OrcaSlicer',
  set_filament_slot_preset: 'Пресет слота филамента OrcaSlicer',
  list_presets: 'Пресеты OrcaSlicer',
  set_layer_height: 'Высота слоя OrcaSlicer',
  set_height_range: 'Диапазон высоты OrcaSlicer',
  get_preset_config: 'Конфигурация пресета OrcaSlicer',
  delete_preset: 'Удаление пресета OrcaSlicer',
  edit_preset: 'Правка пресета OrcaSlicer',
  rename_preset: 'Переименование пресета OrcaSlicer',
  get_gcode: 'G-code OrcaSlicer',
  describe_plate: 'Описание стола OrcaSlicer',
  save_gcode: 'Сохранение G-code OrcaSlicer',
  recall_prints: 'История печати OrcaSlicer',
  render_plate: 'Снимок стола OrcaSlicer',
  get_printer_status: 'Состояние принтера OrcaSlicer',
  wait_for_printer: 'Ожидание принтера OrcaSlicer',
  list_print_history: 'История печати принтера OrcaSlicer',
  check_printer_match: 'Проверка соответствия принтера OrcaSlicer'
} as const;

export type OrcaslicerOp = keyof typeof ORCASLICER_LABELS;

export const ORCASLICER_READ: ReadonlySet<string> = new Set([
  'get_status',
  'get_config',
  'get_slice_status',
  'get_slice_warnings',
  'get_slice_breakdown',
  'list_objects',
  'list_plates',
  'get_printer_slots',
  'get_filament_slot_mapping',
  'list_printers',
  'get_project',
  'list_recent_projects',
  'browse_projects',
  'get_job_status',
  'find_config_keys',
  'diagnose_plate',
  'check_placement',
  'consult',
  'check_profile_physics',
  'describe_setting',
  'search_settings',
  'get_filament_slots',
  'list_presets',
  'get_preset_config',
  'describe_plate',
  'recall_prints',
  'get_printer_status',
  'wait_for_printer',
  'list_print_history',
  'check_printer_match'
]);

/** Читаемое имя операции для поиска инструментов через `api()`. */
export function mcpOperationName(id: string): string | null {
  if (id.startsWith('solidcraft.')) {
    const op = id.slice('solidcraft.'.length);
    if (Object.hasOwn(SOLIDCRAFT_LABELS, op)) return SOLIDCRAFT_LABELS[op as SolidcraftOp];
  }
  if (id.startsWith('orcaslicer.')) {
    const op = id.slice('orcaslicer.'.length);
    if (Object.hasOwn(ORCASLICER_LABELS, op)) return ORCASLICER_LABELS[op as OrcaslicerOp];
  }
  return null;
}
