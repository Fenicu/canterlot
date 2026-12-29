<script lang="ts">
  import { flushSync, onMount, setContext, tick, untrack } from 'svelte';
  import { SvelteMap, SvelteSet } from 'svelte/reactivity';
  import { announce } from '#lib/a11y/announce.js';
  import RequestCard from '#lib/requests/RequestCard.svelte';
  import SecretRequestCard from '#lib/requests/SecretRequestCard.svelte';
  import { openPermissionCommands } from '#lib/requests/pending.js';
  import { clock } from '#lib/clock.js';
  import { durationMs, easing, motionScale, prefersReducedMotion } from '#lib/motion.js';
  import { probe } from '#lib/perf/probe.js';
  import type { BlockModel, BlockPage } from '#lib/stores/blocks.js';
  import type { ChatStore } from '#lib/stores/chat.svelte.js';
  import type { ConversationBookmarks } from '#lib/bookmarks/store.svelte.js';
  import { isLocalEntry, type ReadingPosition, type TimelineSource } from '#lib/stores/timeline.js';
  import AnswerCard from '#lib/timeline/AnswerCard.svelte';
  import { provideLiveArrival } from '#lib/timeline/arrival.js';
  import { dilChatContext, type DilChatDetail } from '#lib/timeline/dilGate.js';
  import ApiErrorBubble from '#lib/timeline/ApiErrorBubble.svelte';
  import { INTERRUPT_FAILED, INTERRUPT_FAILED_OUTCOME, INTERRUPT_IDLE, type InterruptControl } from '#lib/composer/interrupt.svelte.js';
  import CompactionRow from '#lib/timeline/CompactionRow.svelte';
  import ModelChangeRow from '#lib/timeline/ModelChangeRow.svelte';
  import BranchRow from '#lib/timeline/BranchRow.svelte';
  import RewindRow from '#lib/timeline/RewindRow.svelte';
  import { foldLabel, foldRewound, rewoundMark } from '#lib/timeline/rewound.js';
  import Icon from '#lib/ui/Icon.svelte';
  import EventEntry from '#lib/timeline/EventEntry.svelte';
  import RoutineReportCard from '#lib/timeline/RoutineReportCard.svelte';
  import { placeReports } from '#lib/routines/reports.js';
  import SessionMessageBubble from '#lib/timeline/SessionMessageBubble.svelte';
  import LiveLine from '#lib/timeline/LiveLine.svelte';
  import UserBubble from '#lib/timeline/UserBubble.svelte';
  import { activityLiveLine } from '#lib/timeline/present.js';
  import { leaseWaitOf } from '#lib/format/lease.js';
  import { FeedFolds } from '#lib/timeline/folds.js';
  import { currentRun, dayStart, nonLastRunCards, runSlotCommand, settledRunCards, shownInCard, tailKey, RowsCache, type Row } from '#lib/timeline/rows.js';
  import { rowIndexOfInput } from '#lib/timeline/ownerMessages.js';
  import { turnIsLive } from '#lib/composer/sendRules.js';
  import { ScrollController } from '#lib/timeline/scrollController.js';
  import { onMotionStop } from '#lib/ui/motion-stop.js';
  import { setGallerySource } from '#lib/viewer/gallery-context.js';
  import { feedEvents, listSession, memorySubject, planBefore, previousCall, setFeedCards } from '#lib/timeline/cards/context.js';
  import {
    HeightIndex,
    OUTPUT_SCROLL,
    type OutputScroll,
    captureAnchor,
    liveTailKey,
    restoreAnchor,
    rowEstimate,
    viewAnchor,
    visibleRange,
    type ViewAnchor
  } from '#lib/timeline/virtual.js';

  let {
    chat,
    onInfo,
    now = Date.now(),
    laneRoot,
    feed,
    interrupt = null,
    onOpenPlan,
    bookmarks = null,
    markable = true,
    focusReport = null,
    onBranch,
    onRewind
  }: {
    chat: ChatStore;
    /** Прерывание идущего хода: кнопка в живой строке хода. Только у ленты разговора. */
    interrupt?: InterruptControl | null;
    onInfo?: (runId: string) => void;
    now?: number;
    laneRoot?: string;
    /** Записи ветки субагента; без него лента показывает окно разговора. */
    feed?: TimelineSource;
    /** Открыть план оркестратора на месте; `false` — ссылка карточки ведёт на страницу плана. */
    onOpenPlan?: (orchestratorId: string) => boolean;
    /** Закладки разговора: переключатель в футере карточки ответа и в пузыре владельца. */
    bookmarks?: ConversationBookmarks | null;
    /** `false` — лента без закладок: копия в стороне не попадает в избранное, кнопки нет совсем. */
    markable?: boolean;
    /** Карточка рутины, к которой привела ссылка `?routine_report=`: лента прокручивается к ней и подсвечивает её. */
    focusReport?: string | null;
    /** «Ветка отсюда» с сообщения владельца; без обработчика (боковой чат, субагент) кнопки нет. */
    onBranch?: (inputId: string) => void;
    /** «Откатить сюда» с сообщения владельца; там же, где и ветка. */
    onRewind?: (inputId: string) => void;
  } = $props();
  const arrival = provideLiveArrival(untrack(() => chat));
  let seenLiveSerial = untrack(() => chat.liveArrivalSerial ?? 0);
  $effect(() => {
    const serial = chat.liveArrivalSerial ?? 0;
    if (serial === seenLiveSerial) return;
    seenLiveSerial = serial;
    // Компоненты этой волны уже смонтировались и забрали свидетельство; невидимые
    // строки не должны оживать позже при раскрытии группы или виртуализации.
    queueMicrotask(() => untrack(() => arrival.freeze()));
  });
  let host = $state<HTMLDivElement | null>(null);
  let controller = $state<ScrollController | null>(null);
  let range = $state({ start: 0, end: 0, padTop: 0, padBottom: 0 });
  let mountingHeight = $state(0);
  let foldingHeight = $state(0);
  const minimumHeight = $derived(Math.max(mountingHeight, foldingHeight));
  let foldRevision = 0;
  let phase = $state<'idle' | 'streaming' | 'done' | 'error'>('idle');
  // Страница истории в пути или ещё встаёт на место в DOM.
  let page = $state<{ navigation: number; older: boolean } | null>(null);
  const loading = $derived(page !== null && page.navigation === chat.navigation);
  let failedOlder = $state<number | null>(null);
  const olderError = $derived(failedOlder !== null && failedOlder === chat.navigation);
  let placement: (ReadingPosition & { navigation: number }) | null = null;
  let placing = $state(0);
  const ix = new HeightIndex(rowEstimate);
  const known = new SvelteMap<string, number>();
  const typical = new SvelteMap<string, number>();
  const guessed = new SvelteMap<string, number>();
  let observer: ResizeObserver | null = null;
  let previous: string[] = [];
  let previousTail = '';
  // Пока владелец читает, эта строка стоит на месте, что бы ни менялось выше и ниже неё.
  let held: ViewAnchor | null = null;
  let measuring = false;
  let queued: { key: string; height: number }[] = [];
  let displacementReady = false;
  let readyFrame = 0;
  let shiftOffset = 0;
  let shiftFrom = 0;
  let shiftStart = 0;
  let shiftDuration = 0;
  let shiftEase: (value: number) => number = (value) => value;
  let shiftFrame = 0;
  let shiftNodes = new SvelteSet<HTMLElement>();
  let lastHostWidth = 0;
  let suppressSmoothFrames = 0;
  let suppressSmoothFrame = 0;
  const folds = new FeedFolds(keepInPlace);
  const PIN_PX = 48;
  const OLDER_PAGE = 100;
  type JumpRequest = { inputId: string; seq: string; nonce: number; blockId?: string; reportId?: string };
  let highlightKey = $state<string | null>(null);
  // Прыжок в пути: окно вот-вот заменится окном вокруг цели. Страница истории для прежнего
  // окна была бы лишним запросом, а её вставка — рывком, поэтому края окна ждут постановки цели.
  let jump: number | null = null;
  const jumping = () => jump !== null && jump === chat.navigation;
  let highlightTimer: ReturnType<typeof setTimeout> | null = null;
  const JUMP_HOLD_MS = 1300;
  // Во время прыжка окно монтирует только то, что нужно у цели: иначе первый кадр
  // нового окна собирает лишние строки и становится долгой задачей.
  let overscan = $state(1.5);

  const today = $derived(dayStart(now));
  const entries = $derived(feed ? feed.entries : chat.timeline.entries);
  // Карточка разрешения живёт только в основной ленте: в ветке субагента команда остаётся.
  const requestedCommands = $derived(feed || laneRoot ? new Set<string>() : openPermissionCommands(chat.requests.items.values()));
  // Карточки DIL — только в основной ленте нормального чата с подтверждённым поддерживаемым харнессом:
  // снимок без родителя и боковой копии, а не подача ветки субагента (feed/laneRoot) и не служебный разговор облака.
  const dilChat = $derived(dilChatContext(chat.detail as DilChatDetail | null, Boolean(feed || laneRoot)));
  const hasOlder = $derived(feed ? feed.hasOlder : chat.timeline.hasOlder);
  const harness = $derived(chat.detail?.harness as { id?: string; title?: string; provider?: string } | undefined);
  const rowsCache = new RowsCache();
  const view = $derived(
    rowsCache.build(entries, { now: today, laneRoot, background: chat.backgroundFacts, harness })
  );
  const links = $derived(view.links);
  // Карточки рутин живут только в ленте разговора: у ветки субагента и чужого окна их нет.
  // Там же откаченное сворачивается в строку «Откачено…»; ветка субагента показывает свои шаги как есть.
  const folded = $derived(
    feed || laneRoot
      ? null
      : foldRewound(placeReports(view.rows, chat.routineReports.list, { hasOlder, tailDetached: chat.timeline.tailDetached }), {
          isOpen: (key) => folds.isOpen(key),
          markOf: (entry) => rewoundMark(entry, chat.rewinds),
          hiddenOf: (rewind) => chat.rewinds.items.get(rewind)?.hiddenItems ?? undefined
        })
  );
  const rows = $derived(folded ? folded.rows : view.rows);
  const windowRows = $derived(rows.slice(range.start, range.end));
  const lastInput = $derived(rows.findLast((row) => row.kind === 'input')?.key);
  /** В строке есть живой блок: она ещё растёт. */
  function isLiveRow(row: Row): boolean {
    return row.entries.some(
      (entry) => entry.kind === 'block' && (entry.block.state === 'streaming' || entry.block.state === 'stale')
    );
  }
  /**
   * Идущий хвост вне окна: его высота растёт без замеров, и низ ленты занижается.
   * Отдельный скрытый замер держит высоту честной, пока владелец читает выше.
   */
  const measuredTail = $derived.by((): Row | null => {
    const tail = rows.at(-1);
    if (!tail || !isLiveRow(tail)) return null;
    // liveTailKey смотрит только хвост: окно сдвигается на его место.
    const at = rows.length - 1;
    return liveTailKey([{ key: tail.key, live: true }], range.start - at, range.end - at) ? tail : null;
  });
  // Своё сообщение возвращает ленту к хвосту: плашка «К новым сообщениям» нужна только для чужих.
  let seenSends = untrack(() => chat.ownSends);
  $effect(() => {
    const sends = chat.ownSends;
    if (sends === seenSends) return;
    seenSends = sends;
    // Окно далеко от хвоста: к своему сообщению ведёт свежий хвост, а не низ окна.
    untrack(() => void jumpToLatest());
  });
  // Владелец у самого низа настоящего хвоста видит последние записи: хаб снимает непрочитанное.
  let shown = $state(0);
  $effect(() => {
    void shown;
    if (feed || laneRoot || !controller?.pinned || chat.timeline.tailDetached) return;
    const seq = chat.timeline.newestSeq();
    if (seq) untrack(() => chat.markRead(seq));
  });
  let seenRows: string | null = null;
  $effect(() => {
    // Сборка ключей и метка в DOM нужны только зонду: без него строка не склеивается.
    if (!probe.enabled) return;
    const next = rows.map((row) => row.key).join('\n');
    const node = host;
    if (!node || seenRows === next) return;
    seenRows = next;
    probe.count('timeline_render');
    node.setAttribute('data-renders', String(Number(node.getAttribute('data-renders') ?? '0') + 1));
  });
  const streaming = $derived(entries.some((entry) => entry.kind === 'block' && entry.block.state === 'streaming'));
  const failed = $derived(entries.some((entry) => entry.kind === 'block' && (entry.block.kind === 'error' || (entry.block.state === 'incomplete' && shownInCard(entry.block)))));
  // Карточки инструментов читают ленту через контекст: свой ли это оркестратор, прошлый список задач, события хаба.
  setFeedCards({
    get root() {
      return !laneRoot && !feed && !chat.detail?.parent_id;
    },
    get harness() {
      return harness?.provider ?? '';
    },
    previous: (block) => previousCall(entries, block),
    session: listSession,
    events: (sessionId) => feedEvents(entries, sessionId),
    requestedCommands: () => requestedCommands,
    planBefore: (block, number) => planBefore(entries, block, number),
    memorySubject: (block, id) => memorySubject(entries, block, id),
    openPlan: (orchestratorId) => onOpenPlan?.(orchestratorId) ?? false
  });
  // Просмотрщик картинок листает всю сессию: страницы берёт у разговора, а «Показать в чате» прыгает
  // тем же механизмом, что закладка или совпадение поиска. В ленте субагента прыжок ведёт адресом.
  setGallerySource({
    page: (query) => chat.images(query),
    reveal: (item) => {
      if (!feed) {
        if (item.block_id) chat.requestBlockJump(item.block_id, item.seq);
        else if (item.input_id) chat.requestJump(item.input_id, item.seq);
        return;
      }
      const params = new URLSearchParams();
      if (item.block_id) params.set('block', item.block_id);
      else if (item.input_id) params.set('input', item.input_id);
      params.set('seq', item.seq);
      // Ветка субагента не умеет прыгать по своей ленте: адрес открывает разговор на месте картинки.
      window.location.assign(`/c/${encodeURIComponent(chat.id)}?${params.toString()}`);
    }
  });
  const harnessId = $derived((chat.detail?.harness as { id?: string } | undefined)?.id ?? '');
  const permissionMode = $derived(
    (chat.settings.effective as { permission_mode?: string } | null | undefined)?.permission_mode ??
      ((chat.detail?.permission_mode as string | undefined) ?? '')
  );
  // Строка «Ход прерван»: прерывание остановило ход, а не сессию и не очередь.
  // Видна, пока новый ход не идёт: следующий ввод её сменяет. От остановленной
  // сессии отличается живой исполняеммостью.
  // Живая строка закрывает промежуток до строки эпизода: фаза агента или только что принятый запрос.
  const compactingRow = $derived(entries.some((entry) => entry.kind === 'compaction' && entry.compaction.ok === null));
  const compacting = $derived(!feed && !laneRoot && chat.compacting && !compactingRow);
  const turn = $derived(turnIsLive(chat.activity, chat.queue?.run_slot));
  // Текущий ход узнаётся по слоту очереди: до первого блока последний блок ещё принадлежит прошлому ходу.
  // Слот называет ввод (`inputs.id`), а блоки хода несут его команду: сравнивается `command_id` слота.
  const slotRun = $derived(runSlotCommand(chat.queue?.run_slot));
  // Ход, начатый самим CLI, места в очереди не занимает: его выдают блоки, созданные после начала активности.
  const turnStart = $derived.by(() => {
    const since = Date.parse(String(chat.activity?.since ?? ''));
    return Number.isFinite(since) ? since : null;
  });
  // Начало хода: снимок очереди может знать время запуска слота, иначе — начало состояния работы.
  const slotStart = $derived.by(() => {
    const slot = chat.queue?.run_slot as unknown;
    if (typeof slot !== 'object' || slot === null || !('running' in slot)) return null;
    const at = Date.parse(String((slot as { running?: { since?: unknown } }).running?.since ?? ''));
    return Number.isFinite(at) ? at : null;
  });
  const turnStartedAt = $derived(slotStart ?? turnStart);
  // Ход идёт для карточки везде, где лента нарисовала бы свою живую строку (`turnIsLive`, в том числе
  // `stalled`), а ещё при работе без фазы модели (выдача, запуск) и в ожидании владельца: там лента
  // своей строки не рисует, а карточка ход не отпускает.
  const runLive = $derived(turn || chat.activity?.state === 'working' || chat.activity?.state === 'waiting_for_user');
  // Самый новый блок хода без слота: идущий или созданный после начала активности.
  const latestRun = $derived.by(() => {
    if (slotRun) return null;
    const own = entries.findLast((entry) =>
      entry.kind === 'block' &&
      (entry.block.state === 'streaming' || (turnStart !== null && entry.block.createdAt >= turnStart))
    );
    return own?.kind === 'block' ? own.block.inputCommandId : null;
  });
  // Память хода, а не состояние: читается и пишется только внутри `activeRun`.
  let heldRun: string | null = null;
  const activeRun = $derived.by(() => {
    heldRun = currentRun(heldRun, { live: runLive, slot: slotRun, latest: latestRun });
    return heldRun;
  });
  const earlierCards = $derived(feed || laneRoot ? new Map<string, string[]>() : nonLastRunCards(rows));
  const settledCards = $derived(feed || laneRoot ? new Set<string>() : settledRunCards(rows, activeRun));
  // Живой строкой хода владеет карточка ответа, как только у текущего хода есть блок.
  const liveAnswer = $derived.by(() => {
    if (feed || laneRoot) return false;
    return rows.some((row) =>
      row.kind === 'answer' &&
      row.entries.some((entry) =>
        entry.kind === 'block' &&
        (entry.block.state === 'streaming' || (activeRun !== null && entry.block.inputCommandId === activeRun))
      )
    );
  });
  const leaseWait = $derived(feed || laneRoot ? null : leaseWaitOf(chat.activity));
  // С начала хода и до первого блока строка стоит в хвосте ленты: «Прервать» есть сразу.
  // Что агент делает сейчас по активности хаба: строка до первого блока и строка карточки, которая держит ход.
  const turnLine = $derived(feed || laneRoot || !turn ? null : activityLiveLine(chat.activity, now, turnStartedAt));
  const earlyLive = $derived(liveAnswer ? null : turnLine);

  const interruptDone = $derived.by(() => {
    if (feed || laneRoot) return false;
    const record = chat.interrupt as { status?: string; command_id?: string } | null;
    const status = record?.status;
    if (status !== 'acknowledged' && status !== 'completed') return false;
    return !turn;
  });
  // Итог прерывания живёт там же, где была живая строка, и после хода без ответа.
  const interruptOutcome = $derived.by(() => {
    if (feed || laneRoot || !interrupt || turn || interrupt.running) return null;
    if (interrupt.label === INTERRUPT_IDLE) return null;
    if (interrupt.label === INTERRUPT_FAILED) return INTERRUPT_FAILED_OUTCOME;
    return interrupt.label;
  });
  const abortText = $derived(interruptOutcome ?? (interruptDone ? 'Ход прерван' : null));

  // Оценка непромеренной строки назначается один раз: иначе каждый замер живой карточки сдвигал бы все строки выше экрана и сбивал прокрутку.
  function guess(row: Row): number {
    let height = guessed.get(row.key);
    if (height === undefined) {
      height = typical.get(row.kind) ?? rowEstimate(row.kind);
      guessed.set(row.key, height);
    }
    return height;
  }

  function layout(list: Row[], top: number, viewport: number): void {
    ix.setCount(list.length);
    list.forEach((row, index) => ix.set(index, known.get(row.key) ?? guess(row)));
    // Прижатая лента показывает хвост, где бы ни стоял scrollTop: браузер на миг поджимает его,
    // когда оценки сменяются замерами, и окно, посчитанное от поджатого места, качалось бы
    // между двумя наборами строк, а высота ленты прыгала бы вместе с ним.
    if (controller?.pinned) top = Math.max(0, ix.total() - viewport);
    // После замены окна сначала монтируем строку цели. Её точное место
    // внутри общей карточки известно только после монтажа.
    if (placement && placement.navigation === chat.navigation) {
      const index = readingRow(list, placement.key);
      if (index >= 0) top = ix.offset(index);
    }
    let next = visibleRange(ix, top, viewport, viewport * overscan);
    if (next.end - next.start > 80) {
      const focus = ix.indexAt(top + viewport / 2);
      const start = Math.max(0, Math.min(focus - 40, list.length - 80));
      const end = Math.min(list.length, start + 80);
      next = { start, end, padTop: ix.offset(start), padBottom: Math.max(0, ix.total() - ix.offset(end)) };
    }
    // Высокий ответ вытесняет сообщение владельца за край окна: последний ввод держим в DOM,
    // иначе пузырь пропадает из ленты, пока владелец читает ответ под ним.
    const lastInput = jumping() || !controller?.pinned ? -1 : list.findLastIndex((row) => row.kind === 'input');
    if (lastInput >= 0 && lastInput < next.start) {
      next = { ...next, start: lastInput, padTop: ix.offset(lastInput) };
    }
    if (range.start === next.start && range.end === next.end && range.padTop === next.padTop && range.padBottom === next.padBottom) return;
    // При возврате к низу распорка уже уменьшилась, а текст в соседних
    // карточках ещё не вставлен. Замер пузыря в этот момент поджимает
    // scrollTop, и под действующим жестом это выглядит как уход вверх.
    if (controller?.pinned && (next.padTop < range.padTop || next.padBottom < range.padBottom)) {
      mountingHeight = ix.total();
      void tick().then(() => { mountingHeight = 0; });
    }
    range = next;
  }

  function hold(): void {
    held = host && !controller?.pinned ? viewAnchor(host) : null;
  }

  setContext<OutputScroll>(OUTPUT_SCROLL, {
    get host() { return host; },
    moveBy(node, delta) {
      const row = node.closest<HTMLElement>('[data-row]');
      if (!host || !controller || !row?.dataset.key || !host.contains(row) || row.closest('.tail-measure')) return;
      scrollTo(host.scrollTop + delta);
      // У низа не меняем состав окна: удаление и возврат последнего ввода подожмут scrollTop.
      if (host.scrollHeight - host.clientHeight - host.scrollTop > PIN_PX) controller.release();
      hold();
      // Без нового размера ближайший scroll по старому индексу размонтирует раскрытую строку.
      applyHeights([{ key: row.dataset.key, height: row.getBoundingClientRect().height }]);
    }
  });

  function keepInPlace(closing: boolean, auto = false): void {
    // Прижатая лента сама держится хвоста: автоматическое сворачивание не должно отрывать её от низа.
    if (auto && controller?.pinned) return;
    controller?.release();
    hold();
    const revision = ++foldRevision;
    if (!closing || !host) {
      foldingHeight = 0;
      return;
    }
    // Если свёрнуто больше, чем осталось до низа, браузер обрежет scrollTop
    // ещё до замера. Держим прежнюю высоту до поправки: тогда в scrollTop
    // остаётся и движение руки, а сдвиг абзаца учитывается ровно один раз.
    const reading = held;
    if (reading && !foldingHeight) foldingHeight = host.firstElementChild?.getBoundingClientRect().height ?? 0;
    const navigation = chat.navigation;
    const current = () => revision === foldRevision && navigation === chat.navigation && held === reading && !jumping();
    void tick().then(async () => {
      if (revision !== foldRevision) return;
      if (current()) compensate();
      foldingHeight = 0;
      await tick();
      // Только настоящий низ после снятия запаса возвращает слежение.
      if (!current() || (!feed && chat.timeline.tailDetached)) return;
      if (!host || host.scrollHeight - host.clientHeight - host.scrollTop > PIN_PX) return;
      held = null;
      controller?.jumpToBottom();
    });
  }

  /**
   * Замеры строк ложатся пачкой: индекс строк и расклад окна считаются один раз на пачку,
   * а не на каждую строку — страница истории приносит сотню строк, а окно держит тысячи.
   */
  function applyHeights(items: { key: string; height: number }[]): void {
    if (measuring) {
      queued.push(...items);
      return;
    }
    measuring = true;
    try {
      const list = rows;
      let index: Map<string, number> | null = null;
      let changed = false;
      let moved = false;
      let tailSmoothed = false;
      for (const { key, height } of items) {
        const prev = known.get(key);
        if (prev !== undefined && Math.abs(prev - height) < 1) continue;
        if (!host || !controller) {
          known.set(key, height);
          continue;
        }
        index ??= new Map(list.map((row, at) => [row.key, at]));
        const at = index.get(key);
        if (at === undefined) {
          known.set(key, height);
          continue;
        }
        const baseline = prev ?? guess(list[at]!);
        typical.set(list[at]!.kind, height);
        known.set(key, height);
        ix.set(at, height);
        changed = true;
        if (Math.abs(height - baseline) >= 1) {
          moved = true;
          if (at === list.length - 1 && liveRow(list[at])) tailSmoothed = true;
        }
      }
      if (changed && host && controller) {
        // До смены окна: иначе новая высота вытеснит из DOM читаемую строку.
        compensate();
        layout(list, host.scrollTop, host.clientHeight || 1);
        if (moved && controller.pinned) controller.onContentChange(tailSmoothed ? 'content' : 'resize');
      }
    } finally {
      measuring = false;
      const pending = queued;
      queued = [];
      if (pending.length > 0) applyHeights(pending);
    }
  }

  function watch(): ResizeObserver {
    if (observer) return observer;
    observer = new ResizeObserver((entries) => {
      // Сначала все чтения, потом записи: расклад и прокрутка между замерами заставляли бы
      // браузер пересчитывать раскладку на каждой строке.
      const sizes: { key: string; height: number }[] = [];
      let hostResized = false;
      let spacerResized = false;
      for (const entry of entries) {
        const node = entry.target as HTMLElement;
        if (node === host) hostResized = true;
        else if (spacers.has(node)) spacerResized = true;
        else if (node.dataset.key) {
          // Размер рамки наблюдатель уже посчитал: строки не трансформируются, он равен высоте прямоугольника.
          const box = entry.borderBoxSize?.[0];
          sizes.push({ key: node.dataset.key, height: box ? box.blockSize : node.getBoundingClientRect().height });
        }
      }
      if (sizes.length > 0) applyHeights(sizes);
      if (hostResized) {
        if (host) {
          lastHostWidth = host.clientWidth;
          layout(rows, host.scrollTop, host.clientHeight || 1);
        }
        suppressSmooth();
        snapShift();
        controller?.onContentChange('resize');
      } else if (spacerResized && controller?.pinned) controller.onContentChange('resize');
    });
    return observer;
  }

  // Распорки окна и живые строки под ним меняются не замером строки: без наблюдения прижатая
  // лента не узнала бы, что после последней прокрутки к низу содержимое выросло.
  const spacers = new WeakSet<Element>();
  function spacer(node: HTMLElement): { destroy: () => void } {
    const current = watch();
    spacers.add(node);
    current.observe(node);
    return { destroy: () => current.unobserve(node) };
  }

  // Новые строки меряются одним проходом после монтажа всей пачки: замер прямо в действии
  // шёл вперемешку с правками DOM соседних строк, и каждое чтение снова считало раскладку.
  let mounted: HTMLElement[] = [];
  function measureMounted(): void {
    const nodes = mounted;
    mounted = [];
    const sizes: { key: string; height: number }[] = [];
    for (const node of nodes) {
      const key = node.dataset.key ?? '';
      const height = key && node.isConnected ? node.getBoundingClientRect().height : 0;
      if (height) sizes.push({ key, height });
    }
    if (sizes.length === 0) return;
    applyHeights(sizes);
    // Окно по новым высотам встаёт в DOM до того, как дождавшиеся монтажа читают положение строк.
    flushSync();
  }

  function measure(node: HTMLElement): { destroy: () => void } {
    const current = watch();
    current.observe(node);
    if (
      shiftOffset > 0.01 &&
      !node.closest('.tail-measure') &&
      node.matches('.row[data-row][data-key]')
    ) {
      shiftNodes.add(node);
      applyShiftNode(node, shiftOffset);
    }
    if (mounted.push(node) === 1) queueMicrotask(measureMounted);
    return {
      destroy: () => {
        current.unobserve(node);
        shiftNodes.delete(node);
        node.style.transform = '';
      }
    };
  }

  function sentinel(node: HTMLElement): { destroy: () => void } {
    const root = node.parentElement;
    const io = new IntersectionObserver((entries) => {
      if (!entries.some((entry) => entry.isIntersecting) || !host) return;
      const overflow = host.scrollHeight - host.clientHeight;
      if (controller?.pinned && overflow > PIN_PX) return;
      void pullOlder();
    }, { root });
    io.observe(node);
    return { destroy: () => io.disconnect() };
  }

  async function pullOlder(retry = false): Promise<void> {
    if (loading || !hasOlder || jumping() || (!feed && chat.restoring) || (olderError && !retry)) return;
    const navigation = chat.navigation;
    // После резкого перехода к началу событие прокрутки могло видеть
    // ещё прежние строки. К моменту повтора верх окна уже смонтирован.
    if (retry) hold();
    failedOlder = null;
    page = { navigation, older: true };
    try { await (feed ? feed.loadOlder() : chat.loadOlder()); }
    catch {
      if (navigation === chat.navigation) failedOlder = navigation;
    } finally {
      if (navigation === chat.navigation) page = null;
    }
  }

  async function pullNewer(): Promise<void> {
    if (loading || feed || jumping() || chat.restoring || !chat.timeline.tailDetached) return;
    const navigation = chat.navigation;
    page = { navigation, older: false };
    try { await chat.loadNewer(); }
    catch { /* следующая прокрутка вниз попробует снова */ }
    finally { if (navigation === chat.navigation) page = null; }
  }

  async function jumpToLatest(): Promise<void> {
    const reload = !feed && chat.timeline.tailDetached;
    if (!reload) {
      if (!feed) chat.beginNavigation?.('tail');
      held = null;
      controller?.jumpToBottom();
      return;
    }
    const pending = chat.reloadTail();
    const navigation = chat.navigation;
    jump = navigation;
    try {
      await pending;
      await tick();
      if (navigation !== chat.navigation || !host) return;
      held = null;
      controller?.jumpToBottom();
    } catch { /* Повторный переход по кнопке перечитает хвост. */ }
    finally { if (jump === navigation) jump = null; }
  }

  function captureReading(): ReadingPosition | null {
    if (!host || controller?.pinned) return null;
    const anchor = viewAnchor(host);
    if (!anchor) return null;
    const entry = entries.find((item) => item.key === anchor.key) ??
      rows.find((row) => row.key === anchor.row)?.entries[0];
    if (!entry || isLocalEntry(entry) || entry.kind === 'secret_request') return null;
    const node = rowNode(host, entry.key) ?? rowNode(host, anchor.row);
    if (!node) return null;
    return { key: entry.key, seq: entry.seq, offset: node.getBoundingClientRect().top - host.getBoundingClientRect().top };
  }

  function readingRow(list: Row[], key: string): number {
    const at = list.findIndex((row) => row.entries.some((entry) => entry.key === key));
    if (at >= 0) return at;
    const group = folded?.groupOf.get(key);
    return group ? list.findIndex((row) => row.key === group) : -1;
  }

  function restoreReading(position: ReadingPosition): void {
    const navigation = chat.navigation;
    held = null;
    controller?.release();
    placement = { ...position, navigation };
    void tick().then(() => {
      if (placement?.navigation !== navigation) return;
      placement = null;
      if (navigation !== chat.navigation || !host) return;
      const row = rows[readingRow(rows, position.key)];
      if (!row) return;
      const node = rowNode(host, position.key) ?? rowNode(host, row.key);
      if (!node) return;
      const offset = row.kind === 'rewound' ? 0 : position.offset;
      scrollTo(host.scrollTop + node.getBoundingClientRect().top - host.getBoundingClientRect().top - offset);
      hold();
      layout(rows, host.scrollTop, host.clientHeight || 1);
    });
  }

  const nextFrame = (): Promise<void> =>
    new Promise((resolve) => requestAnimationFrame(() => resolve()));

  /**
   * Окно у верхнего края подтягивает старшую страницу, у нижнего края оторванного окна — младшую.
   * `keep` ставит якорь на видимую строку перед запросом: прокрутки владельца, которая его ставит, не было.
   */
  function pageAtEdges(keep = false): void {
    if (!host) return;
    const overflow = host.scrollHeight - host.clientHeight;
    const older = host.scrollTop < PIN_PX && !(controller?.pinned && overflow > PIN_PX);
    if (!older && overflow - host.scrollTop >= host.clientHeight) return;
    if (keep && !loading && (older ? hasOlder : !feed && chat.timeline.tailDetached)) hold();
    if (older) void pullOlder();
    else void pullNewer();
  }

  /**
   * Прыжок к своему сообщению: старые блоки не монтируются, пока летим, —
   * лента заменяется окном вокруг цели, а высоты строк доводят её до верха.
   */
  async function jumpTo(request: JumpRequest): Promise<void> {
    const { blockId, reportId } = request;
    let pending: Promise<void> | undefined;
    if (reportId) chat.beginNavigation();
    else if (blockId && request.seq) pending = chat.focusAt(blockId, request.seq);
    else if (blockId) pending = chat.focusBlock(blockId);
    else pending = chat.focusMessage(request.inputId, request.seq);
    const serial = chat.navigation;
    jump = serial;
    try {
      await pending;
      if (serial !== chat.navigation || !host) return;
      await placeJump(request, serial);
    } catch { return; }
    finally {
      if (jump === serial) {
        jump = null;
        overscan = 1.5;
      }
    }
    if (serial !== chat.navigation || !host) return;
    // Края, которых прыжок не дал коснуться, проверяются один раз уже на месте;
    // пришедшая страница держит цель там, где её поставил прыжок.
    pageAtEdges(true);
  }

  /** Окно вокруг цели прыжка и доводка цели до верха; края окна в это время не листаются. */
  async function placeJump(request: JumpRequest, serial: number): Promise<void> {
    overscan = 0.1;
    held = null;
    controller?.release();
    const blockId = request.blockId;
    const reportId = request.reportId;
    // Вложенный блок не стоит строкой ленты: его место — строка верхнего предка с тем же seq.
    const blockIndex = (id: string): number => {
      const exact = rows.findIndex((row) => row.entries.some((entry) => entry.kind === 'block' && entry.block.id === id));
      if (exact >= 0 || !request.seq) return exact;
      return rows.findIndex((row) => row.entries.some((entry) => entry.seq === request.seq));
    };
    const targetIndex = (): number => (reportId ? rows.findIndex((row) => row.key === `routine:${reportId}`) : blockId ? blockIndex(blockId) : rowIndexOfInput(rows, request.inputId));
    // Цель внутри свёрнутого откаченного: без раскрытия её строки в ленте нет.
    // Вложенный блок строки не имеет: свёртку находит его место в ленте.
    const wanted =
      entries.find((entry) =>
        blockId ? entry.kind === 'block' && entry.block.id === blockId : entry.kind === 'input' && entry.input.id === request.inputId
      ) ?? entries.find((entry) => request.seq !== '' && entry.seq === request.seq);
    const group = wanted && folded?.groupOf.get(wanted.key);
    if (group) folds.show(group);
    // Кадр даёт измерить новые строки до того, как по их высотам считается место.
    await nextFrame();
    if (serial !== chat.navigation || !host) return;
    let target: Row | null = null;
    const viewport = host.clientHeight || 1;
    for (let pass = 0; pass < 8; pass++) {
      if (serial !== chat.navigation || !host) return;
      // Замена окна сжимает ленту, браузер прижимает scrollTop к низу, и держатель снова цепляется за хвост.
      controller?.release();
      const index = targetIndex();
      if (index < 0) {
        await nextFrame();
        continue;
      }
      const row = rows[index]!;
      target = row;
      const node = rowNode(host, row.key);
      if (!node) {
        layout(rows, host.scrollTop, viewport);
        const top = ix.offset(index);
        scrollTo(top);
        layout(rows, top, viewport);
        await nextFrame();
        continue;
      }
      const desired = Number.parseFloat(getComputedStyle(host).paddingTop) || 0;
      const drift = node.getBoundingClientRect().top - host.getBoundingClientRect().top - desired;
      if (Math.abs(drift) <= 2) break;
      scrollTo(host.scrollTop + drift);
      layout(rows, host.scrollTop, viewport);
      await nextFrame();
    }
    if (target && serial === chat.navigation) await markJump(target.key, serial);
  }

  async function markJump(key: string, serial: number): Promise<void> {
    if (highlightTimer) clearTimeout(highlightTimer);
    highlightKey = null;
    await tick();
    if (serial !== chat.navigation || !host) return;
    highlightKey = key;
    await tick();
    if (serial !== chat.navigation || !host) return;
    rowNode(host, key)?.querySelector<HTMLElement>('.bubble')?.focus({ preventScroll: true });
    // Подсветка живёт, пока гаснет; без движения она стоит ровным тоном столько же, сколько гасла бы.
    highlightTimer = setTimeout(() => {
      highlightKey = null;
      highlightTimer = null;
    }, durationMs('--duration-jump-glow') || JUMP_HOLD_MS);
  }

  $effect(() => {
    // Чтение держит эффект подписанным, а забор обнуляет просьбу: она одноразовая.
    void chat.jumpRequest;
    const request = untrack(() => chat.takeJumpRequest());
    if (!request) return;
    untrack(() => {
      void jumpTo(request);
    });
  });

  // Ссылка `?routine_report=` ведёт к карточке один раз за показ; закрытая или чужая карточка ничего не меняет.
  let reportedTo: string | null = null;
  $effect(() => {
    const id = focusReport;
    if (!id || reportedTo === id || !controller || !chat.detail) return;
    const present = rows.some((row) => row.key === `routine:${id}`);
    reportedTo = id;
    if (!present) return;
    untrack(() => {
      void jumpTo({ inputId: '', seq: '', nonce: 0, reportId: id });
    });
  });

  async function loadBlock(blockId: string, offset: number): Promise<BlockPage> {
    const pages = await chat.blockContent(blockId);
    let last: BlockPage | null = null;
    for await (const page of pages) {
      last = page;
      if (page.offset >= offset) return page;
    }
    if (!last) throw new Error('not_found');
    return last;
  }

  $effect(() => {
    const next = failed ? 'error' : streaming ? 'streaming' : phase === 'streaming' ? 'done' : phase;
    if (next === phase) return;
    phase = next;
    if (next === 'streaming') announce('Агент отвечает');
    else if (next === 'done') announce('Ответ завершён');
    else if (next === 'error') announce('Ошибка в ответе');
  });

  // Ключ строки у дописываемого ответа тот же. Сверяем рост с живой дельтой:
  // ни домер окна, ни перечитывание истории не означают нового текста.
  let seenStream: { block: BlockModel; length: number; serial: number } | null = null;
  $effect(() => {
    const entry = rows.at(-1)?.entries.at(-1);
    if (entry?.kind !== 'block' || entry.block.kind !== 'text' || (!feed && chat.timeline.tailDetached)) {
      seenStream = null;
      return;
    }
    const { block } = entry;
    const serial = chat.deltaSerial;
    const length = block.text.length;
    const previous = seenStream;
    seenStream = block.state === 'streaming' ? { block, length, serial } : null;
    if (previous?.block === block && previous.serial !== serial && length > previous.length) {
      untrack(() => controller?.onStreamGrowth());
    }
  });

  $effect(() => {
    void chat.deltaSerial;
    const marks = chat.deltaMarks.splice(0);
    if (marks.length === 0 || !probe.enabled) return;
    // Эффект идёт в кадре применения пакета, и текст рисуется в этом же кадре: следующий кадр наступает уже после отрисовки.
    requestAnimationFrame(() => {
      for (const at of marks) {
        const from = Date.parse(at);
        if (Number.isFinite(from)) {
          probe.record('delta_paint_ms', clock.serverNow() - from);
          probe.record('delta_paint_raw_ms', Date.now() - from);
        }
      }
    });
  });

  function contentKey(rowsKeys: string[]): string | undefined {
    return rowsKeys.find((key) => !key.startsWith('day:'));
  }

  function rowNode(el: HTMLElement, key: string): HTMLElement | undefined {
    return [...el.querySelectorAll<HTMLElement>('[data-key]')].find(
      (item) => item.dataset.key === key && !item.closest('.tail-measure')
    );
  }

  // Считаем только сдвиг содержимого. Между замерами палец мог уже
  // передвинуть ленту, даже если его scroll ещё не пришёл.
  function compensate(): void {
    if (!held || !host || !controller || controller.pinned || jumping()) return;
    if (!host.contains(held.node)) {
      const entry = rowNode(host, held.key);
      if (!entry) {
        if (rowNode(host, held.row)) hold();
        return;
      }
      held.node = entry;
      held.offset -= held.inset;
      held.inset = 0;
    }
    const top = host.scrollTop;
    const offset = held.node.getBoundingClientRect().top - host.getBoundingClientRect().top + top;
    const delta = offset - held.offset;
    if (Math.abs(delta) < 0.5) return;
    // Следующий замер или событие от собственной записи не повторит поправку.
    held.offset = offset;
    controller.ownScroll(top + delta);
  }

  function scrollTo(top: number): void {
    absorbShift();
    if (!controller) return;
    controller.ownScroll(top);
  }

  function wallNow(): number {
    return typeof performance === 'undefined' ? Date.now() : performance.now();
  }

  function applyShiftNode(node: HTMLElement, offset: number): void {
    node.style.transform =
      offset > 0.25 ? `translate3d(0, ${offset.toFixed(3)}px, 0)` : '';
  }

  function suppressSmooth(frames = 3): void {
    suppressSmoothFrames = Math.max(suppressSmoothFrames, frames);
    if (suppressSmoothFrame || typeof requestAnimationFrame === 'undefined') return;
    const step = (): void => {
      suppressSmoothFrame = 0;
      suppressSmoothFrames = Math.max(0, suppressSmoothFrames - 1);
      if (suppressSmoothFrames > 0) suppressSmoothFrame = requestAnimationFrame(step);
    };
    suppressSmoothFrame = requestAnimationFrame(step);
  }

  function liveRow(row: Row | undefined): boolean {
    if (!row || !arrival) return false;
    return row.entries.some((entry) =>
      entry.kind === 'block'
        ? arrival.touchedBlock(entry.block.id)
        : entry.kind === 'input' && arrival.touchedInput(entry.input.key)
    );
  }

  function resetShiftState(): void {
    if (shiftFrame) {
      cancelAnimationFrame(shiftFrame);
      shiftFrame = 0;
    }
    shiftOffset = 0;
    shiftFrom = 0;
    shiftDuration = 0;
  }

  function snapShift(): void {
    resetShiftState();
    for (const node of shiftNodes) {
      if (node.isConnected) applyShiftNode(node, 0);
    }
    shiftNodes.clear();
  }

  /** Прервали движение: сдвиг строк уходит в scrollTop, поэтому содержимое не прыгает. */
  function absorbShift(): void {
    const offset = shiftOffset;
    if (!(offset > 0.01) || !host || !controller) {
      snapShift();
      return;
    }
    controller.absorbShift(offset);
    resetShiftState();
    for (const node of shiftNodes) {
      if (node.isConnected) applyShiftNode(node, 0);
    }
    shiftNodes.clear();
    layout(rows, host.scrollTop, host.clientHeight || 1);
  }

  function ensureShiftFrame(): void {
    if (shiftFrame || typeof requestAnimationFrame === 'undefined') return;
    const step = (): void => {
      shiftFrame = 0;
      if (!(shiftOffset > 0.01)) {
        snapShift();
        return;
      }
      if (
        !host ||
        document.hidden ||
        prefersReducedMotion() ||
        motionScale() <= 0 ||
        !displacementReady ||
        suppressSmoothFrames > 0
      ) {
        snapShift();
        return;
      }
      const progress = shiftDuration > 0
        ? Math.min(1, Math.max(0, (wallNow() - shiftStart) / shiftDuration))
        : 1;
      if (progress >= 1) {
        snapShift();
        return;
      }
      const offset = shiftFrom * (1 - shiftEase(progress));
      shiftOffset = offset;
      for (const node of [...shiftNodes]) {
        if (!node.isConnected) {
          shiftNodes.delete(node);
          continue;
        }
        applyShiftNode(node, offset);
      }
      if (shiftNodes.size === 0) {
        snapShift();
        return;
      }
      shiftFrame = requestAnimationFrame(step);
    };
    shiftFrame = requestAnimationFrame(step);
  }

  /** Новый блок у низа: весь видимый поток едет вместе, без наезда старых строк на новые. */
  function smoothShift(delta: number): void {
    if (!(delta > 0.5) || !host || !controller) return;
    if (
      !displacementReady ||
      !controller.pinned ||
      jumping() ||
      loading ||
      placing > 0 ||
      document.hidden
    ) {
      snapShift();
      return;
    }
    const width = host.clientWidth;
    if (width !== lastHostWidth) {
      lastHostWidth = width;
      suppressSmooth();
      snapShift();
      return;
    }
    if (suppressSmoothFrames > 0) {
      snapShift();
      return;
    }
    if (prefersReducedMotion() || motionScale() <= 0) {
      snapShift();
      return;
    }
    const duration = durationMs('--duration-expand');
    if (!(duration > 0)) {
      snapShift();
      return;
    }
    const view = host.clientHeight || 0;
    if (!(view > 0)) return;
    let next = shiftOffset + delta;
    if (next > view) next = view;
    if (!(next > 0.5)) return;
    for (const node of [...shiftNodes]) if (!node.isConnected) shiftNodes.delete(node);
    for (const node of host.querySelectorAll<HTMLElement>('.row[data-row][data-key]')) {
      if (node.closest('.tail-measure')) continue;
      shiftNodes.add(node);
    }
    if (shiftNodes.size === 0) return;
    shiftOffset = next;
    shiftFrom = next;
    shiftStart = wallNow();
    shiftDuration = duration;
    shiftEase = easing('--ease-expand');
    for (const node of shiftNodes) applyShiftNode(node, next);
    ensureShiftFrame();
  }

  // До отрисовки: окно считается по индексам, и старшая страница иначе на такт сняла бы с экрана строку, которую читают.
  $effect.pre(() => {
    const list = rows;
    const el = host;
    if (!el || !controller) return;
    untrack(() => {
      const keys = list.map((row) => row.key);
      // Низ оторванного окна не хвост: следовать за ним значило бы перепрыгнуть пришедшую страницу.
      // Первый расклад открытого разговора сюда не входит: хвост возвращает монтирование.
      if (previous.length > 0 && !feed && chat.timeline.tailDetached && controller?.pinned) {
        controller.release();
        hold();
      }
      // Сверху пришла старшая страница или окно обрезано при подгрузке вниз: читаемая строка стоит на месте.
      const headMoved = previous.length > 0 && contentKey(keys) !== contentKey(previous);
      // Карточка рутины в конце тоже растит хвост: лента у низа идёт за ней.
      const last = list.at(-1);
      const tail = tailKey(list) + (last?.kind === 'report' ? `|${last.key}` : '');
      const grew = previous.length > 0 && tail !== previousTail;
      const captured = headMoved && held ? captureAnchor(ix, previous, el.scrollTop) : null;
      const anchor = captured && keys.includes(captured.key) ? captured : null;
      previous = keys;
      previousTail = tail;
      layout(list, el.scrollTop, el.clientHeight || 1);
      const target = anchor ? restoreAnchor(ix, keys, anchor) : null;
      // Оценка по индексу нужна только для монтажа окна. Даже если ключ
      // карточки не сменился, страница могла добавиться внутри неё.
      if (target !== null) layout(list, target, el.clientHeight || 1);
      const reading = held;
      if (anchor) placing += 1;
      void tick().then(() => {
        if (anchor) placing -= 1;
        if (host !== el || previous !== keys) return;
        if (reading && held === reading) {
          compensate();
          layout(list, el.scrollTop, el.clientHeight || 1);
        }
        // Свёрнутый ход может уместиться в окно: тогда старшую страницу не вызвать прокруткой.
        const room = feed ? feed.hasOlder : !laneRoot && chat.timeline.entries.length + OLDER_PAGE <= chat.timeline.maxLoaded;
        if (room && el.scrollHeight - el.clientHeight <= PIN_PX) void pullOlder();
      });
      if (grew) requestAnimationFrame(() => {
        if (host === el) controller?.onContentChange(liveRow(list.at(-1)) ? 'tail-growth' : 'resize');
      });
    });
  });

  onMount(() => {
    if (!host) return;
    const owner = chat;
    const timeline = owner.timeline;
    const reader = { capture: captureReading, restore: restoreReading };
    if (!feed && !laneRoot) timeline.reader = reader;
    const current = watch();
    current.observe(host);
    const scroller = host;
    lastHostWidth = scroller.clientWidth;
    previous = rows.map((row) => row.key);
    previousTail = tailKey(rows) + (rows.at(-1)?.kind === 'report' ? `|${rows.at(-1)!.key}` : '');
    controller = new ScrollController(scroller, {
      onFollow: (delta, reason) => {
        if (reason === 'tail-growth' || reason === 'content') smoothShift(delta);
      },
      onInterrupt: () => absorbShift()
    });
    layout(rows, scroller.scrollTop, scroller.clientHeight || 1);
    controller.jumpToBottom();
    // Тёплый разговор оставили у якоря или с обрезанным окном: открытие возвращает
    // к последним сообщениям, а не к низу прежнего окна.
    if (!feed && !laneRoot && chat.timeline.tailDetached) void jumpToLatest();
    readyFrame = requestAnimationFrame(() => {
      readyFrame = requestAnimationFrame(() => {
        readyFrame = 0;
        displacementReady = true;
      });
    });
    const onScroll = () => {
      if (!host) return;
      if (!controller?.pinned || controller?.ownerActive) absorbShift();
      // Сначала учитываем перемены над прежней строкой, затем выбираем
      // новую в том месте, куда действительно дошёл жест.
      compensate();
      hold();
      layout(rows, host.scrollTop, host.clientHeight || 1);
      pageAtEdges();
    };
    scroller.addEventListener('scroll', onScroll, { passive: true });
    const onResize = () => {
      suppressSmooth();
      snapShift();
    };
    window.addEventListener('resize', onResize);
    const stopMotion = onMotionStop(() => snapShift());
    const onVisible = () => {
      if (document.hidden) {
        arrival.freeze();
        snapShift();
      } else shown += 1;
    };
    document.addEventListener('visibilitychange', onVisible);
    return () => {
      if (timeline.reader === reader) {
        timeline.reader = undefined;
        owner.beginNavigation?.();
      }
      document.removeEventListener('visibilitychange', onVisible);
      window.removeEventListener('resize', onResize);
      stopMotion();
      if (readyFrame) cancelAnimationFrame(readyFrame);
      if (suppressSmoothFrame) cancelAnimationFrame(suppressSmoothFrame);
      snapShift();
      scroller.removeEventListener('scroll', onScroll);
      controller?.destroy();
      observer?.disconnect();
      if (highlightTimer) clearTimeout(highlightTimer);
    };
  });
