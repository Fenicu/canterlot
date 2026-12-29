<script lang="ts">
  import { onMount, tick, untrack } from 'svelte';
  import { canSendNow } from '#lib/api/gate.js';
  import { loadConfig } from '#lib/api/config.js';
  import { getAttachment, getConversationDraft, insertInlineSuggestion, putConversationDraft } from '#lib/api/client.js';
  import { ApiError } from '#lib/api/http.js';
  import { DraftConflict, type DraftRecord } from '#lib/drafts/sync.js';
  import { clock } from '#lib/clock.js';
  import { ticker } from '#lib/ticker.svelte.js';
  import AttachmentTray from '#lib/composer/AttachmentTray.svelte';
  import ContextIndicator from '#lib/composer/ContextIndicator.svelte';
  import DictationPanel from '#lib/composer/DictationPanel.svelte';
  import { filesFromPayload, hasFileDrag } from '#lib/composer/intake.js';
  import { launch } from '#lib/composer/launch.js';
  import { ComposerModel, EMPTY_DRAFT_REASON, type Limits } from '#lib/composer/model.svelte.js';
  import { compactPhonePlaceholder, composerPlaceholder, sendActionLabel } from '#lib/composer/copy.js';
  import { restingCompact } from '#lib/composer/resting.js';
  import { pane } from '#lib/shell/pane.svelte.js';
  import { takeAttachmentNotice } from '#lib/composer/attachmentNotice.js';
  import { imageSize } from '#lib/composer/imageEdit/decode.js';
  import { getEnterPref } from '#lib/composer/prefs.js';
  import { insertDictated, type DraftAnchor } from '#lib/dictation/insertion.js';
  import { insertSnippet } from '#lib/snippets/insert.js';
  import { createDictationSession } from '#lib/dictation/live.js';
  import type { DictationSession, DictationView } from '#lib/dictation/session.js';
  import { dictationStatus } from '#lib/dictation/status.svelte.js';
  import { warmDictationIfAvailable } from '#lib/dictation/warm.js';
  import { dictationEnabled } from '#lib/screens/settings/preferences.js';
  import { bindComposerRestore } from '#lib/composer/restore.js';
  import { bindReturned } from '#lib/composer/returned.js';
  import { decideEnter, isTouchPrimary, turnIsLive } from '#lib/composer/sendRules.js';
  import { steerSupported } from '#lib/timeline/QueueActions.js';
  import { acceptsWithTab, visibleSuggestion } from '#lib/composer/suggestion.js';
  import { insertBody, isInlineHarness, validateInserted } from '#lib/composer/inlineSuggestion.js';
  import { getRuntime } from '#lib/app/runtime.js';
  import { dilSession } from '#lib/timeline/dilContext.js';
  import { dilChatContext, type DilChatDetail } from '#lib/timeline/dilGate.js';
  import { bindCompactExecution } from '#lib/screens/chat/controls.js';
  import { sessionUploads } from '#lib/screens/chat/open.js';
  import type { ChatStore, InlineLive } from '#lib/stores/chat.svelte.js';
  import SlashPicker from '#lib/composer/SlashPicker.svelte';
  import { filterSlashCatalog, insertSlash, slashQuery, type SlashItem } from '#lib/composer/slash.js';
  import Icon from '#lib/ui/Icon.svelte';
  import IconButton from '#lib/ui/IconButton.svelte';
  import { probe } from '#lib/perf/probe.js';
  import type { Component } from 'svelte';

  // `hint` — подсказка пустого поля, когда у ленты свой адресат (вопрос в стороне).
  // `compactPhone` — покой одной строкой только в телефонной раскладке основного чата;
  // боковая копия передаёт false и всегда стоит развёрнутой.
  // `holdExpanded` — нажатие по нижнему ряду поверх поля ещё не отпущено: покой ждёт,
  // иначе ряд уезжает из-под пальца до клика (см. ChatScreen).
  let { chat, onside, hint, sideHint = null, compactPhone = true, holdExpanded = false }: { chat: ChatStore; onside?: (question: string) => boolean | void; hint?: string; sideHint?: string | null; compactPhone?: boolean; holdExpanded?: boolean } = $props();
  // Свой экземпляр хранилища перехватывается при монтаже (как и модель ниже):
  // родительский `{#key id}` при смене чата успевает обнулить/сменить живой проп
  // раньше teardown этого редактора, и очистки черновика/подсказки иначе читали бы
  // null или трогали уже входящий чат. Рендер по-прежнему следит за живым пропом.
  const ownChat = untrack(() => chat);
  // Сеанс карточек DIL ставит экран этого чата; боковая копия и чужие экраны его не получают.
  const dil = dilSession();
  const runtime = getRuntime();
  const uploads = sessionUploads();
  let limits = $state<Limits>({
    max_input_text_bytes: 262_144,
    queue_limit: 100,
    max_attachment_bytes: 104_857_600,
    max_attachments_per_input: 10
  });
  const model = untrack(
    () =>
      new ComposerModel({
        conversationId: ownChat.id,
        chat: ownChat,
        ops: runtime.journal,
        drafts: runtime.drafts,
        uploads,
        config: () => limits,
        canSend: () => canSendNow(),
        connection: () => runtime.connection.status,
        probe,
        serverNow: () => clock.serverNow(),
        deviceId: runtime.deviceId,
        serverDrafts: {
          get: async () => (await getConversationDraft(ownChat.id)).data,
          put: async (text, attachmentIds, baseRevision) => {
            try {
              const response = await putConversationDraft(ownChat.id, {
                text,
                attachment_ids: attachmentIds,
                base_revision: baseRevision,
                device_id: runtime.deviceId
              });
              return response.data;
            } catch (err) {
              // Старые PWA получат 409 как обычную ошибку и не воскреснут с давним текстом.
              if (err instanceof ApiError && err.code === 'draft_revision_conflict' && err.details?.draft) {
                throw new DraftConflict(err.details.draft as DraftRecord);
              }
              throw err;
            }
          }
        },
        attachmentInfo: async (id) => {
          const response = await getAttachment(id);
          return {
            id: response.data.id,
            name: response.data.name,
            size: response.data.size
          };
        },
        online: () => navigator.onLine,
        decodeImage: imageSize,
        editImage: (file) => openEditor(file)
      })
  );

  untrack(() => { model.errorMessage = takeAttachmentNotice(ownChat.id); });

  // Этот редактор — единственная привязка присоединения DIL для своего разговора:
  // живёт, пока смонтирован редактор основного чата, и снимается с него же.
  $effect(() => {
    if (!dil || dil.conversationId !== ownChat.id) return;
    if (!dilChatContext(ownChat.detail as DilChatDetail | null, false)) return;
    return dil.registerBinding({
      conversationId: ownChat.id,
      capture: () => {
        if (composing || dictationView || dictation || editorFile) return null;
        return model.dilDraftSnapshot();
      },
      generation: () => model.dilGeneration,
      tokenCurrent: (token) => model.dilDraftSnapshot() === token,
      appendSuggestion: (request) => {
        if (composing || dictationView || dictation || editorFile) return false;
        return model.appendDilSuggestion(request.preview, request.token);
      }
    });
  });

  let node = $state<HTMLTextAreaElement | null>(null);
  let file = $state<HTMLInputElement | null>(null);
  // Фокус внутри капсулы держит её развёрнутой до первого символа; нажатие, начавшееся
  // в развёрнутом виде (в капсуле или вне её), не даёт ей сложиться под пальцем до клика.
  let focusedWithin = $state(false);
  let pressing = $state(false);
  let outsidePressing = $state(false);
  let capsule = $state<HTMLDivElement | null>(null);
  let pointerActive = false;
  // Фокус поля, полученный посреди нажатия: вид раскрываем лишь после отпускания,
  // иначе перестройка уводит точку отпускания на другую кнопку и фокус теряется.
  let pendingFocus = false;
  let pressTimer = 0;
  let pressSeq = 0;
  let outsidePressTimer = 0;
  let outsidePressSeq = 0;
  let later = $state(false);
  let snippetsOpen = $state(false);
  let SnippetsSheet = $state<Component<{ open: boolean; projectKey: string; text: string; onclose: () => void; oninsert: (body: string) => void }> | null>(null);
  // Окно «Отправить позже» открывают нечасто: чанк едет только вместе с ним.
  let SendLater = $state<Component<{ open: boolean; now: () => number; blocked?: boolean; panelId: string; onclose: () => void; onpick: (at: number) => void }> | null>(null);
  // Редактор картинок открывают редко: чанк едет только по карандашу на вложении.
  let ImageEditor = $state<Component<{
    file: File;
    ondone: (edited: File) => void;
    oncancel: () => void;
  }> | null>(null);
  let editorFile = $state<File | null>(null);
  let resolveEditor: ((edited: File | null) => void) | null = null;

  $effect(() => {
    if (later && !SendLater) import('#lib/composer/SendLater.svelte').then((m) => { SendLater = m.default; });
    if (snippetsOpen && !SnippetsSheet) import('#lib/composer/SnippetsSheet.svelte').then((m) => { SnippetsSheet = m.default; });
    // Чанк редактора не загрузился (нет сети, старый кэш после выкатки): вложение остаётся как есть.
    if (editorFile && !ImageEditor) import('#lib/composer/ImageEditor.svelte').then((m) => { ImageEditor = m.default; }, () => {
      finishEditor(null);
      model.errorMessage = 'Не удалось открыть редактор: проверьте связь и повторите';
    });
  });

  function openEditor(file: File): Promise<File | null> {
    // Второе окно поверх первого не открывается: правка идёт по одному вложению.
    if (editorFile) return Promise.resolve(null);
    return new Promise((resolve) => {
      resolveEditor = resolve;
      editorFile = file;
    });
  }

  function finishEditor(edited: File | null): void {
    editorFile = null;
    const resolve = resolveEditor;
    resolveEditor = null;
    resolve?.(edited);
  }
  const projectKey = $derived((chat.detail?.workdir as string | undefined) ?? '');

  function pickSnippet(body: string): void {
    dismissUserLive();
    const start = node?.selectionStart ?? model.text.length;
    const end = node?.selectionEnd ?? model.text.length;
    const result = insertSnippet(model.text, body, start, end);
    model.text = result.text;
    model.typed();
    snippetsOpen = false;
    void tick().then(() => {
      node?.focus();
      node?.setSelectionRange(result.caret, result.caret);
    });
  }
  let composing = $state(false);
  let receiving = $state(false);
  let dictation = $state<DictationSession | null>(null);
  let dictationView = $state<DictationView | null>(null);
  let dictationAnchor = $state<DraftAnchor | null>(null);
  let dictationNotice = $state('');
  // Кнопка микрофона: служба доступна, выбор владельца включён, микрофон ещё не пропадал.
  const canDictate = $derived(
    !dictationView &&
      dictationEnabled() &&
      dictationStatus.available &&
      !dictationStatus.missing &&
      typeof navigator !== 'undefined' &&
      Boolean(navigator.mediaDevices?.getUserMedia)
  );
  const composerBusy = $derived(model.sending);
  let dropDepth = 0;
  let held = false;
  let timer = 0;
  let originX = 0;
  let originY = 0;
  const touch = isTouchPrimary();
  const reasonId = $props.id();
  const laterId = `${reasonId}-later`;
  const suggestionId = `${reasonId}-suggestion`;
  const slashId = `${reasonId}-slash`;

  const uploadsPending = $derived.by(() => {
    void ticker.now;
    return uploads
      .list(chat.id)
      .some((item) => item.phase !== 'cancelled' && item.phase !== 'failed' && item.phase !== 'ready');
  });
  // Лоток виден при любом вложении, включая неудавшееся: покой обязан уступить ему место.
  const hasAttachments = $derived.by(() => {
    void ticker.now;
    return uploads.list(chat.id).some((item) => item.phase !== 'cancelled');
  });
  // Подсказка живёт только в placeholder: в черновик и в отправку она не попадает.
  const suggestion = $derived.by(() => {
    void ticker.now;
    const tray = uploads.list(chat.id).filter((item) => item.phase !== 'cancelled' && item.phase !== 'failed');
    const slot = chat.queue.run_slot;
    return visibleSuggestion({
      suggestion: chat.promptSuggestion,
      text: model.text,
      attachments: tray.length,
      uploadsPending,
      harness: (chat.detail?.harness as { id?: string } | undefined)?.id,
      activity: chat.activity?.state,
      runSlotFree: !slot || slot === 'free'
    });
  });
  const notice = $derived.by(() => {
    void ticker.now;
    if (model.errorMessage) return model.errorMessage;
    const gate = model.gate;
    return gate.ok || gate.reason === EMPTY_DRAFT_REASON ? '' : gate.reason;
  });
  /**
   * Живое предложение следующего сообщения. Оно есть только у текущего хода,
   * в пустом синхронизированном поле без вложений, диктовки и IME; черновик всегда важнее.
   * `insert.empty_revision` — непрозрачный забор хаба, а не ревизия обычного GET.
   */
  let boundOffer = $state<{ token: number; revision: number; mutation: number } | null>(null);
  function offerConditions(live: InlineLive): boolean {
    const projection = ownChat.inlineProjections.get(live.blockId);
    if (!projection || projection.rev !== live.blockRevision || projection.text !== live.text) return false;
    const harness = (ownChat.detail?.harness as { id?: string } | undefined)?.id;
    if (!isInlineHarness(harness)) return false;
    if (model.text !== '' || composing || dictation || dictationView || editorFile) return false;
    if (hasAttachments || uploadsPending) return false;
    if (model.sending) return false;
    if (!ownChat.inlineEligible) return false;
    if (model.draftRevision === null || !model.draftIdle) return false;
    return true;
  }
  const liveOffer = $derived.by<InlineLive | null>(() => {
    const live = ownChat.inlineLive;
    const bound = boundOffer;
    if (!live || !bound || bound.token !== live.token) return null;
    if (!offerConditions(live)) return null;
    if (bound.revision !== model.draftRevision || bound.mutation !== model.draftMutation) return null;
    return live;
  });
  /**
   * Общая отображаемая фраза пустого поля: подсказка Claude и живое предложение
   * Pi/Codex/OpenCode делят placeholder, sr-only описание и сенсорную кнопку,
   * но приём у них разный и не смешивается.
   */
  const displaySuggestion = $derived(suggestion ?? liveOffer?.text ?? null);
  // Ход идёт: отправка ставит сообщение в очередь, а рядом появляется «Влить в ход».
  const turnLive = $derived(turnIsLive(chat.activity, chat.queue.run_slot));
  const harnessId = $derived((chat.detail?.harness as { id?: string } | undefined)?.id ?? '');
  const machineId = $derived((chat.detail?.machine as { id?: string } | undefined)?.id);
  const machine = $derived(machineId ? runtime.machines.items.get(machineId) : undefined);
  const canSteer = $derived(turnLive && steerSupported(harnessId));
  const goalSupported = $derived(!!(chat.detail?.harness as { goals?: boolean } | null)?.goals);

  // Каталог slash-команд берётся только у харнесса этой сессии на её машине.
  const slashCatalog = $derived.by<SlashItem[]>(() => {
    if (!machine || !harnessId) return [];
    const entry = machine.harnesses.find((item) => item.id === harnessId);
    return (entry?.catalog ?? []).map((item) => ({
      name: item.name,
      description: item.description,
      kind: item.kind,
      argument_hint: item.argument_hint
    }));
  });
  const slashQueryText = $derived(slashQuery(model.text));
  let slashDismissed = $state(false);
  let slashActive = $state(0);
  const slashItems = $derived(
    slashQueryText !== null && slashCatalog.length > 0 && !slashDismissed
      ? filterSlashCatalog(slashCatalog, slashQueryText)
      : []
  );
  const slashOpen = $derived(slashItems.length > 0);

  $effect(() => {
    void slashQueryText;
    slashDismissed = false;
    slashActive = 0;
  });

  // Подсказка живёт в placeholder, а placeholder не прокручивается: длинная подсказка уходила
  // под кнопки и резалась посреди строки. Показываем целые строки с многоточием, а полный
  // текст остаётся в описании для экранных читалок и у «Подставить».
  let fieldVersion = $state(0);
  let shownSuggestion = $state<string | null>(null);
  /** Живая подсказка Pi, Codex или OpenCode: та же фраза, что уйдёт в черновик по явному действию. */
  let acceptingOffer = $state(false);
  let offerNotice = $state('');
  let pendingOffer = $state<{
    key: string;
    offer: InlineLive;
    generation: number;
    mutation: number;
    settled: boolean;
  } | null>(null);
  /** Очередь подстановок: старая сверка после ответа не трогает новое нажатие. */
  let acceptGeneration = 0;
  // Покой возможен только в телефонной раскладке (`pane.mode`), не по одному сенсорному указателю:
  // большой сенсорный стол остаётся развёрнутым, как раньше. Тот же textarea и модель не перемонтируются —
  // компактность меняет только атрибут секции, а видимость строк переключает CSS.
  const resting = $derived(
    restingCompact({
      enabled: compactPhone && pane.mode === 'phone',
      focused: focusedWithin,
      pressing: pressing || outsidePressing,
      hasText: model.text.length > 0,
      composing,
      dictating: !!dictationView || !!dictation,
      hasAttachments,
      suggestion: !!displaySuggestion,
      slashOpen,
      snippetsOpen,
      laterOpen: later,
      editorOpen: !!editorFile,
      receiving,
      sending: model.sending,
      warning: !!notice || !!dictationNotice || !!offerNotice,
      hold: holdExpanded
    })
  );
  const placeholder = $derived(
    resting ? compactPhonePlaceholder(turnLive, hint) : composerPlaceholder(turnLive, shownSuggestion, hint)
  );

  $effect(() => {
    if (!node) return;
    const observer = new ResizeObserver(() => fieldVersion++);
    observer.observe(node);
    return () => observer.disconnect();
  });

  $effect(() => {
    void fieldVersion;
    const el = node;
    const text = displaySuggestion;
    shownSuggestion = text && el ? capToField(el, text) : text;
  });

  // Живое предложение привязывается к ревизии и поколению содержимого поля.
  // Правка, IME, вложение, чужая очистка или возврат A→B→A снимают его насовсем.
  $effect(() => {
    const mine = ownChat;
    const live = mine.inlineLive;
    void model.draftRevision;
    void model.draftMutation;
    if (!live) {
      boundOffer = null;
      return;
    }
    const ready = offerConditions(live);
    if (!ready) {
      const bound = boundOffer;
      if (
        bound &&
        bound.token === live.token &&
        (bound.revision !== model.draftRevision || bound.mutation !== model.draftMutation)
      ) {
        mine.dismissInlineLive?.();
        boundOffer = null;
      }
      return;
    }
    if (!boundOffer || boundOffer.token !== live.token) {
      boundOffer = {
        token: live.token,
        revision: model.draftRevision!,
        mutation: model.draftMutation
      };
    } else if (boundOffer.revision !== model.draftRevision || boundOffer.mutation !== model.draftMutation) {
      mine.dismissInlineLive?.();
      boundOffer = null;
    }
  });

  // Композер сам сообщает ленте, что показывает фразу: историческая подпись тогда
  // не дублирует её рядом. Снимается вместе с предложением и при уходе экрана.
  // Снимок хранилища на запуск эффекта: очистка обязана снять метку именно со
  // своего чата, а не с того, что проп укажет к моменту teardown.
  $effect(() => {
    const mine = ownChat;
    const id = liveOffer?.blockId ?? null;
    mine.inlineOfferBlock = id;
    return () => {
      if (mine.inlineOfferBlock === id) mine.inlineOfferBlock = null;
    };
  });

  // Эхо собственной подстановки может прийти раньше ответа POST: тогда успех
  // фиксируется по событию черновика своего устройства, без второго POST и без потери ввода.
  $effect(() => {
    const record = ownChat.draft;
    void ownChat.draftSerial;
    const pending = pendingOffer;
    if (!pending || pending.settled || !record) return;
    if (record.device_id !== runtime.deviceId) return;
    if (record.revision <= pending.offer.insert.empty_revision) return;
    if (record.text !== pending.offer.text) return;
    if ((record.attachment_ids ?? []).length > 0) return;
    finishAccepted(pending.key, pending.offer, record.revision, pending.mutation);
  });

  // Приглашение покоя на узком окне обрезается только с многоточием на границе знака:
  // браузер резал бы его посреди буквы («В оче»). Набранный текст это не касается.
  let fittedPlaceholder = $state('');
  $effect(() => {
    void fieldVersion;
    const el = node;
    fittedPlaceholder = resting && el ? fitOneLine(el, placeholder) : '';
  });
  const shownPlaceholder = $derived(resting && fittedPlaceholder ? fittedPlaceholder : placeholder);

  /** Одна строка в ширину поля: целиком или самая длинная часть с многоточием в конце. */
  function fitOneLine(el: HTMLTextAreaElement, text: string): string {
    const style = getComputedStyle(el);
    const width = el.clientWidth - Number.parseFloat(style.paddingLeft) - Number.parseFloat(style.paddingRight);
    if (!(width > 0) || !text) return text;
    const mirror = document.createElement('div');
    mirror.setAttribute('aria-hidden', 'true');
    mirror.style.cssText =
      `position: absolute; top: 0; left: -10000px; width: ${width}px; visibility: hidden; pointer-events: none; ` +
      `white-space: nowrap; letter-spacing: ${style.letterSpacing}; font-family: ${style.fontFamily}; font-size: ${style.fontSize}; font-weight: ${style.fontWeight};`;
    document.body.append(mirror);
    const fits = (value: string) => {
      mirror.textContent = value;
      return mirror.scrollWidth <= width + 0.5;
    };
    try {
      if (fits(text)) return text;
      let low = 0;
      let high = text.length;
      while (low < high) {
        const middle = Math.ceil((low + high) / 2);
        if (fits(`${text.slice(0, middle).trimEnd()}…`)) low = middle;
        else high = middle - 1;
      }
      return `${text.slice(0, low).trimEnd()}…`;
    } finally {
      mirror.remove();
    }
  }

  /** Обрезает подсказку по целым строкам поля: последняя видимая кончается многоточием. */
  function capToField(el: HTMLTextAreaElement, text: string): string {
    const style = getComputedStyle(el);
    const line = Number.parseFloat(style.lineHeight) || Number.parseFloat(style.fontSize) * 1.5;
    const limit = Number.parseFloat(style.maxHeight);
    const height = (Number.isFinite(limit) ? limit : el.clientHeight) -
      Number.parseFloat(style.paddingTop) -
      Number.parseFloat(style.paddingBottom);
    const lines = Math.floor(height / line);
    const width = el.clientWidth - Number.parseFloat(style.paddingLeft) - Number.parseFloat(style.paddingRight);
    if (!(width > 0) || !(lines > 0)) return text;

    const mirror = document.createElement('div');
    mirror.setAttribute('aria-hidden', 'true');
    mirror.style.cssText =
      `position: absolute; top: 0; left: -10000px; width: ${width}px; visibility: hidden; pointer-events: none; ` +
      `white-space: ${style.whiteSpace}; overflow-wrap: ${style.overflowWrap}; word-break: ${style.wordBreak}; ` +
      `letter-spacing: ${style.letterSpacing}; font-family: ${style.fontFamily}; font-size: ${style.fontSize}; ` +
      `font-weight: ${style.fontWeight}; line-height: ${style.lineHeight};`;
    document.body.append(mirror);
    const fits = (value: string) => {
      mirror.textContent = value;
      return mirror.scrollHeight <= lines * line + 0.5;
    };
    try {
      if (fits(text)) return text;
      let low = 0;
      let high = text.length;
      while (low < high) {
        const middle = Math.ceil((low + high) / 2);
        if (fits(`${text.slice(0, middle).trimEnd()}…`)) low = middle;
        else high = middle - 1;
      }
      return `${text.slice(0, low).trimEnd()}…`;
    } finally {
      mirror.remove();
    }
  }
  const fitsContent = typeof CSS !== 'undefined' && CSS.supports('field-sizing', 'content');

  $effect(() => {
    void model.text;
    if (fitsContent || !node) return;
    node.style.height = 'auto';
    node.style.height = `${node.scrollHeight}px`;
  });

  let readySignature = '';

  onMount(() => bindCompactExecution(ownChat.id, () => ownChat.execution?.execution_id));

  onMount(() => {
    const stop = bindComposerRestore((text) => {
      model.text = text;
      if (node) node.value = text;
      model.typed();
    });
    const stopReturned = bindReturned(ownChat.id, (returned) => model.takeBack(returned), () => model.empty);
    // Файл, брошенный мимо композера, не должен уводить приложение на этот файл.
    const blockDrop = (event: DragEvent) => {
      if (hasFileDrag(event.dataTransfer)) event.preventDefault();
    };
    const endDrop = () => {
      dropDepth = 0;
      receiving = false;
    };
    window.addEventListener('dragover', blockDrop);
    window.addEventListener('drop', blockDrop);
    window.addEventListener('dragend', endDrop);
    void loadConfig()
      .then((cfg) => {
        limits = cfg.limits;
      })
      .catch(() => undefined);
    const releaseTicker = ticker.retain();
    void dictationStatus.refresh().then(() => warmDictationIfAvailable());
    // Уход в фон заканчивает запись через обычный путь «Готово»: итог не теряется.
    const onVisibility = () => {
      if (document.visibilityState === 'hidden') {
        void model.flushDraft();
        dictation?.finish();
      } else {
        void dictationStatus.refresh();
      }
    };
    document.addEventListener('visibilitychange', onVisibility);
    // Отпускание и клик слушаем на окне: нажатие, отпущенное вне капсулы, клик всё равно
    // донесёт до окна; а клик по кнопке обработается раньше этого слушателя всплытия —
    // только после него `pressing` можно снимать, не сдвигая цель из-под пальца.
    const endClick = () => {
      window.clearTimeout(pressTimer);
      pressing = false;
      window.clearTimeout(outsidePressTimer);
      outsidePressSeq += 1;
      outsidePressing = false;
    };
    window.addEventListener('pointerdown', holdPressOutside, true);
    window.addEventListener('pointerup', releasePointer);
    window.addEventListener('pointercancel', cancelPointerPress);
    window.addEventListener('click', endClick);
    // Снимок мог смениться, пока грузился черновик: применяем его один раз после старта.
    const serialAtStart = ownChat.draftSerial;
    void model.startDraft(ownChat.draft ?? null).then(() => {
      if (ownChat.draftSerial !== serialAtStart) model.snapshotDraft(ownChat.draft);
    });
    return () => {
      stop();
      dictation?.dispose();
      dictation = null;
      dictationView = null;
      stopReturned();
      document.removeEventListener('visibilitychange', onVisibility);
      window.removeEventListener('pointerdown', holdPressOutside, true);
      window.removeEventListener('pointerup', releasePointer);
      window.removeEventListener('pointercancel', cancelPointerPress);
      window.removeEventListener('click', endClick);
      window.clearTimeout(pressTimer);
      window.clearTimeout(outsidePressTimer);
      window.removeEventListener('dragover', blockDrop);
      window.removeEventListener('drop', blockDrop);
      window.removeEventListener('dragend', endDrop);
      releaseTicker();
      window.clearTimeout(timer);
      void model.leaveDraft();
    };
  });

  $effect(() => {
    if (ownChat.draftSerial === 0) return;
    const record = ownChat.draft;
    // Применение черновика читает и пишет состояние модели: зависимостью эффекта оно стать не должно.
    untrack(() => model.snapshotDraft(record));
  });

  $effect(() => {
    if (model.draftApplied === 0 || !node) return;
    if (document.activeElement === node) {
      const end = node.value.length;
      node.setSelectionRange(end, end);
    }
  });

  $effect(() => {
    // Запись читает текст поля: без untrack каждое нажатие уходило бы на хаб сразу, мимо паузы.
    if (runtime.connection.status.phase === 'live') untrack(() => void model.flushDraft());
  });

  $effect(() => {
    void ticker.now;
    const signature = uploads
      .list(ownChat.id)
      .filter((item) => item.phase === 'ready' && item.attachmentId)
      .map((item) => item.attachmentId)
      .join('|');
    if (signature === readySignature) return;
    readySignature = signature;
    model.attachmentsChanged();
  });

  function acceptSuggestion() {
    dismissUserLive();
    const text = suggestion;
    if (!text) return;
    model.text = text;
    if (node) {
      node.value = text;
      node.focus();
      node.setSelectionRange(text.length, text.length);
    }
    model.typed();
  }

  /** Любое действие владельца в поле снимает живое предложение этого хода без возврата. */
  function dismissUserLive(): void {
    offerNotice = '';
    ownChat.dismissInlineLive?.();
  }

  /** Успех POST или его WS-эха: база черновика сдвигается, новые правки не затираются. */
  function finishAccepted(
    key: string,
    offer: InlineLive,
    revision: number,
    mutation: number
  ): void {
    const pending = pendingOffer;
    if (!pending || pending.key !== key || pending.settled) return;
    pendingOffer = { ...pending, settled: true };
    const applied = model.draftMutation === mutation && model.text === '';
    const adopted = model.adoptInserted(offer.text, revision, applied);
    ownChat.noteInsertFinished();
    ownChat.dismissInlineLive();
    acceptingOffer = false;
    if (pendingOffer?.key === key) pendingOffer = null;
    // Более новая чужая ревизия не даёт применить старую вставку: сверяемся, не угадываем.
    if (!adopted) void reconcileAccepted(key, mutation);
  }

  /** Авторитетная сверка после успешного, но устаревшего ответа; новое нажатие её отменяет. */
  async function reconcileAccepted(key: string, mutation: number): Promise<void> {
    const mine = acceptGeneration;
    try {
      const fresh = (await getConversationDraft(ownChat.id)).data;
      if (acceptGeneration !== mine) return;
      // Правки владельца после начала подстановки fetched-текст не затирает.
      model.reconcileDraft(fresh, model.draftMutation !== mutation);
    } catch {
      // Без связи остаётся уже принятое локальное состояние.
    }
    if (pendingOffer?.key === key) pendingOffer = null;
  }

  /**
   * Явная подстановка: один POST на одно предложение, без повторов. При
   * неопределённом исходе читаем свежий черновик; текст в POST не уходит.
   */
  async function acceptLiveOffer(): Promise<void> {
    const offer = liveOffer ?? pendingOffer?.offer ?? null;
    if (!offer || acceptingOffer) return;
    const mutation = model.draftMutation;
    const generation = ++acceptGeneration;
    acceptingOffer = true;
    offerNotice = '';
    const pending = {
      key: crypto.randomUUID(),
      offer,
      generation,
      mutation,
      settled: false
    };
    pendingOffer = pending;
    const { key } = pending;
    ownChat.noteInsertStarted();
    const body = insertBody(offer.insert, runtime.deviceId);
    try {
      const response = await insertInlineSuggestion(ownChat.id, body, crypto.randomUUID());
      const pending = pendingOffer;
      if (!pending || pending.key !== key || pending.settled) return;
      const revision = validateInserted(body, response.data);
      if (revision === null) throw new Error("invalid_insert_reply");
      finishAccepted(key, offer, revision, mutation);
    } catch (err) {
      await failAccept(key, offer, mutation, generation, err);
    }
  }

  async function failAccept(
    key: string,
    offer: InlineLive,
    mutation: number,
    generation: number,
    err: unknown
  ): Promise<void> {
    const pending = pendingOffer;
    if (!pending || pending.key !== key || pending.settled) return;
    pendingOffer = { ...pending, settled: true };
    acceptingOffer = false;
    ownChat.noteInsertFinished();
    ownChat.dismissInlineLive();
    try {
      const fresh = (await getConversationDraft(ownChat.id)).data;
      if (acceptGeneration !== generation) return;
      // Никакого вывода «это наш успех» из совпадения текста: только авторитетная сверка.
      // Счётчик правок вырос после начала подстановки — новая локальная правка важнее fetched-текста.
      model.reconcileDraft(fresh, model.draftMutation !== mutation);
    } catch {
      // Без связи локальный черновик остаётся как есть; повтор запускает только владелец.
    }
    if (pendingOffer?.key === key) pendingOffer = null;
    offerNotice =
      err instanceof ApiError && err.status === 409
        ? 'Предложение устарело: черновик уже изменился'
        : 'Не удалось подставить подсказку: проверьте черновик';
  }

  function pickSlash(item: SlashItem) {
    dismissUserLive();
    const text = insertSlash(item.name);
    model.text = text;
    if (node) {
      node.value = text;
      node.focus();
      node.setSelectionRange(text.length, text.length);
    }
    model.typed();
    void model.flushDraft();
    slashDismissed = true;
  }

  function onKey(event: KeyboardEvent) {
    // Выбор варианта ввода принадлежит IME, даже если открыто меню команд.
    if (composing || event.isComposing || event.keyCode === 229) return;
    if (slashOpen) {
      if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
        event.preventDefault();
        const step = event.key === 'ArrowDown' ? 1 : -1;
        slashActive =
          slashActive < 0 && step < 0
            ? slashItems.length - 1
            : (slashActive + step + slashItems.length) % slashItems.length;
        document.getElementById(`${slashId}-${slashActive}`)?.scrollIntoView({ block: 'nearest' });
        return;
      }
      if (event.key === 'Enter') {
        event.preventDefault();
        const chosen = slashItems[slashActive];
        if (chosen) pickSlash(chosen);
        return;
      }
      if (event.key === 'Escape') {
        event.preventDefault();
        event.stopPropagation();
        slashDismissed = true;
        return;
      }
    }
    if (suggestion && !touch && acceptsWithTab(event)) {
      event.preventDefault();
      acceptSuggestion();
      return;
    }
    if (liveOffer && !acceptingOffer && !touch && acceptsWithTab(event)) {
      event.preventDefault();
      void acceptLiveOffer();
      return;
    }
    const decision = decideEnter({
      key: event.key,
      shiftKey: event.shiftKey,
      ctrlKey: event.ctrlKey,
      metaKey: event.metaKey,
      altKey: event.altKey,
      isComposing: event.isComposing,
      keyCode: event.keyCode,
      pointer: isTouchPrimary() ? 'touch' : 'mouse',
      pref: getEnterPref()
    });
    if (decision === 'newline' || decision === 'ignore') return;
    event.preventDefault();
    if (decision === 'send_later_menu') later = true;
    else if (!sideCommand()) void model.send();
  }

  function pointerDown(event: PointerEvent) {
    event.preventDefault();
    held = false;
    originX = event.clientX;
    originY = event.clientY;
    window.clearTimeout(timer);
    timer = window.setTimeout(() => {
      held = true;
      later = true;
    }, 500);
  }

  function pointerMove(event: PointerEvent) {
    if (Math.hypot(event.clientX - originX, event.clientY - originY) > 8) window.clearTimeout(timer);
  }

  function pointerUp() {
    window.clearTimeout(timer);
  }

  /**
   * `/side` и `/side вопрос` — вход в боковой чат: текст не уходит в родителя.
   * Возвращает true, когда команда перехвачена. Хозяин отвечает `false`, если бокового чата здесь нет:
   * тогда текст остаётся в поле, а не пропадает молча.
   */
  function sideCommand(): boolean {
    if (!onside) return false;
    const match = /^\/side(?:\s+([\s\S]*))?\s*$/.exec(model.text);
    if (!match) return false;
    const question = (match[1] ?? '').trim();
    if (onside(question) === false) {
      model.errorMessage = sideHint || 'Боковой чат здесь недоступен';
      return true;
    }
    model.text = '';
    // Очистка уходит и в общий черновик: иначе сохранённое «/side …» вернулось бы при следующем открытии чата.
    model.typed();
    return true;
  }

  function sendClick(event: MouseEvent) {
    if (held) {
      held = false;
      return;
    }
    if (sideCommand()) return;
    if (model.gate.ok && !model.sending) {
      dismissUserLive();
      launch(event.currentTarget as HTMLElement | null);
    }
    void model.send();
  }

  function startDictation() {
    if (!canDictate || dictation) return;
    dismissUserLive();
    const start = node?.selectionStart ?? model.text.length;
    const end = node?.selectionEnd ?? model.text.length;
    dictationAnchor = { text: model.text, start, end };
    dictationNotice = '';
    const session = createDictationSession({
      onview: (view) => {
        dictationView = view;
        if (view.mic === 'missing') dictationStatus.hideForMissingMicrophone();
        if (view.phase === 'closed') {
          dictation = null;
          dictationView = null;
        }
      },
      oninsert: (text, notice) => void insertDictation(text, notice),
      onunavailable: () => dictationStatus.noteUnavailable()
    });
    dictation = session;
    void session.start();
  }

  // Вставка ровно одна: её решает сессия, а черновик сохраняется обычным путём поля ввода.
  async function insertDictation(text: string, notice: string) {
    dismissUserLive();
    const anchor = dictationAnchor ?? { text: model.text, start: model.text.length, end: model.text.length };
    const result = insertDictated(model.text, anchor, text);
    dictationAnchor = null;
    model.text = result.text;
    model.typed();
    void model.flushDraft();
    if (notice) dictationNotice = notice;
    // Поле ввода возвращается на место после панели: курсор ставим, когда оно уже смонтировано.
    await tick();
    if (!node) return;
    node.value = result.text;
    node.focus();
    node.setSelectionRange(result.caret, result.caret);
  }

  function cancelDictation() {
    dictation?.cancel();
    dictation = null;
    dictationView = null;
    dictationAnchor = null;
  }

  function picked() {
    if (file?.files?.length) {
      dismissUserLive();
      model.attach(file.files);
    }
    if (file) file.value = '';
  }

  function pasted(event: ClipboardEvent) {
    const files = filesFromPayload(event.clipboardData);
    if (files.length) {
      dismissUserLive();
      model.attach(files);
    }
  }

  function dragEnter(event: DragEvent) {
    if (!hasFileDrag(event.dataTransfer)) return;
    event.preventDefault();
    dismissUserLive();
    dropDepth += 1;
    receiving = true;
  }

  function dragOver(event: DragEvent) {
    if (!hasFileDrag(event.dataTransfer)) return;
    event.preventDefault();
    if (event.dataTransfer) event.dataTransfer.dropEffect = 'copy';
  }

  function dragLeave() {
    if (dropDepth === 0) return;
    dropDepth -= 1;
    if (dropDepth === 0) receiving = false;
  }

  function markSend(node: HTMLButtonElement) {
    $effect(() => {
      void ticker.now;
      node.setAttribute('aria-disabled', model.gate.ok && !model.sending ? 'false' : 'true');
    });
  }

  // Клавиатура и рост вложений меняют высоту поля: курсор в конце текста остаётся виден.
  function keepCaret(el: HTMLTextAreaElement) {
    let frame = 0;
    const atEnd = () => document.activeElement === el && (el.selectionEnd ?? 0) >= el.value.length;
    const settle = () => {
      frame = 0;
      if (atEnd()) el.scrollTop = el.scrollHeight;
    };
    const reveal = () => {
      frame = 0;
      if (!atEnd()) return;
      // Поле сначала меняет высоту, и только следующим кадром появляется новый предел прокрутки.
      el.scrollTop = el.scrollHeight;
      frame = requestAnimationFrame(settle);
    };
    const schedule = () => {
      if (!frame) frame = requestAnimationFrame(reveal);
    };
    el.addEventListener('focus', schedule);
    el.addEventListener('input', schedule);
    el.addEventListener('keyup', schedule);
    window.addEventListener('resize', schedule);
    const observer = new ResizeObserver(schedule);
    observer.observe(el);
    const view = window.visualViewport;
    view?.addEventListener('resize', schedule);
    view?.addEventListener('scroll', schedule);
    return {
      destroy() {
        if (frame) cancelAnimationFrame(frame);
        observer.disconnect();
        el.removeEventListener('focus', schedule);
        el.removeEventListener('input', schedule);
        el.removeEventListener('keyup', schedule);
        window.removeEventListener('resize', schedule);
        view?.removeEventListener('resize', schedule);
        view?.removeEventListener('scroll', schedule);
      }
    };
  }

  /**
   * Последовательность нажатия в капсуле. Покой складывается только в тишине:
   * нажатие, начавшееся развёрнутым, держит вид до клика — иначе строка уедет из-под
   * пальца раньше, чем `click` дойдёт до кнопки, и нажатие потеряется или уйдёт не туда.
   * Само нажатие покой не раскрывает: кнопки покоя остаются на месте до своего клика,
   * а касание поля раскрывает его по фокусу (поле в покое пустое, курсор не сдвигается).
   */
  function capsulePointerDown() {
    pointerActive = true;
    // Само нажатие вид не меняет: ни покоящему, ни развёрнутому. Раскрывает только настоящий
    // фокус — и то после отпускания (см. capsuleFocusIn): перестройка под пальцем уводит
    // точку отпускания на соседнюю кнопку, а в Chromium касание поля теряет фокус вовсе.
    if (!resting) {
      pressing = true;
      pressSeq += 1;
    }
  }

  /**
   * Нажатие вне капсулы (вариант ответа, кнопка карточки, лента), начавшееся в развёрнутом виде,
   * держит размер до клика: blur поля посреди касания иначе складывает капсулу и сдвигает цель.
   * В покое нажатие вид не меняет.
   */
  function holdPressOutside(event: PointerEvent) {
    if (event.isPrimary === false || event.button !== 0) return;
    if (event.target instanceof Node && capsule?.contains(event.target)) return;
    if (resting) return;
    outsidePressSeq += 1;
    window.clearTimeout(outsidePressTimer);
    outsidePressing = true;
  }

  /**
   * Отпускание нажатия. Запасной таймер здесь — только страховка, а не задержка:
   * обычный путь отпускает `pressing` оконный клик после обработчика кнопки, отмена жеста —
   * сразу; таймер в ноль срабатывает лишь когда клика не будет вовсе (отпущено вне окна,
   * клик подавлен) и не даёт виду остаться развёрнутым навсегда. Номер нажатия не даёт
   * старому таймеру снять защиту нового нажатия.
   */
  function releasePointer() {
    pointerActive = false;
    if (pendingFocus) {
      pendingFocus = false;
      focusedWithin = true;
    }
    // Внешнее нажатие ждёт совместимый click: на сенсорном Chromium он приходит после
    // отпускания отдельной задачей. Запасной таймер нужен только если клика не будет вовсе.
    if (outsidePressing) {
      const seq = outsidePressSeq;
      window.clearTimeout(outsidePressTimer);
      outsidePressTimer = window.setTimeout(() => {
        if (outsidePressSeq === seq) outsidePressing = false;
      }, 250);
    }
    if (!pressing) return;
    const seq = pressSeq;
    window.clearTimeout(pressTimer);
    pressTimer = window.setTimeout(() => {
      if (pressSeq === seq) pressing = false;
    }, 0);
  }

  function cancelPointerPress() {
    pointerActive = false;
    // Отменённое нажатие фокусом не считается: раскрываем лишь если фокус успел случиться.
    if (pendingFocus) {
      pendingFocus = false;
      focusedWithin = true;
    }
    pressing = false;
    window.clearTimeout(pressTimer);
    outsidePressSeq += 1;
    window.clearTimeout(outsidePressTimer);
    outsidePressing = false;
  }

  function capsuleFocusIn(event: FocusEvent) {
    // Фокус кнопки от самого нажатия не должен раскрывать покой под пальцем:
    // раскроют последствия клика (диктовка, заготовки), а фокус с клавиатуры — сразу.
    // Фокус скрытого входа файла тоже не раскрывает: отмена выбора не должна оставлять поле развёрнутым.
    // Фокус поля посреди нажатия откладываем до отпускания (см. releasePointer).
    if (event.target === file) return;
    if (pointerActive) {
      if (event.target === node) pendingFocus = true;
      return;
    }
    focusedWithin = true;
  }

  function capsuleFocusOut(event: FocusEvent) {
    const next = event.relatedTarget;
    if (next instanceof Node && event.currentTarget instanceof Node && event.currentTarget.contains(next)) return;
    pendingFocus = false;
    focusedWithin = false;
  }

  function dropped(event: DragEvent) {
    const files = filesFromPayload(event.dataTransfer);
    dropDepth = 0;
    receiving = false;
    if (!files.length) return;
    event.preventDefault();
    dismissUserLive();
    model.attach(files);
  }
