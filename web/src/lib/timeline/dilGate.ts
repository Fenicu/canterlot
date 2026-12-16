import { isMainAgent } from "./present.js";

/**
 * Контекст, в котором карточкам DIL разрешено появляться в основной ленте.
 * Харнессы сверены с живыми данными (KNOWN_HARNESSES в routingPolicy, служебный
 * разговор облака — `cloud` в ChatScreen): любой другой или неизвестный id,
 * отсутствие деталей, родительская сессия и боковая копия контекст не подтверждают.
 */
const DIL_HARNESSES = new Set(["claude_code", "codex", "opencode", "pi"]);

export interface DilBlockGate {
  readonly mainAssistantText: boolean;
  readonly kind: string;
  readonly parentId: string | null;
  readonly agent: string;
  readonly provisional: boolean;
  readonly truncated: boolean;
  readonly sawGap: boolean;
  readonly revisionGap: boolean;
  readonly rewoundBy: string | null;
  readonly state: string;
}

/** Один положительный допуск блока DIL для ленты и доверенного экспорта. */
export function dilBlockEligible(block: DilBlockGate, contextOk: boolean): boolean {
  return (
    contextOk &&
    block.mainAssistantText === true &&
    block.kind === "text" &&
    block.parentId === null &&
    isMainAgent(block.agent) &&
    !block.provisional &&
    !block.truncated &&
    !block.sawGap &&
    !block.revisionGap &&
    block.rewoundBy === null &&
    (block.state === "streaming" || block.state === "final")
  );
}

export interface DilChatDetail {
  readonly parent_id?: unknown;
  readonly side_of?: unknown;
  readonly spawn_depth?: unknown;
  readonly harness?: { readonly id?: unknown } | null;
}

/**
 * `blocked` — лента не основная (подача ветки субагента или сама ветка).
 * Снимок без подтверждённого поддерживаемого харнесса карточкам не доверяется.
 */
export function dilChatContext(detail: DilChatDetail | null | undefined, blocked: boolean): boolean {
  // Положительная глубина остаётся у осиротевшего делегата после обнуления родителя.
  if (blocked || !detail || detail.parent_id || detail.side_of) return false;
  if (typeof detail.spawn_depth === "number" && detail.spawn_depth > 0) return false;
  const id = detail.harness?.id;
  return typeof id === "string" && DIL_HARNESSES.has(id);
}
