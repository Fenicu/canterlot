<script lang="ts">
	import { openSearch } from '#lib/search/open.svelte.js';
	import { goto } from '$app/navigation';
	import { resolve } from '$app/paths';
	import { page } from '$app/state';
	import { onDestroy, onMount, untrack } from 'svelte';
	import { clock } from '#lib/clock.js';
	import { browserRuntime } from '#lib/app/browser.js';
	import { getRuntime, type Runtime } from '#lib/app/runtime.js';
	import { loadConfig } from '#lib/api/config.js';
	import Composer from '#lib/composer/Composer.svelte';
	import { InterruptControl } from '#lib/composer/interrupt.svelte.js';
	import { turnIsLive } from '#lib/composer/sendRules.js';
	import { executionLive, type ChatStore, type OwnerInputView } from '#lib/stores/chat.svelte.js';
	import type { ConnectionStatus } from '#lib/sync/connection.js';
	import PendingStrip from '#lib/timeline/PendingStrip.svelte';
	import { sessionBookmarks, type ConversationBookmarks } from '#lib/bookmarks/store.svelte.js';
	import type { BookmarkView } from '#lib/bookmarks/model.js';
	import Timeline from '#lib/timeline/Timeline.svelte';
	import { setDilSession } from '#lib/timeline/dilContext.js';
	import { DilSession } from '#lib/timeline/dilSession.svelte.js';
	import ChatHeader from './ChatHeader.svelte';
	import { projectSkillsEligible } from './projectSkills.js';
	import PauseCards from './PauseCards.svelte';
	import MaintenanceBanner from '#lib/maintenance/MaintenanceBanner.svelte';
	import MobileChatDock from './MobileChatDock.svelte';
	import SpawnQueueStrip from './SpawnQueueStrip.svelte';
	import PlanStrip from '#lib/screens/plan/PlanStrip.svelte';
	import RequestDock from '#lib/requests/RequestDock.svelte';
	import RequestCard from '#lib/requests/RequestCard.svelte';
	import SecretRequestCard from '#lib/requests/SecretRequestCard.svelte';
	import { isDocked } from '#lib/stores/requests.svelte.js';
	import { isSecretRequestDocked } from '#lib/requests/secretRequest.js';
	import DelegationSheet from './DelegationSheet.svelte';
	import WorktreeNotice from './WorktreeNotice.svelte';
	import ConfirmDialog from '#lib/ui/ConfirmDialog.svelte';
	import { loadLazy } from '#lib/pwa/lazy.js';
	import { ACCEPT_LABEL, acceptView, type AcceptDetail } from './accept';
	import { branchingAllowed } from './branch.js';
	import { rewindingAllowed } from './rewind.js';
	import { acceptSession, resumeSession } from './controls';
	import { continueOnRun } from './pauseCards';
	import { errorText } from '#lib/api/errors.js';
	import { fmt } from '#lib/format/ru.js';
	import SessionSheet from '#lib/screens/sessions/SessionSheet.svelte';
	import OpenCodeLoginBanner from '#lib/screens/machines/OpenCodeLoginBanner.svelte';
	import OpenCodeLoginSheet from '#lib/screens/machines/OpenCodeLoginSheet.svelte';
	import { modelOnLostProvider, opencodeAuthMark } from '#lib/screens/machines/login.js';
	import StepUpPrompt from '#lib/auth/StepUpPrompt.svelte';
	import { authApi } from '#lib/auth/api.js';
	import { managedAvailable } from './delegationNodes.js';
	import { readListPage } from '#lib/screens/sessions/listPage.js';
	import { childLive } from '#lib/screens/sessions/grouping.js';
	import { sideHint as sideHintFor } from './side.js';
	import { GO_SIDE_REFUSAL, goBindingOf } from '#lib/goBinding.js';
	import { pane } from '#lib/shell/pane.svelte.js';
	import type { ProviderLimits } from '#lib/stores/limits.js';
	import type { MachineRecord } from '#lib/stores/machines.svelte.js';
	import Sheet from '#lib/ui/Sheet.svelte';
	import type { Component } from 'svelte';

	interface MachineRef {
		id?: string;
	}

	interface ChatDetailWithMachine {
		machine?: MachineRef;
	}

	let {
		chat,
		onInfo,
		now = Date.now(),
		providers = [],
		machine = null
	}: {
		chat: ChatStore;
		onInfo?: (runId: string) => void;
		now?: number;
		providers?: ProviderLimits[];
		machine?: MachineRecord | null;
	} = $props();

	let runtime = $state<Runtime | null>(null);
	try {
		const rt = getRuntime();
		rt.machines.open();
		runtime = rt;
	} catch {
		// runtime singleton not yet created
	}

	onMount(() => {
		browserRuntime().then((rt) => {
			runtime = rt;
			rt.machines.open();
		});
		void authApi.methods().then((value) => (methods = value)).catch(() => {});
	});

	// Свой экземпляр хранилища перехватывается при монтаже: при смене ключа маршрута
	// `{#key id}` сначала успевает обнулить/сменить проп `chat` родителя, и teardown
	// исходящего экрана, читая живой проп, трогал бы null или уже входящий чат.
	// Рендер и производные по-прежнему следят за живым пропом; все очистки, эффекты
	// жизненного цикла и запоздалые колбэки работают только со снимком при монтаже.
	const ownChat = untrack(() => chat);

	// Прервать ход можно из живой строки хода и из меню сессии: у них одно состояние.
	const interrupt = untrack(() => new InterruptControl({ conversationId: ownChat.id }));

	// Локальное состояние карточек DIL живёт вместе с открытым разговором:
	// экран ставит сеанс в контекст ленты, закрытие экрана его очищает.
	const dilChatSession = untrack(() => new DilSession(ownChat.id));
	setDilSession(dilChatSession);
	onDestroy(() => {
		dilChatSession.clear();
		ownChat.markInlineVisible(false);
		ownChat.markDisconnected();
		window.clearTimeout(dockPressTimer);
	});
	// Живое предложение подсказки существует, только пока экран действительно виден:
	// скрытая вкладка и уход из чата не должны показывать его позже.
	let screenVisible = $state(false);
	onMount(() => {
		screenVisible = document.visibilityState === 'visible';
		const onVisibility = () => {
			screenVisible = document.visibilityState === 'visible';
		};
		document.addEventListener('visibilitychange', onVisibility);
		return () => document.removeEventListener('visibilitychange', onVisibility);
	});
	$effect(() => {
		ownChat.markInlineVisible(screenVisible);
	});
	$effect(() => {
		const phase = runtime?.connection.status.phase;
		if (phase === 'live') ownChat.markConnected(clock.serverNow());
		else if (phase && phase !== 'connecting') ownChat.markDisconnected();
	});
	// Историческая проекция появляется у закрытого блока и после догрузки тела:
	// чтение состояния будит эффект, но текст идёт в проверку только у финала.
	$effect(() => {
		for (const entry of ownChat.timeline.entries) {
			if (entry.kind !== 'block') continue;
			if (entry.block.state !== 'final') continue;
			void entry.block.rev;
			void entry.block.text;
		}
		ownChat.scanInlineProjections();
	});
	const turn = $derived(turnIsLive(chat.activity, chat.queue.run_slot));
	let armReset = false;
	$effect(() => {
		const status = ownChat.interrupt && typeof ownChat.interrupt.status === 'string' ? ownChat.interrupt.status : '';
		const commandId = ownChat.interrupt && typeof ownChat.interrupt.command_id === 'string' ? ownChat.interrupt.command_id : null;
		if (status) interrupt.applyStatus(status, commandId);
	});
	$effect(() => {
		// Хранилище сняло прерывание: начался новый ход, ждать итог старой команды незачем.
		if (interrupt.command && ownChat.interruptDismissed(interrupt.command)) interrupt.drop();
	});
	$effect(() => {
		if (!turn) armReset = true;
		else if (armReset && !interrupt.running) {
			armReset = false;
			interrupt.reset();
		}
	});

	// Лимиты берутся из хранилища списка на каждый рендер: копия при открытии застывала бы до выхода из чата.
	const limitProviders = $derived(providers.length > 0 ? providers : (runtime?.list.limits ?? []));
	const machineId = $derived((chat.detail as ChatDetailWithMachine | null)?.machine?.id);
	const resolvedMachine = $derived(
		machine ?? (runtime && machineId ? (runtime.machines.items.get(machineId) ?? null) : null)
	);
	const authMark = $derived(opencodeAuthMark(resolvedMachine));
	const sessionModel = $derived(
		(chat.settings.effective as { model?: string } | null | undefined)?.model ?? null
	);
	const sessionOpenCode = $derived(
		(chat.detail as { harness?: { id?: string } } | null)?.harness?.id === 'opencode' &&
			modelOnLostProvider(sessionModel)
	);
	const loginChange = $derived(machineId ? (runtime?.machines.logins.get(machineId) ?? null) : null);
	const sessionAuthFailed = $derived(
		chat.activity?.state === 'failed' &&
			(chat.activity.evidence as { reason?: string } | undefined)?.reason === 'auth_required'
	);
	// Удачный вход после падения снимает плашку упавшей сессии: продолжать её будет хаб.
	const sessionAuthHealed = $derived(
		loginChange?.state === 'complete' &&
			Date.parse(loginChange.committed_at) >=
				Date.parse((chat.activity?.since as string | undefined) ?? '0')
	);
	const loginLost = $derived(
		Boolean(machineId) &&
			sessionOpenCode &&
			(authMark.required || (sessionAuthFailed && !sessionAuthHealed))
	);
	const machineName = $derived(
		resolvedMachine?.name ??
			(chat.detail as { machine?: { name?: string } } | null)?.machine?.name ??
			'этой машине'
	);
	let loginOpen = $state(false);
	let methods = $state({ password: false, passkey: false });

	let showSettings = $state(false);
	let showDiagnostics = $state(false);
	let showDelegation = $state(false);
	let showMessages = $state(false);
	let showBookmarks = $state(false);
	let showAlarms = $state(false);
	let showNudge = $state(false);
	let showRoute = $state(false);
	let showGoal = $state(false);
	let showSheet = $state(false);
	let showSide = $state(false);
	let sideQuestion = $state('');
	let sideSerial = $state(0);
	let SideChat = $state<Component<{ parent: ChatStore; question?: string; serial?: number; now: number; onclose: () => void }> | null>(null);
	let infoRunId = $state<string | null>(null);
	// Редкие панели не входят в маршрут чата: подгружаются, когда их открывают.
	let TodoPanel = $state<Component<{ chat: ChatStore; lane?: string | null; details?: boolean }> | null>(null);
	let DockPanel = $state<Component<{ chat: ChatStore; stacked?: boolean; dock?: boolean; onclose?: () => void }> | null>(null);
	let SessionSettings = $state<Component<{ chat: ChatStore; machine?: MachineRecord | null; desktop?: boolean; onclose?: () => void }> | null>(null);
	let Diagnostics = $state<Component<{ chat: ChatStore; onclose: () => void }> | null>(null);
	let InfoSheet = $state<Component<{ chat: ChatStore; runId: string; onclose: () => void }> | null>(null);
	/** Сообщение, с которого открыт лист «Ветка отсюда». */
	let branchFrom = $state<string | null>(null);
	let BranchSheet = $state<Component<{ conversationId: string; inputId: string; sourceProfile?: string; onclose: () => void }> | null>(null);
	/** Сообщение, с которого открыт лист «Откатить сюда». */
	let rewindTo = $state<string | null>(null);
	let RewindSheet = $state<Component<{ conversationId: string; inputId: string; onclose: () => void }> | null>(null);
	let OwnerMessagesSheet = $state<Component<{ chat: ChatStore; onpick: (item: OwnerInputView) => void; onclose: () => void }> | null>(null);
	let AlarmsSheet = $state<Component<{ chat: ChatStore; onclose: () => void }> | null>(null);
	let BookmarksSheet = $state<Component<{ marks: ConversationBookmarks; now: number; onclose: () => void; onpick: (entry: BookmarkView) => void }> | null>(null);
	let NudgeSheet = $state<Component<{ chat: ChatStore; onclose: () => void }> | null>(null);
	let RouteSheet = $state<Component<{ chat: ChatStore; onclose: () => void }> | null>(null);
	let GoalSheet = $state<Component<{ chat: ChatStore; onclose: () => void }> | null>(null);
	let showSkills = $state(false);
	let ProjectSkillsSheet = $state<Component<{ chat: ChatStore; conversationId: string; connection?: ConnectionStatus; onclose: () => void }> | null>(null);
	/** Разговор, ради которого лист навыков открыли: догрузка модуля его не меняет. */
	let skillsTarget = $state<string | null>(null);
	const todos = $derived(chat.todos.lane(null));
	// Телефонная раскладка из общего состояния оболочки, не по браузеру: задачи, план и очередь
	// собираются в один ряд над полем, а подробности открываются листами по зонам этого ряда.
	const phoneLayout = $derived(pane.mode === 'phone');
	let queueOpen = $state(false);
	let todoDetailsOpen = $state(false);
	// Локальные отказы очереди приходят из её единственного экземпляра; другой разговор их не наследует.
	let queueProblem = $state<string | null>(null);
	// Нажатие по нижнему ряду поверх поля: пока палец не отпущен, поле не складывается в покой,
	// иначе потеря фокуса уводит ряд из-под точки касания до клика. Отпускание снимает удержание
	// только после клика (таймер в ноль, как у капсулы редактора), отменённый жест — сразу.
	let dockHold = $state(false);
	let dockPressSeq = 0;
	let dockPressTimer = 0;
	function dockPointerDown(): void {
		dockPressSeq += 1;
		window.clearTimeout(dockPressTimer);
		// Держать размер нужно лишь когда поле сейчас развёрнуто фокусом: в покое удержание
		// развернуло бы его и уронило ряд вверх, а с текстом поле и так не складывается.
		dockHold = document.activeElement instanceof HTMLTextAreaElement;
	}
	function dockPointerUp(): void {
		// Запасной путь, если клик так и не придёт (отпущено вне окна): основной — оконный клик ниже,
		// он приходит после обработчика зоны и только тогда снимает удержание.
		const seq = dockPressSeq;
		window.clearTimeout(dockPressTimer);
		dockPressTimer = window.setTimeout(() => {
			if (dockPressSeq === seq) dockHold = false;
		}, 250);
	}
	function dockClick(): void {
		const seq = dockPressSeq;
		window.clearTimeout(dockPressTimer);
		dockPressTimer = window.setTimeout(() => {
			if (dockPressSeq === seq) dockHold = false;
		}, 0);
	}
	function dockPointerCancel(): void {
		dockPressSeq += 1;
		window.clearTimeout(dockPressTimer);
		dockHold = false;
	}
	// Другой разговор или уход с телефонной раскладки: листы не переносятся и не всплывают сами.
	$effect(() => {
		void ownChat.id;
		showSkills = false;
		skillsTarget = null;
		queueOpen = false;
		todoDetailsOpen = false;
		queueProblem = null;
	});
	$effect(() => {
		if (!phoneLayout) {
			queueOpen = false;
			todoDetailsOpen = false;
		}
	});
	// Закладки живут, пока открыт разговор: при уходе набор снимается вместе с подпиской ленты.
	const marks = $derived(sessionBookmarks.get(chat.id));
	const bookmarkError = $derived(marks?.toggleError ?? null);
	$effect(() => {
		const id = ownChat.id;
		untrack(() => sessionBookmarks.open(id));
		return () => sessionBookmarks.close(id);
	});

	$effect(() => {
		if (showSettings && !SessionSettings) void loadLazy(() => import('./SessionSettings.svelte'), (value) => { SessionSettings = value; });
	});
	$effect(() => {
		if (showDiagnostics && !Diagnostics) void loadLazy(() => import('./Diagnostics.svelte'), (value) => { Diagnostics = value; });
	});
	$effect(() => {
		if (infoRunId && !InfoSheet) void loadLazy(() => import('./InfoSheet.svelte'), (value) => { InfoSheet = value; });
	});
	$effect(() => {
		if (branchFrom && !BranchSheet) void loadLazy(() => import('./BranchSheet.svelte'), (value) => { BranchSheet = value; });
		if (rewindTo && !RewindSheet) void loadLazy(() => import('./RewindSheet.svelte'), (value) => { RewindSheet = value; });
		if (showMessages && !OwnerMessagesSheet) void loadLazy(() => import('./OwnerMessagesSheet.svelte'), (value) => { OwnerMessagesSheet = value; });
	});
	$effect(() => {
		if (showBookmarks && !BookmarksSheet) void loadLazy(() => import('./BookmarksSheet.svelte'), (value) => { BookmarksSheet = value; });
	});
	$effect(() => {
		if (showAlarms && !AlarmsSheet) void loadLazy(() => import('./AlarmsSheet.svelte'), (value) => { AlarmsSheet = value; });
		if (showNudge && !NudgeSheet) void loadLazy(() => import('./NudgeSheet.svelte'), (value) => { NudgeSheet = value; });
		if (showRoute && !RouteSheet) void loadLazy(() => import('./RouteSheet.svelte'), (value) => { RouteSheet = value; });
		if (showGoal && !GoalSheet) void loadLazy(() => import('./GoalSheet.svelte'), (value) => { GoalSheet = value; });
		if (showSkills && !ProjectSkillsSheet) void loadLazy(() => import('./ProjectSkillsSheet.svelte'), (value) => { ProjectSkillsSheet = value; });
		if (showSide && !SideChat) void loadLazy(() => import('./SideChat.svelte'), (value) => { SideChat = value; });
	});
	$effect(() => {
		if (pane.docked && !DockPanel) void loadLazy(() => import('./DelegationPanel.svelte'), (value) => { DockPanel = value; });
	});
	// Список задач показывается не в каждом ходу: панель догружается вместе с ним.
	$effect(() => {
		if (todos && todos.items.length > 0 && !TodoPanel) void loadLazy(() => import('./TodoPanel.svelte'), (value) => { TodoPanel = value; });
	});
	const listRow = $derived(runtime?.list.items.get(chat.id) ?? null);
	const childSessions = $derived(
		runtime ? [...runtime.list.items.values()].filter((row) => row.parent_id === chat.id && !row.trashed_at && !row.side_of) : []
	);
	// Если снимок не вместил ни одного потомка, в шапке не будет входа в дерево.
	// Проверяем только открытый чат. Остальные страницы владелец открывает в дереве.
	const canHaveChildren = $derived(managedAvailable(chat));
	$effect(() => {
		const list = runtime?.list;
		if (!list?.truncated || !canHaveChildren) return;
		void list.snapshotRevision;
		const children = chat.id;
		untrack(() => {
			if (!childSessions.length) void list.loadMore({ children }, readListPage).catch(() => {});
		});
	});
	const childRunning = $derived(childSessions.filter(childLive).length);
	// Задачи плана живут в списке владельца: вкладка «План» открывается в панели делегирования.
	const hasPlan = $derived(runtime?.list.plan.has(chat.id) ?? false);
	$effect.pre(() => pane.forChat(ownChat.id));
	function openPlan(): void {
		pane.openPlan();
		if (pane.desktop) pane.open('delegation');
		else showDelegation = true;
	}
	const parentTitle = $derived.by(() => {
		const parentId = (chat.detail as AcceptDetail | null)?.parent_id;
		return parentId ? (runtime?.list.items.get(parentId)?.title ?? null) : null;
	});
	const accept = $derived(acceptView(chat.detail as AcceptDetail | null));
	const sessionHarnessId = $derived((chat.detail?.harness as { id?: string } | undefined)?.id ?? '');
	const goBinding = $derived(goBindingOf(chat.detail));
	const namedGo = $derived(goBinding.account !== null);
	// Служебный разговор облачных карточек: поле ввода обещало бы ход, который хаб запрещает.
	const systemChat = $derived(sessionHarnessId === 'cloud');
	const continuedFromAt = $derived(
		(chat.detail as { continued_from_at?: string | null } | null)?.continued_from_at ?? null
	);
	// Боковой чат предлагается там, где хаб его примет: не сама копия,
	// и у родителя уже есть нативная запись. OpenCode ждёт простоя.
	const sideIsParent = $derived(Boolean((chat.detail as { side_of?: string | null } | null)?.side_of));
	const sideHasNative = $derived(
		Boolean((chat.execution as { native_conversation_id?: string | null } | null)?.native_conversation_id) ||
			chat.turnRecorded
	);
	const sideHidden = $derived(sideIsParent || !sideHasNative);
	const sideHint = $derived(namedGo ? GO_SIDE_REFUSAL : sideHintFor(sessionHarnessId, chat.activity?.state));
	function openSide(question = '') {
		sideQuestion = question;
		sideSerial += 1;
		showSide = true;
	}
	const sessionPermissionMode = $derived(
		(chat.settings.effective as { permission_mode?: string } | null | undefined)?.permission_mode ??
			((chat.detail?.permission_mode as string | undefined) ?? '')
	);
	// Пункт навыков — только у основного живого чата Codex, Pi или OpenCode: не боковой,
	// не делегат (`spawn_depth`/`parent_id`), не только-чтение, исполнение именно работает.
	// Занятость хода пункт не прячет: занятость покажет уже лист. Выпускной
	// рубильник выключен, поэтому ни телефона, ни компьютера пункт не касается.
	const skillsEligible = $derived(
		projectSkillsEligible({
			harness: sessionHarnessId,
			sideOf: sideIsParent,
			systemChat,
			spawnDepth: Number((chat.detail as { spawn_depth?: number } | null)?.spawn_depth ?? 0),
			parentId: (chat.detail as { parent_id?: string | null } | null)?.parent_id,
			permissionMode: sessionPermissionMode,
			executionState: (chat.execution as { state?: string } | null)?.state
		})
	);
	let showAccept = $state(false);
	let acceptError = $state<string | null>(null);

	async function runAccept(force: boolean) {
		acceptError = null;
		try {
			await acceptSession(ownChat.id, { force });
		} catch (err: unknown) {
			acceptError = errorText(err, 'Не удалось принять результат');
		}
	}

	onMount(async () => {
		try {
			const runtime = await browserRuntime();
			const detail = ownChat.detail as ChatDetailWithMachine | null;
			if (!machine && detail?.machine?.id) {
				const mid = detail.machine.id;
				machine = runtime.machines.items.get(mid) ?? [...runtime.machines.items.values()][0] ?? null;
			}
			// Конфиг обновляет общий реактивный порог для полосы лимитов.
			await loadConfig();
		} catch {
			// fallback
		}
	});

	// Ссылка «Отчёт» из плана и совпадение поиска приводят к месту в ленте:
	// `/c/<id>?block=<block_id>&seq=<n>` или `?input=<input_id>&seq=<n>`; старые ссылки без seq ищут блок по страницам.
	const jumpLink = $derived.by(() => {
		const params = page.url.searchParams;
		const block = params.get('block');
		const input = params.get('input');
		const seq = params.get('seq') ?? '';
		if (block) return { key: `block:${block}:${seq}`, block, input: '', seq };
		// Ссылка строки ветки места сообщения не знает: чат находит его сам.
		if (input) return { key: `input:${input}:${seq}`, block: '', input, seq };
		return null;
	});
	// Прыжок ждёт снимка: до него ленты нет, и искать блок негде. Каждая ссылка — один раз за показ.
	let jumpedTo: string | null = null;
	$effect(() => {
		const link = jumpLink;
		if (!link || !ownChat.detail || jumpedTo === link.key) return;
		jumpedTo = link.key;
		untrack(() => {
			if (link.block) ownChat.requestBlockJump(link.block, link.seq);
			else ownChat.requestJump(link.input, link.seq);
		});
	});

	const waitingId = $props.id();
	const docked = $derived([...chat.requests.items.values()].filter(isDocked));
	// Потерянное исполнение (`owner_lost`) хаб тоже считает живым: продолжать там нечего.
	const secretSessionLive = $derived(
		executionLive(chat.execution) || (chat.execution as { state?: string } | null)?.state === 'owner_lost'
	);
	const dockedSecrets = $derived([...chat.secretRequests.items.values()].filter(isSecretRequestDocked));
	// Вопрос из активности без открытого запроса отвечать некуда: показываем его только для чтения.
	const waitingQuestion = $derived.by((): string | null => {
		const evidence = chat.activity?.evidence as Record<string, unknown> | undefined;
		if (chat.activity?.state === 'waiting_for_user' && typeof evidence?.question === 'string') {
			return evidence.question;
		}
		return null;
	});
