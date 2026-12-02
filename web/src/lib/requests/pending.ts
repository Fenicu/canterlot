import { isDocked, type RequestItem } from '#lib/stores/requests.svelte.js';
import { permissionView } from './permissionView';

/**
 * Команды открытых запросов разрешения. Строка вызова перед карточкой прячет свою
 * команду: владелец читает её в карточке, а не дважды подряд.
 */
export function openPermissionCommands(requests: Iterable<RequestItem>): Set<string> {
  const commands = new Set<string>();
  for (const request of requests) {
    if (request.kind !== 'permission' || !isDocked(request)) continue;
    const command = permissionView(request.payload).command.trim();
    if (command) commands.add(command);
  }
  return commands;
}