</script>

<div class="feed-wrap">
  <div
    class="feed"
    bind:this={host}
    role="log"
    aria-live="off"
    aria-busy={streaming}
    data-loaded={entries.length}
    data-paging={loading || placing > 0 ? '' : undefined}
    data-pinned={controller?.pinned ? '' : undefined}
    data-rows={windowRows.length}
    data-renders="0"
  >
    <div class="flow" style:min-height={minimumHeight ? `${minimumHeight}px` : undefined}>
    <div class="sentinel" use:sentinel></div>
    <div class="pad" style:height={`${range.padTop}px`} use:spacer></div>
    {#each windowRows as row (row.key)}
      {@render feedRow(row)}
    {/each}
    <div class="pad" style:height={`${range.padBottom}px`} use:spacer></div>
    {#if earlyLive}
      <div class="row" data-row data-kind="live" data-key="live-turn" data-role="live-turn" use:spacer>
        <LiveLine phase={earlyLive.phase} tool={earlyLive.tool} startedAt={earlyLive.startedAt} {now} {interrupt} waiting={leaseWait} />
      </div>
    {/if}
    {#if compacting}
      <div class="row" data-row data-kind="compaction" data-key="compaction-live" use:spacer>
        <!-- Запрос или фаза харнесса — ещё не серверный старт: строка ждёт без счётчика. -->
        <CompactionRow compaction={{ id: 'live', trigger: 'auto', preTokens: null, ok: null, createdAt: Number.NaN, finishedAt: null }} {now} />
      </div>
    {/if}
    {#if abortText}
      <div class="row" data-row data-kind="interrupt" data-key="interrupt-outcome" data-role="interrupt-outcome" use:spacer>
        <p class="aborted">{abortText}</p>
      </div>
    {/if}
    {#if measuredTail}
      <!-- Идущий хвост вне окна: скрытый замер держит высоту низа честной. -->
      <div class="tail-measure" aria-hidden="true" inert>{@render feedRow(measuredTail)}</div>
    {/if}
    {#if rows.length === 0 && !navigator.onLine}<p class="day">История недоступна без связи</p>
    {:else if rows.length === 0 && !feed && !chat.detail}
      <!-- Пока снимок не пришёл, лента показывает заготовку, как шапка, а не пустоту. -->
      <div class="loading" data-feed-loading aria-hidden="true"><span class="skeleton" style:width="var(--bar-74)"></span><span class="skeleton" style:width="var(--bar-56)"></span><span class="skeleton" style:width="var(--bar-81)"></span></div>
    {:else if rows.length === 0 && !feed && !compacting && !earlyLive && !abortText && chat.requests.items.size === 0}
      <p class="empty" data-feed-empty>Сообщений пока нет. Напишите агенту задачу</p>
    {/if}
    </div>
  </div>
  {#if loading && page?.older}
    <div class="history-status" role="status">Загружаю историю…</div>
  {:else if olderError}
    <div class="history-status">
      <span role="alert">Не удалось загрузить историю</span>
      <button type="button" onclick={() => void pullOlder(true)}>Повторить загрузку</button>
    </div>
  {/if}
  {#if controller && (!controller.pinned || (!feed && chat.timeline.tailDetached))}
    <button type="button" class="jump" onclick={() => void jumpToLatest()}>
      {controller.showJump && (feed || !chat.timeline.tailDetached) ? 'К новым сообщениям' : 'К последним сообщениям'}
    </button>
  {/if}
  {#snippet feedRow(row: Row)}
    {@const first = row.entries[0]}
    {@const dimmed = folded?.dimmed.has(row.key) === true}
    <div class="row" data-row data-kind={row.kind} data-key={row.key} data-rewound={dimmed ? '' : undefined} data-jump={(row.kind === 'answer' || row.kind === 'event' || row.kind === 'report') && row.key === highlightKey ? '' : undefined} use:measure>
      {#if row.kind === 'rewound' && row.fold}
        <button type="button" class="rewound-toggle" aria-expanded={row.fold.open} onclick={() => folds.toggle(row.key)}>
          <Icon name="undo" />{foldLabel(row.fold.count)} · {row.fold.open ? 'скрыть' : 'показать'}
        </button>
      {:else if row.kind === 'rewind' && first?.kind === 'rewind'}
        <RewindRow rewind={first.rewind} {chat} readonly={dimmed} open={folds.isOpen(row.key)} onToggle={() => folds.toggle(row.key)} />
      {:else if row.kind === 'day'}
        <p class="day">{row.label}</p>
      {:else if row.kind === 'input' && row.entries[0]?.kind === 'input'}
        {#if row.entries[0].input.origin?.kind === 'message' || row.entries[0].input.origin?.kind === 'spawn'}
          <SessionMessageBubble input={row.entries[0].input} bookmarks={dimmed ? null : bookmarks} />
        {:else}
          <UserBubble input={row.entries[0].input} {chat} agentWorking={streaming && row.key === lastInput} highlight={row.key === highlightKey} {bookmarks} {markable} {onBranch} {onRewind} prefaceOpen={folds.isOpen(row.key)} onTogglePreface={() => folds.toggle(row.key)} />
        {/if}
      {:else if row.kind === 'event' && row.entries[0]?.kind === 'input'}
        <EventEntry input={row.entries[0].input} conversationId={chat.id} open={folds.isOpen(row.key)} onToggle={() => folds.toggle(row.key)} />
      {:else if row.kind === 'system' && row.entries[0]?.kind === 'block'}
        <ApiErrorBubble
          block={row.entries[0].block}
          {harness}
          bookmarks={dimmed ? null : bookmarks}
          open={folds.isOpen(row.key)}
          onToggle={() => folds.toggle(row.key)}
        />
      {:else if row.kind === 'request' && first?.kind === 'secret_request'}
        <SecretRequestCard
          view={first.view}
          onAnswer={async (body) => {
            await chat.answerSecretRequest(first.view.id, body);
          }}
          onRevoke={async () => {
            await chat.revokeSecretRequest(first.view.id);
          }}
        />
      {:else if row.kind === 'request' && first?.kind === 'request'}
        <RequestCard request={first.request} onDecision={async () => undefined} {harnessId} {permissionMode} {now} open={folds.isOpen(row.key)} onToggle={() => folds.toggle(row.key)} />
      {:else if row.kind === 'answer'}
        <AnswerCard cardKey={row.key} {laneRoot} entries={row.entries} {folds} {links} {harness} {activeRun} {turnLine} settled={settledCards.has(row.key)} notLast={earlierCards.has(row.key)} conversationId={chat.id} {now} {onInfo} costs={laneRoot ? null : chat.runCosts} load={loadBlock} interrupt={feed || laneRoot ? null : interrupt} {leaseWait} {bookmarks} markable={markable && !dimmed} dilEnabled={dilChat && !dimmed} suggestions={feed || laneRoot ? null : chat.inlineProjections} liveSuggestionBlock={feed || laneRoot ? null : chat.inlineOfferBlock} />
      {:else if row.kind === 'report' && row.report}
        <RoutineReportCard report={row.report} onDismissed={(id) => chat.routineReports.dismiss(id)} />
      {:else if row.kind === 'compaction' && row.entries[0]?.kind === 'compaction'}
        <CompactionRow compaction={row.entries[0].compaction} {now} />
      {:else if row.kind === 'model_change' && row.entries[0]?.kind === 'model_change'}
        <ModelChangeRow change={row.entries[0].change} />
      {:else if row.kind === 'branch' && row.entries[0]?.kind === 'branch'}
        <BranchRow branch={row.entries[0].branch} />
      {/if}
    </div>
  {/snippet}
</div>

<style>
  .loading { display: flex; flex-direction: column; gap: var(--s6); padding: var(--s8) var(--s6); }
  .empty { margin: auto var(--s0); padding: var(--s8) var(--s6); color: var(--muted); font-size: var(--fs-meta); text-align: center; }
  .feed-wrap { position: relative; flex: 1; min-height: 0; display: flex; container-type: inline-size; }
  .feed { overflow: auto; overflow-anchor: none; scrollbar-gutter: stable; flex: 1; min-width: 0; padding-inline: max(var(--gutter), calc((100% - var(--feed-max)) / 2 + var(--gutter))); padding-block: var(--s6); mask-image: linear-gradient(to bottom, var(--transparent), var(--text) var(--s6), var(--text) calc(100% - var(--s6)), var(--transparent)); }
  .feed :global(*) { overflow-anchor: none; }
  /* Сдвиг строк при исчезновении/появлении у низа обрезается границей потока, а не раздувает scrollHeight. */
  .flow { overflow: clip; }
  /* Карточка запроса в ленте не ограничена по высоте, но остаётся скроллером с contain для
     случая у поля ввода. Chrome держит касание в таком скроллере, даже когда прокручивать
     нечего: карточка во весь экран запирала ленту. В ленте жест уходит в саму ленту. */
  .feed :global(.card-root), .feed :global(.secret-request-card) { overscroll-behavior: auto; }
  .row { padding-top: var(--s3); }
  /* Откаченное читается, но не путается с идущим разговором. */
  .row[data-rewound] { opacity: var(--opacity-dim); }
  .rewound-toggle { display: flex; align-items: center; justify-content: center; gap: var(--s3); width: 100%; min-height: var(--target); border: var(--s0); border-radius: var(--radius-card); background: var(--transparent); color: var(--muted); font-size: var(--fs-sm); }
  .rewound-toggle :global(svg) { flex: none; width: var(--icon-small); height: var(--icon-small); }
  .row[data-kind='input'] { padding-top: var(--s8); }
  /* Карточка ответа, к которой привела ссылка «Отчёт», вспыхивает и гаснет, как своё сообщение после прыжка. */
  .row[data-jump] { border-radius: var(--radius-card); animation: answer-jump var(--duration-jump-glow) var(--ease-jump-glow) both; }
  @keyframes answer-jump {
    0%, 15% { background-color: var(--accent-soft); }
    100% { background-color: var(--transparent); }
  }
  @media (prefers-reduced-motion: reduce) { .row[data-jump] { animation: none; background-color: var(--accent-soft); } }
  :global(:root[data-motion='off']) .row[data-jump] { animation: none; background-color: var(--accent-soft); }
  .row:first-of-type { padding-top: var(--s0); }
  /* Скрытый замер идущего хвоста: места не занимает, но ширина и раскладка как у строк. */
  .tail-measure { height: 0; overflow: hidden; visibility: hidden; }
  .tail-measure .row { padding-top: var(--s3); }
  .day { margin: 0; padding-block: var(--s4) var(--s0); color: var(--muted); font-size: var(--fs-sm); text-align: center; }
  .aborted { margin: 0; padding-block: var(--s4) var(--s0); color: var(--warning); font-size: var(--fs-sm); text-align: center; }
  .history-status { position: absolute; top: var(--s4); left: 50%; translate: -50%; width: max-content; max-width: 100%; padding: var(--s3) var(--s6); border-radius: var(--radius-card); background: var(--surface); color: var(--text); font-size: var(--fs-meta); text-align: center; }
  .history-status button { display: block; margin-inline: auto; min-height: var(--target); padding-inline: var(--s6); color: var(--accent); }
  .jump { position: absolute; bottom: var(--s4); left: 50%; translate: -50%; min-height: var(--target); padding-inline: var(--s8); border-radius: var(--radius-pill); background: var(--accent); color: var(--accent-ink); font-size: var(--fs-meta); white-space: nowrap; }
</style>