</script>

<svelte:window onpointerup={dockPointerUp} onpointercancel={dockPointerCancel} onclick={dockClick} />

<section class="screen" data-ready data-stale={(chat.activity?.evidence as { phase?: string } | undefined)?.phase === 'no_link' ? '' : undefined}>
	<ChatHeader
		{chat}
		interrupt={turn ? interrupt : null}
		providers={limitProviders}
		{now}
		machine={resolvedMachine}
		onOpenSheet={listRow ? () => (showSheet = true) : undefined}
		onOpenSettings={() => {
			if (pane.lane) pane.open('settings');
			else showSettings = true;
		}}
		onOpenDiagnostics={() => (showDiagnostics = true)}
		onOpenDelegation={() => {
			pane.showDelegationTree();
			showDelegation = true;
		}}
		onOpenMessages={() => (showMessages = true)}
		onOpenSearch={() => openSearch('', { id: chat.id, title: (chat.detail as { title?: string } | null)?.title ?? '' })}
		onOpenSide={namedGo ? () => undefined : sideHidden ? undefined : () => openSide()}
		{sideHint}
		onOpenBookmarks={() => (showBookmarks = true)}
		bookmarkCount={marks?.count ?? 0}
		onOpenAlarms={() => (showAlarms = true)}
		onOpenNudge={() => (showNudge = true)}
		onOpenRoute={() => (showRoute = true)}
		onOpenSkills={skillsEligible ? () => { skillsTarget = chat.id; showSkills = true; } : undefined}
		onOpenGoal={() => (showGoal = true)}
		onAccept={() => {
			acceptError = null;
			showAccept = true;
		}}
		onOpenLogin={machineId ? () => (loginOpen = true) : undefined}
		{parentTitle}
		childRunning={childRunning}
		hasChildren={childSessions.length > 0 || hasPlan}
		maintenance={runtime?.maintenance ?? null}
	/>
	{#if loginLost}
		<OpenCodeLoginBanner machineName={machineName} sso={authMark.sso} onclick={() => (loginOpen = true)} />
	{/if}
	{#if continuedFromAt}
		<p class="continuation" data-role="continuation">Продолжение истории Claude Code от {fmt.stamp(Date.parse(continuedFromAt), now)}</p>
	{/if}
	{#if runtime?.maintenance}
		<MaintenanceBanner store={runtime.maintenance} context="chat" />
	{/if}

	<Timeline
		{chat}
		{interrupt}
		focusReport={page.url.searchParams.get('routine_report')}
		onInfo={(runId) => {
			infoRunId = runId;
			onInfo?.(runId);
		}}
		{now}
		bookmarks={marks}
		onBranch={branchingAllowed(chat.detail) ? (inputId) => { branchFrom = inputId; } : undefined}
		onRewind={rewindingAllowed(chat.detail) ? (inputId) => { rewindTo = inputId; } : undefined}
		onOpenPlan={(id) => {
			if (id !== chat.id || !hasPlan) return false;
			openPlan();
			return true;
		}}
	/>

	{#if TodoPanel && !phoneLayout}<TodoPanel {chat} />{/if}

	{#if docked.length > 0 || dockedSecrets.length > 0}
		<RequestDock
			group={[...docked, ...dockedSecrets].map((item) => item.id).join('|')}
			question={phoneLayout && docked.some((item) => item.kind === 'question')}
		>
			{#each docked as req (req.id)}
				<RequestCard
					request={req}
					arrive
					{now}
					harnessId={sessionHarnessId}
					permissionMode={sessionPermissionMode}
					onDecision={async (decision) => {
						await chat.requests.submitDecision(req.id, decision, chat.ops);
					}}
					onRetry={(key) => chat.ops.retryNow(key)}
				/>
			{/each}
			{#each dockedSecrets as secret (secret.id)}
				<SecretRequestCard
					view={secret}
					onAnswer={async (body) => {
						await chat.answerSecretRequest(secret.id, body);
					}}
					onRevoke={async () => {
						await chat.revokeSecretRequest(secret.id);
					}}
					sessionLive={secretSessionLive}
					onResume={async () => {
						await resumeSession(chat.id, { continue_queue: continueOnRun(chat.queue.pause_reasons) });
					}}
				/>
			{/each}
		</RequestDock>
	{:else if waitingQuestion}
		<div class="request-card-slot">
			<section class="waiting-notice" aria-labelledby={waitingId}>
				<h2 class="waiting-title" id={waitingId}>Агент ждёт ответа</h2>
				<p class="waiting-question">{waitingQuestion}</p>
			</section>
		</div>
	{/if}

	{#if accept.dirty}
		<WorktreeNotice error={acceptError} onforce={() => (showAccept = true)} />
	{:else if acceptError}
		<p class="accept-error" role="alert">{acceptError}</p>
	{/if}
	{#if bookmarkError}
		<p class="bookmark-error" role="alert">{bookmarkError}</p>
	{/if}

	<PauseCards {chat} {now} />

	<SpawnQueueStrip {chat} />

	<!-- Пока план стоит в панели стола, полоса плана из колонки уходит. Стоя панель встаёт на её место:
	     высота задана заранее, поэтому догрузка содержимого не сдвигает ленту. -->
	{#if pane.docked}
		<div class="lane-dock" data-role="lane-dock">
			<div class="dock-surface">
				{#if DockPanel}<DockPanel {chat} stacked dock onclose={() => pane.closeDelegation()} />{/if}
			</div>
		</div>
	{:else if hasPlan && !pane.planDocked && !phoneLayout}<PlanStrip orchestratorId={chat.id} onopen={openPlan} />{/if}

	{#if phoneLayout}
		<MobileChatDock
			{chat}
			onopenTodo={() => (todoDetailsOpen = true)}
			onopenPlan={openPlan}
			onopenQueue={() => (queueOpen = true)}
			onpressstart={dockPointerDown}
			localProblem={queueProblem}
		/>
	{/if}

	<PendingStrip {chat} phone={phoneLayout} bind:sheetOpen={queueOpen} bind:queueProblem />

	{#if systemChat}
		<p class="system-note" data-role="cloud-composer-note">Здесь только карточки облачных окон</p>
	{:else}
		<Composer {chat} holdExpanded={dockHold} {sideHint} onside={(question) => { if (namedGo || sideHidden) return false; openSide(question); return true; }} />
	{/if}

	{#if showSide && SideChat && !sideHidden}
		<SideChat
			parent={chat}
			question={sideQuestion}
			serial={sideSerial}
			{now}
			onclose={() => (showSide = false)}
		/>
	{/if}

	{#if showAccept}
		<ConfirmDialog
			title={ACCEPT_LABEL}
			body={accept.body}
			confirmLabel={accept.confirmLabel}
			danger
			onconfirm={() => {
				showAccept = false;
				void runAccept(accept.force);
			}}
			onclose={() => (showAccept = false)}
		/>
	{/if}

	{#if branchFrom && BranchSheet}
		<BranchSheet
			conversationId={chat.id}
			inputId={branchFrom}
			sourceProfile={(chat.detail?.instruction_profile as string | undefined) ?? 'clean'}
			onclose={() => (branchFrom = null)}
		/>
	{/if}

	{#if rewindTo && RewindSheet}
		<RewindSheet conversationId={chat.id} inputId={rewindTo} onclose={() => (rewindTo = null)} />
	{/if}

	{#if showSettings && SessionSettings}
		<Sheet open title="Настройки сессии" onclose={() => (showSettings = false)}>
			<SessionSettings
				{chat}
				machine={resolvedMachine}
				onclose={() => (showSettings = false)}
			/>
		</Sheet>
	{/if}

	{#if showSheet && listRow}
		<SessionSheet
			item={listRow}
			groups={runtime?.list.groups ?? []}
			machine={resolvedMachine}
			touch
			onclose={() => (showSheet = false)}
			ontrashed={(id) => { sessionStorage.setItem('canterlot.trash-toast', id); window.dispatchEvent(new CustomEvent('canterlot:trash', { detail: id })); void goto(resolve('sessions')); }}
		/>
	{/if}

	{#if showDiagnostics && Diagnostics}
		<Diagnostics
			{chat}
			onclose={() => (showDiagnostics = false)}
		/>
	{/if}

	{#if showDelegation && !pane.desktop}
		<DelegationSheet {chat} onclose={() => (showDelegation = false)} />
	{/if}

	{#if showMessages && !pane.lane && OwnerMessagesSheet}
		<OwnerMessagesSheet
			{chat}
			onclose={() => (showMessages = false)}
			onpick={(item) => {
				showMessages = false;
				chat.requestJump(item.id, item.seq);
			}}
		/>
	{/if}

	{#if showBookmarks && BookmarksSheet && marks}
		<BookmarksSheet
			{marks}
			{now}
			onclose={() => (showBookmarks = false)}
			onpick={(entry) => {
				showBookmarks = false;
				if (entry.block_id) chat.requestBlockJump(entry.block_id, String(entry.jump_seq));
				else if (entry.input_id) chat.requestJump(entry.input_id, String(entry.jump_seq));
			}}
		/>
	{/if}

	{#if showAlarms && !pane.lane && AlarmsSheet}
		<AlarmsSheet {chat} onclose={() => (showAlarms = false)} />
	{/if}

	{#if showNudge && NudgeSheet}
		<NudgeSheet {chat} onclose={() => (showNudge = false)} />
	{/if}

	{#if showRoute && RouteSheet}
		<RouteSheet {chat} onclose={() => (showRoute = false)} />
	{/if}

	{#if showGoal && GoalSheet}
		<GoalSheet {chat} onclose={() => (showGoal = false)} />
	{/if}

	{#if showSkills && skillsTarget && skillsTarget === chat.id && ProjectSkillsSheet}
		<ProjectSkillsSheet {chat} conversationId={skillsTarget} connection={runtime?.connection.status} onclose={() => { showSkills = false; skillsTarget = null; }} />
	{/if}

	{#if infoRunId && InfoSheet}
		<InfoSheet
			{chat}
			runId={infoRunId}
			onclose={() => (infoRunId = null)}
		/>
	{/if}

	{#if loginOpen && machineId}
		<OpenCodeLoginSheet
			{runtime}
			open={loginOpen}
			machineId={machineId}
			machineName={machineName}
			onclose={() => (loginOpen = false)}
		/>
	{/if}
	{#if phoneLayout && todoDetailsOpen && TodoPanel}
		<Sheet open title="Задачи" routeKey="todo-details" onclose={() => (todoDetailsOpen = false)}>
			<TodoPanel {chat} details />
		</Sheet>
	{/if}
	<StepUpPrompt password={methods.password} passkey={methods.passkey} />
</section>

<style>
	.bookmark-error {
		margin: 0 var(--s6);
		color: var(--danger);
		font-size: var(--fs-sm);
	}
	.continuation {
		margin: 0;
		padding: 0 var(--s6);
		color: var(--muted);
		font-size: var(--fs-sm);
	}
	/* Служебный разговор облачных карточек: тихая строка на месте поля ввода. */
	.system-note {
		margin: 0;
		padding: var(--s4) var(--gutter) var(--s6);
		color: var(--muted);
		font-size: var(--fs-sm);
		text-align: center;
	}
	.screen {
		flex: 1;
		height: auto;
		display: flex;
		flex-direction: column;
		min-width: 0;
		min-height: 0;
		position: relative;
	}

	.screen > :global(:not(dialog)) {
		width: 100%;
		max-width: var(--feed-max);
		margin-inline: auto;
	}

	.screen > :global(.feed-wrap) {
		max-width: none;
		/* Лента не схлопывается в полоску, когда очереди и карточки паузы занимают верх. */
		min-height: var(--s15);
	}

	/* Открытый запрос важнее ленты: на сжатой клавиатурой высоте место отдаётся карточке. */
	.screen:has(> :global(.request-dock)) > :global(.feed-wrap) {
		min-height: 0;
	}

	/* При явной проверке освобождаем место редактора, не пересоздавая его и лоток. */
	.screen:has(> :global(.request-dock[data-review])) > :global(.composer) {
		display: none;
	}

	/* Нижняя панель стола стоя: треть колонки чата со своей прокруткой, лента над ней сжимается. */
	.lane-dock {
		flex: 0 0 var(--dock-height);
		min-height: 0;
		display: flex;
		flex-direction: column;
		padding: var(--s2) var(--gutter) var(--s0);
		box-sizing: border-box;
	}

	.dock-surface {
		flex: 1;
		min-height: 0;
		display: flex;
		flex-direction: column;
		overflow: hidden;
		border-radius: var(--radius-card);
		background: var(--bg);
	}

	.waiting-notice {
		display: flex;
		flex-direction: column;
		gap: var(--s2);
		padding: var(--s4);
		border-radius: var(--radius-card);
		background: var(--surface);
		color: var(--text);
	}

	.waiting-title {
		margin: var(--s0);
		font-size: var(--fs-meta);
		font-weight: var(--weight-medium);
		color: var(--muted);
	}

	.waiting-question {
		margin: var(--s0);
		font-size: var(--fs-body);
		overflow-wrap: anywhere;
	}

	.accept-error {
		margin: var(--s0) var(--gutter) var(--s3);
		font-size: var(--fs-meta);
		color: var(--danger);
	}
	.request-card-slot {
		padding: var(--s3) var(--gutter);
		box-sizing: border-box;
		width: 100%;
		display: flex;
		flex-direction: column;
		gap: var(--s3);
	}

	/* Телефон боком: высоты не хватает и карточке, и ленте, поэтому карточка прокручивается
	   внутри себя, а над ней остаётся полоса ленты — как в портретной ориентации. */
	@media (max-height: 30rem) {
		.screen:has(> :global(.request-dock:not([data-review]))) > :global(.feed-wrap) {
			flex: 1 1 auto;
			min-height: var(--s14);
		}
	}

</style>
