import type { AutoPreview } from './nativeAuto.js';

function name(harness: string) {
  return harness === 'opencode' ? 'OpenCode' : harness === 'pi' ? 'Pi' : harness;
}

export function autoScope(harnesses: string[]) {
  return harnesses.length === 1
    ? 'Только ' + name(harnesses[0]!) + '. Для выбора между агентами нужен маршрут с обоими агентами для одной модели.'
    : 'Маршрут допускает OpenCode и Pi для одной модели.';
}

export function autoResult(choice: Pick<AutoPreview, 'label' | 'reason' | 'harness'>) {
  const reasons: Record<string, string> = {
    highest_headroom: 'наибольший запас лимитов',
    lowest_free_workload: 'меньше бесплатных ходов в работе',
    fixed_harness: 'агент задан вручную',
    only_eligible_profile: 'единственный подходящий профиль'
  };
  return [choice.label, name(choice.harness), reasons[choice.reason]].filter(Boolean).join(' · ');
}

export function autoRefusal(detail?: string | null): string {
  switch (detail) {
    case 'native_go_choice_unavailable': return 'Сохранённый выбор профилей Go недоступен. Проверьте маршрут и разрешения, затем выберите профили заново.';
    case 'native_auto_consent_required': return 'Включите Авто для нужного профиля в настройках Go.';
    case 'native_parallel_busy': return 'У подходящих подписок заняты все места.';
    case 'native_machine_busy': return 'На машине нет свободного места для сессии.';
    case 'native_quota_unavailable': return 'Недостаточно запаса лимитов или нет свежего замера.';
    case 'native_route_model_order': return 'В маршруте первой идёт другая модель.';
    case 'native_route_unavailable':
    case 'native_unknown_task':
    case 'native_route_unsupported': return 'Маршрут не подходит для Авто с профилем Go.';
    case 'native_machine_unavailable': return 'Машина сейчас недоступна.';
    case 'native_inconsistent_price': return 'Тарифы модели в профилях не совпадают.';
    case 'native_no_matching_profile': return 'Нет подходящего профиля для этой модели, машины и режима разрешений.';
    case 'native_catalog_changed':
    case 'native_choice_changed':
    case 'native_catalog_unavailable': return 'Список профилей изменился или недоступен. Обновите его и выберите заново.';
    default: return '';
  }
}