</script>

<section
  class="composer"
  data-composer
  data-compact-phone={resting ? '' : undefined}
  role="group"
  aria-label="Поле ввода"
  onfocusin={capsuleFocusIn}
  onfocusout={capsuleFocusOut}
  ondragenter={dragEnter}
  ondragover={dragOver}
  ondragleave={dragLeave}
  ondrop={dropped}
>
  {#if notice && !dictationView}
    <p class="reason" id={reasonId}>{notice}</p>
  {:else}
    <p class="sr-only" id={reasonId}>{model.gate.ok ? '' : EMPTY_DRAFT_REASON}</p>
  {/if}
  <!-- Капсула не интерактивна: обработчики только не дают ей сложиться под нажатием до клика кнопки. -->
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div
    bind:this={capsule}
    class="capsule"
    class:receiving
    class:dictating={dictationView}
    onpointerdown={capsulePointerDown}
    onpointerup={releasePointer}
    onpointercancel={cancelPointerPress}
  >
    {#if dictationView}
      <DictationPanel
        view={dictationView}
        onfinish={() => dictation?.finish()}
        oncancel={cancelDictation}
        onpartial={() => dictation?.insertPartial()}
      />
    {:else}
      {#if receiving}<p class="dropzone" aria-hidden="true">Отпустите файлы</p>{/if}
      <input bind:this={file} class="file" type="file" multiple tabindex="-1" aria-label="Выбрать файлы" onchange={picked} />
      <AttachmentTray {uploads} conversationId={chat.id} canEdit={(id) => model.canEdit(id)} onedit={(id) => void model.edit(id)} />
      <textarea
        bind:this={node}
        bind:value={model.text}
        use:keepCaret
        oninput={() => { dismissUserLive(); model.typed(); }}
        onfocus={() => warmDictationIfAvailable()}
        onblur={() => void model.flushDraft()}
        rows="1"
        enterkeyhint="enter"
        placeholder={shownPlaceholder}
        aria-label="Сообщение"
        aria-describedby={displaySuggestion ? `${reasonId} ${suggestionId}` : reasonId}
        aria-autocomplete={slashOpen ? 'list' : undefined}
        aria-controls={slashOpen ? slashId : undefined}
        aria-activedescendant={slashOpen && slashActive >= 0 ? `${slashId}-${slashActive}` : undefined}
        oncompositionstart={() => { dismissUserLive(); composing = true; }}
        oncompositionend={() => (composing = false)}
        onkeydown={onKey}
        onpaste={pasted}
      ></textarea>
      <span class="attach"><IconButton icon="attach" label="Прикрепить файл" onclick={() => file?.click()} /></span>
      {#if canDictate}
        <span class="mic"><IconButton icon="mic" label="Диктовка" inert={composerBusy} onclick={startDictation} /></span>
      {/if}
      {#if harnessId === 'pi' || !(touch && displaySuggestion)}
        {#key chat.execution?.execution_id}
          <ContextIndicator {chat} pi={harnessId === 'pi'} supported={machine?.capabilities?.includes('compact_v1') ?? false} />
        {/key}
      {/if}
      {#if goalSupported}
        <button type="button" class="goal" class:off={!model.text.trim() || model.sending}
          aria-label="Отправить как цель" title="Отправить как цель"
          onclick={() => { dismissUserLive(); void model.sendAsGoal(); }}><Icon name="rocket" /></button>
      {/if}
      {#if displaySuggestion}
        <p class="sr-only" id={suggestionId}>Подсказка: {displaySuggestion}. {touch ? 'Кнопка «Подставить» вставит её в поле' : 'Tab вставит её в поле'}</p>
      {/if}
      {#if touch && displaySuggestion}
        <button
          type="button"
          class="accept"
          data-suggestion-accept
          aria-busy={liveOffer && acceptingOffer ? true : undefined}
          onmousedown={(event) => event.preventDefault()}
          onclick={() => (liveOffer ? void acceptLiveOffer() : acceptSuggestion())}
        >{liveOffer && acceptingOffer ? 'Подставляю…' : 'Подставить'}</button>
      {/if}
      {#if !(touch && displaySuggestion)}
      <span class="tools">
        <IconButton icon="list" label="Заготовки" expanded={snippetsOpen} onclick={() => (snippetsOpen = !snippetsOpen)} />
        {#if !touch}
          <button
            type="button"
            class="clock"
            aria-label="Отправить позже"
            aria-haspopup="dialog"
            aria-expanded={later}
            aria-controls={laterId}
            onclick={() => (later = !later)}
          >
            <Icon name="clock" />
          </button>
        {/if}
      </span>
      {/if}
      {#if canSteer}
        <button
          type="button"
          class="steer"
          aria-label="Влить в ход"
          title="Влить в ход"
          use:markSend
          onmousedown={(event) => event.preventDefault()}
          onclick={() => { dismissUserLive(); void model.sendSteer(); }}
        >
          <Icon name="down" />
        </button>
      {/if}
      <button
        type="button"
        class="send press-icon"
        class:off={!model.gate.ok || model.sending}
        aria-label={sendActionLabel(turnLive)}
        title={sendActionLabel(turnLive)}
        aria-busy={model.sending}
        use:markSend
        onpointerdown={pointerDown}
        onpointermove={pointerMove}
        onpointerup={pointerUp}
        onmousedown={(event) => event.preventDefault()}
        oncontextmenu={(event) => {
          event.preventDefault();
          later = true;
        }}
        onclick={sendClick}
      >
        <Icon name="send" />
      </button>
      {/if}
  </div>
  {#if dictationNotice}<p class="notice" role="status" data-dictation-notice>{dictationNotice}</p>{/if}
  {#if offerNotice}<p class="notice" role="status">{offerNotice}</p>{/if}
  {#if !touch && !dictationView}<p class="hint">{displaySuggestion ? 'Tab: подставить подсказку · ' : ''}Enter: отправить · Shift+Enter: новая строка · Ctrl+Shift+Enter: отправить позже</p>{/if}
  {#if SnippetsSheet}
    <SnippetsSheet
      open={snippetsOpen}
      {projectKey}
      text={model.text}
      onclose={() => (snippetsOpen = false)}
      oninsert={pickSnippet}
    />
  {/if}
  {#if SendLater}
    <SendLater
      open={later}
      now={() => clock.serverNow()}
      blocked={uploadsPending}
      panelId={laterId}
      onclose={() => (later = false)}
      onpick={(at) => model.sendLater(at)}
    />
  {/if}
  <SlashPicker
    items={slashItems}
    active={slashActive}
    query={slashQueryText ?? ''}
    anchor={node}
    listId={slashId}
    onpick={pickSlash}
    onclose={() => (slashDismissed = true)}
  />
</section>

{#if ImageEditor && editorFile}
  <ImageEditor
    file={editorFile}
    ondone={(edited) => finishEditor(edited)}
    oncancel={() => finishEditor(null)}
  />
{/if}

<style>
  .composer { display: flex; flex-direction: column; gap: var(--s2); flex: none; max-height: var(--composer-limit); padding: var(--s3) var(--gutter) max(var(--s4), env(safe-area-inset-bottom)); min-width: 0; position: relative; }
  .capsule {
    display: grid;
    grid-template-columns: auto auto minmax(0, 1fr) auto auto auto auto;
    grid-template-areas: 'input input input input input input input' 'attach mic context goal clock steer send';
    align-items: center;
    gap: var(--s2);
    min-width: 0;
    min-height: 0;
    padding: var(--s1) var(--s3) var(--s3);
    border-radius: var(--radius-composer);
    background: var(--surface);
    position: relative;
  }
  .capsule.receiving { outline: var(--focus-width) dashed var(--accent); outline-offset: var(--s1); background: var(--accent-soft); }
  .dropzone { position: absolute; inset: var(--s1); z-index: 1; display: flex; align-items: center; justify-content: center; margin: 0; border-radius: var(--radius-card); background: var(--accent-soft); color: var(--text); font-size: var(--fs-meta); pointer-events: none; }
  .capsule:has(:global(.tray)) {
    grid-template-areas: 'tray tray tray tray tray tray tray' 'input input input input input input input' 'attach mic context goal clock steer send';
  }
  .capsule:has(textarea:focus-visible) { outline: var(--focus-width) solid var(--accent); outline-offset: var(--s1); }
  /* Раскрытые подробности контекста не влезают в предел поля: капсула прокручивается сама,
     иначе кнопка «Сжать контекст» уходит за нижний край окна. */
  .capsule:has(:global([data-details])) { overflow-x: hidden; overflow-y: auto; overscroll-behavior: contain; }
  textarea {
    grid-area: input;
    field-sizing: content;
    min-width: 0;
    width: 100%;
    min-height: var(--target);
    max-height: min(calc(var(--fs-input) * var(--lh-body) * 6 + var(--s5) * 2), calc(var(--composer-limit) * .5));
    /* Верхний отступ остаётся в поле: прокрученная строка не режется кромкой капсулы, а гаснет
       маской на его собственной высоте, поэтому размер поля и капсулы не меняется. */
    padding: var(--s5);
    mask-image: linear-gradient(to bottom, var(--transparent), var(--text) var(--s5));
    overflow: auto;
    resize: none;
    border: var(--s0);
    background: transparent;
    color: var(--text);
    font: inherit;
    font-size: var(--fs-input);
  }
  /* Клавиатура забрала высоту: поле показывает три строки и прокручивается внутри. */
  :global(html[data-compact]) textarea {
    max-height: calc(var(--fs-input) * var(--lh-body) * 3 + var(--s5) * 2);
  }
  textarea:focus-visible { outline: none; }
  .attach { grid-area: attach; display: inline-flex; }
  .tools { grid-area: clock; display: inline-flex; gap: var(--s2); }
  .mic { grid-area: mic; display: inline-flex; }
  .file { position: absolute; width: var(--s1); height: var(--s1); overflow: hidden; clip-path: inset(50%); }
  .goal { grid-area: goal; width: var(--target); height: var(--target); border-radius: var(--radius-round); background: var(--transparent); color: var(--secondary); }
  .goal.off { background: var(--transparent); color: var(--muted); }
  .clock, .send {
    width: var(--target);
    height: var(--target);
    min-width: var(--target);
    min-height: var(--target);
    display: inline-flex;
    align-items: center;
    justify-content: center;
    border: var(--s0);
    border-radius: var(--radius-round);
    background: var(--accent);
    color: var(--accent-ink);
  }
  .clock { grid-area: clock; background: var(--transparent); color: var(--text); }
  /* Улетающая при отправке стрелка обрезается кругом кнопки. */
  .send { grid-area: send; overflow: clip; }
  /* Вливание — второстепенное действие: узкая стрелка у самой кнопки отправки. */
  .steer {
    grid-area: steer;
    width: var(--target);
    height: var(--target);
    min-width: var(--target);
    min-height: var(--target);
    display: inline-flex;
    align-items: center;
    justify-content: center;
    margin-inline-end: calc(var(--s2) * -1);
    border: var(--s0);
    border-radius: var(--radius-round);
    background: var(--transparent);
    color: var(--secondary);
  }
  .steer :global(svg) { width: var(--icon-small); height: var(--icon-small); }
  /* Подсказка Pi оставляет индикатору целую цель касания даже рядом с микрофоном. */
  .capsule:has(.accept):has(:global(.ctx)) { column-gap: var(--s1); }
  .capsule:has(:global(.ctx)) .accept { padding-inline: var(--s2); }
  .accept { grid-area: clock; min-height: var(--target); padding-inline: var(--s5); border: var(--s0); border-radius: var(--radius-round); background: var(--raised); color: var(--text); font-size: var(--fs-meta); }
  .off { background: var(--raised); color: var(--muted); }
  .reason, .hint, .notice { margin: 0; padding-inline: var(--s5); color: var(--muted); font-size: var(--fs-sm); }
  .reason { color: var(--danger); }
  .capsule.dictating { grid-template-areas: 'dictation'; grid-template-columns: minmax(0, 1fr); padding: var(--s1); }
  /* Покой телефонной капсулы: одна строка — скрепка, поле, остаток контекста, микрофон, отправка.
     Остальное не удаляется из дерева, а убирается с глаз: фокус возвращает его на месте,
     тот же textarea и модель не перемонтируются, черновик и курсор не страдают. */
  .composer[data-compact-phone] .capsule {
    grid-template-columns: auto minmax(0, 1fr) auto auto auto;
    grid-template-areas: 'attach input context mic send';
  }
  .composer[data-compact-phone] .tools,
  .composer[data-compact-phone] .goal,
  .composer[data-compact-phone] .steer { display: none; }
  .composer[data-compact-phone] .hint { display: none; }
  /* Поле в покое пустое по определению покоя: подсказка идёт одной строкой и обрезается,
     а высота фиксирована — `field-sizing: content` иначе рос бы от длинной подсказки. */
  .composer[data-compact-phone] textarea {
    field-sizing: fixed;
    height: var(--target);
    white-space: nowrap;
    overflow: hidden;
  }
  /* Раскрытые подробности контекста в покое встают второй строкой, а не теряются под строкой ввода. */
  .composer[data-compact-phone] .capsule:has(:global([data-details])) {
    grid-template-areas: 'attach input context mic send' 'details details details details details';
  }
</style>
