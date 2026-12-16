import type { BackgroundFact } from "#lib/stores/background.svelte.js";
import type { BlockModel } from "#lib/stores/blocks.js";
import { harnessLabel, modelLabel } from "#lib/format/labels.js";
import { isMainAgent, subagentTask } from "#lib/timeline/present.js";
import { agentResult, observedState } from "#lib/stores/delegation.js";

const LANE_STATUS: Record<string, string> = {
  running: "Работает параллельно с основным агентом",
  done: "Готово",
  failed: "Ошибка",
  launch_failed: "Ошибка запуска",
  stopped: "Прервано",
};

export interface LaneModelResult {
  title: string;
  subtitle: string;
  task: string | null;
  status: string;
  running: boolean;
  breadcrumb: string[];
}

export function laneModel(
  blocks: BlockModel[],
  rootBlockId: string,
  opts?: {
    machineName?: string;
    children?: BlockModel[];
    harness?: { title?: string; provider?: string } | null;
    /** Ответ на сам вызов, а не на вложенный шаг. */
    result?: BlockModel | null;
    background?: BackgroundFact | null;
    working?: boolean;
    /** Ветку субагента ещё читают у хаба или её не удалось прочитать. */
    load?: "idle" | "loading" | "ready" | "failed";
  },
): LaneModelResult {
  const root = blocks.find((b) => b.id === rootBlockId);
  const children = opts?.children ?? blocks.filter((block) => block.parentId === rootBlockId);
  const lead = children.find((block) => !isMainAgent(block.agent));
  const agentName = lead?.agent ?? (root && !isMainAgent(root.agent) ? root.agent : "Субагент");
  const model = lead?.model || root?.model || "";
  const machine = opts?.machineName || "workstation";
  const task = (root && subagentTask(root)) || null;

  const title = task || agentName;
  const subtitle = ["Субагент", agentName === "Субагент" ? "" : agentName, model ? modelLabel(model) : "", machine]
    .filter(Boolean)
    .join(" · ");
  const breadcrumb = [harnessLabel(opts?.harness), agentName];

  let status = opts?.load === "failed" ? "Не удалось загрузить"
    : opts?.load === "ready" ? "Итог неизвестен" : "Загружаю…";
  let running = false;
  if (root) {
    const result = agentResult(root, children) ?? agentResult(root, opts?.result ? [opts.result] : []);
    const { state } = observedState(root, result, opts?.background, opts?.background?.state === "running" || opts?.working !== false);
    running = state === "running";
    status = LANE_STATUS[state] ?? "Итог неизвестен";
  }

  return {
    title,
    subtitle,
    task,
    status,
    running,
    breadcrumb,
  };
}
