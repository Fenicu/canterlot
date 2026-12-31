<script module lang="ts">
  const SCROLL_KEY = 'canterlot.list-scroll';
  let savedScroll = 0;

  function rememberScroll(top: number) {
    savedScroll = top;
    sessionStorage.setItem(SCROLL_KEY, String(top));
  }

  function storedScroll(): number {
    const stored = Number(sessionStorage.getItem(SCROLL_KEY) ?? '');
    return Number.isFinite(stored) ? stored : savedScroll;
  }
</script>

<script lang="ts">
  import { listConversations, restoreConversation } from '#lib/api/client.js';
  import { readListPage } from './listPage';
  import { errorText } from '#lib/api/errors.js';
  import { loadConfig } from '#lib/api/config.js';
  import type { Runtime } from '#lib/app/runtime.js';
  import { connectionStale } from '#lib/sync/stale.svelte.js';
  import { ticker } from '#lib/ticker.svelte.js';
  import { browserRuntime } from '#lib/app/browser.js';
  import Button from '#lib/ui/Button.svelte';
  import Icon from '#lib/ui/Icon.svelte';
  import IconButton from '#lib/ui/IconButton.svelte';
  import Menu from '#lib/ui/Menu.svelte';
  import MenuItem from '#lib/ui/MenuItem.svelte';
  import { theme } from '#lib/theme.js';
  import type { ListFilter, ListRow } from '#lib/stores/list.svelte.js';
  import { limitThresholds } from '#lib/stores/limitThresholds.svelte.js';
  import { beforeNavigate, goto } from '$app/navigation';
  import { resolve } from '$app/paths';
  import { page } from '$app/state';
  import { onMount, untrack, type Component, type ComponentProps } from 'svelte';
  import { SvelteMap } from 'svelte/reactivity';
  import { dismissable } from '#lib/ui/dismiss.js';
  import { collapsedSet, readCollapsed, readKidsChoice, writeCollapsed, writeKidsChoice } from './collapsed';
  import EmptyState from './EmptyState.svelte';
  import type GroupManager from './GroupManager.svelte';
  import GroupRail from './GroupRail.svelte';
  import GroupTabs from './GroupTabs.svelte';
  import { SNOOZE_SECTION, buildSections, tabCounts, type Tab, type TreeNode } from './grouping';
  import { WAITING_SECTION, takeFocusSection, waitingRows } from './waiting';
  import { readTab, resolveTab, writeTab } from './listTab';
  import { activeGroupId, setActiveGroupId } from './activeGroup.svelte';
  import MainLimits from '#lib/limits/MainLimits.svelte';
  import { diskLimits, lowDiskNotice, type DiskNotice } from '../machines/model.js';
  import SearchBar from './SearchBar.svelte';
  import Section from './Section.svelte';
  import { rowFold } from '#lib/ui/fold.js';
  import type SessionSheet from './SessionSheet.svelte';
  import { loadLazy } from '#lib/pwa/lazy.js';
  import type TrashSection from './TrashSection.svelte';
  import TrashToast from './TrashToast.svelte';
  import UpdatesBanner from './UpdatesBanner.svelte';
  import MaintenanceBanner from '#lib/maintenance/MaintenanceBanner.svelte';
  import { installation } from '#lib/pwa/register.js';
  import { openSearch } from '#lib/search/open.svelte.js';

  let {
    main = false,
    create = false,
    rail = false,
    section = 'sessions'
  }: {
    main?: boolean;
    create?: boolean;
    /** Стол: группы в полосе слева вместо чипов, разделы приложения внизу полосы. */
    rail?: boolean;
    section?: 'sessions' | 'machines' | 'limits' | 'presets' | 'settings';
  } = $props();

  let runtime = $state<Runtime | null>(null);
  let collapsed = $state<string[]>([]);
  let kidsCollapsed = $state<string[]>([]);
  let kidsExpanded = $state<string[]>([]);
  let tab = $state<Tab>(readTab());
  const newHref = $derived(tab.kind === 'group' ? `/new?group=${encodeURIComponent(tab.id)}` : '/new');
  $effect(() => {
    const id = tab.kind === 'group' ? tab.id : '';
    if (activeGroupId() !== id) setActiveGroupId(id);
  });
  let query = $state('');
  let searchOpen = $state(false);
  let results = $state<ListRow[] | null>(null);
  let searchError = $state('');
  let searchAttempt = $state(0);
  const searchText = $derived(query.trim());
  let sheetId = $state('');
  let sheetRow = $state({ top: 0, bottom: 0 });
  let sheetOrigin = $state.raw<HTMLElement | null>(null);
  let sheetOpener = $state.raw<HTMLElement | null>(null);
  let sheetSeq = $state(0);
  // Карточка сессии нужна только после касания строки: список грузит её отдельным куском.
  type SessionSheetComponent = Component<ComponentProps<typeof SessionSheet>>;
  let Sheet = $state<SessionSheetComponent | null>(null);
  $effect(() => {
    if (sheetId && !Sheet) void loadLazy(() => import('./SessionSheet.svelte'), (value) => { Sheet = value; });
  });
  let listNode = $state<HTMLElement | null>(null);
  let groupsOpen = $state(false);
  let Groups = $state<typeof GroupManager | null>(null);

  function openGroups() {
    groupsOpen = true;
    if (!Groups) void loadLazy(() => import('./GroupManager.svelte'), (value) => { Groups = value; });
  }

  let menu = $state(false);
  let canInstall = $state(false);
  let scroller = $state<HTMLElement | null>(null);
  let restore = true;
  let diskConfig = $state({ disk_warn_free_gb: 30, disk_critical_free_gb: 10 });
  let lowDiskActive = $state<string[]>([]);
  let diskNotice = $state<DiskNotice | null>(null);
  // Корзина — отдельная вкладка: её строки и подтверждение удаления грузятся после выбора вкладки.
  let Trash = $state<typeof TrashSection | null>(null);
  $effect(() => {
    if (tab.kind !== 'trash' || Trash) return;
    void loadLazy(() => import('./TrashSection.svelte'), (value) => { Trash = value; });
  });
  let trashToast = $state<{ id: string; key: string } | null>(null);
  let trashError = $state('');
  let trashRows = $state<ListRow[]>([]);
  let trashCursor = $state<string | null>(null);
  let trashMore = $state(false);
  let trashLoading = $state(false);
  let trashLoadError = $state('');
  let trashRequest = 0;
  const now = $derived.by(() => {
    void ticker.second;
    return connectionStale.now();
  });

  async function reloadApp() {
    await runtime?.drafts.flush().catch(() => {});
    window.location.reload();
  }

  onMount(() => {
    const install = installation();
    const changed = () => { canInstall = install.canInstall; };
    changed();
    install.addEventListener('change', changed);
    collapsed = readCollapsed();
    const showTrashToast = (id: string) => {
      sessionStorage.removeItem('canterlot.trash-toast');
      trashToast = { id, key: crypto.randomUUID() };
    };
    const onTrash = (event: Event) => {
      const id = (event as CustomEvent<string>).detail;
      if (id) showTrashToast(id);
    };
    window.addEventListener('canterlot:trash', onTrash);
    const pendingTrash = sessionStorage.getItem('canterlot.trash-toast');
    if (pendingTrash) showTrashToast(pendingTrash);
    const kids = readKidsChoice();
    kidsCollapsed = kids.collapsed;
    kidsExpanded = kids.expanded;
    let alive = true;
    void browserRuntime().then(async (value) => {
      if (!alive) return;
      runtime = value;
      // Лента не опрашивается: живые записи приходят событием, а после обрыва список сверяется с API.
      void value.updates.load();
      // Конфиг обновляет общий реактивный порог для лимитов и пороги диска.
      void loadConfig().then((config) => { diskConfig = config.machines; }).catch(() => undefined);
    }).catch(() => undefined);
    const releaseTicker = ticker.retain();
    return () => {
      install.removeEventListener('change', changed);
      window.removeEventListener('canterlot:trash', onTrash);
      alive = false;
      releaseTicker();
    };
  });

  $effect(() => {
    runtime?.updates.observePhase(runtime.connection.status.phase);
  });

  $effect.pre(() => {
    const text = searchText;
    void searchAttempt;
    void runtime?.list.snapshotRevision;
    results = null;
    searchError = '';
    if (!text) return;
    // После сброса тот же текст может относиться уже к другому запросу.
    let active = true;
    const timer = window.setTimeout(() => {
      void listConversations({ q: text, limit: 50 }).then((response) => {
        if (!active) return;
        results = response.data.items as unknown as ListRow[];
      }).catch((err: unknown) => {
        // Сбой поиска не должен выглядеть как «ничего не найдено».
        if (active) searchError = errorText(err, 'Поиск не удался');
      });
    }, 250);
    return () => {
      active = false;
      window.clearTimeout(timer);
    };
  });

  const showTrash = $derived(tab.kind === 'trash');
  const filter = $derived<ListFilter>(
    tab.kind === 'group' ? { group: tab.id } : tab.kind === 'archive' ? 'archived' : tab.kind === 'pinned' ? 'pinned' : 'all'
  );
  const hasMore = $derived(!searchText && !showTrash && runtime?.list.truncated && runtime.list.needsPage(filter));
  let loading = $state(false);
  let pageError = $state('');
  let pageRequest = 0;

  $effect.pre(() => {
    void tab;
    void searchText;
    void runtime?.list.snapshotRevision;
    pageRequest += 1;
    pageError = '';
    loading = false;
  });

  async function loadMore() {
    if (loading || !runtime) return;
    const request = ++pageRequest;
    loading = true;
    pageError = '';
    try {
      await runtime.list.loadMore(filter, readListPage);
    } catch (err) {
      if (request === pageRequest) pageError = errorText(err, 'Не удалось загрузить сессии');
    } finally {
      if (request === pageRequest) loading = false;
    }
  }

  const rows = $derived.by(() => {
    if (!runtime) return [];
    const items = [...runtime.list.items.values()];
    if (!runtime.list.truncated) return items;
    // Страницы разных вкладок могут прийти в любом порядке. У глобальных
    // закреплений сохраняем порядок хаба, в группе действуют её закрепления.
    const group = tab.kind === 'group';
    return items.sort((a, b) => {
      if (!group && (a.pinned || b.pinned)) return Number(b.pinned) - Number(a.pinned);
      return (b.last_activity_at ?? '').localeCompare(a.last_activity_at ?? '') || a.id.localeCompare(b.id);
    });
  });
  const machineRecords = $derived(runtime ? [...runtime.machines.items.values()] : []);
  const groups = $derived(runtime?.list.groups ?? []);
  const tabs = $derived(runtime ? tabCounts(runtime.list.counts, groups) : []);
  const groupIcons = $derived(Object.fromEntries(groups.map((group) => [group.id, group.icon])));
  // Ответ поиска живёт дольше строки списка: удалённая сессия не должна в нём оставаться.
  // Поиск показывает и делегированные сессии плоским списком.
  const found = $derived.by((): TreeNode[] | null => {
    const store = runtime;
    if (!results || !store) return null;
    const deleted = store.list.deleted;
    return results
      .map((item) => store.list.items.get(item.id) ?? item)
      .filter((item) => !deleted.has(item.id) && !item.trashed_at && !item.archived)
      .map((item) => ({ item, depth: 0, open: true, running: 0, waiting: 0, children: [] }));
  });
  const kids = $derived({ collapsed: collapsedSet(kidsCollapsed), expanded: collapsedSet(kidsExpanded) });
  const sections = $derived(
    found
      ? [{ id: 'search', title: 'Результаты', count: found.length, items: found, collapsed: false }]
      : searchText ? [] : buildSections(rows, groups, tab, collapsedSet(collapsed), kids, now)
  );
  const view = $derived(results ? `search:${searchText}` : JSON.stringify(tab));
  // Ждущие владельца во «Все»: янтарный счёт полосы групп говорит о них и без раздела.
  const waitingAll = $derived(waitingRows(rows, { kind: 'all' }, now).length);
  const emptyTab = $derived.by(() => {
    if (searchText || hasMore || !ready || rows.length === 0 || sections.some((section) => section.items.length > 0)) return '';
    if (tab.kind === 'archive') return 'В архиве пока пусто';
    if (tab.kind === 'trash') return 'В корзине пусто';
    if (tab.kind === 'pinned') return 'Закреплённых сессий нет';
    return 'В этой группе пока нет сессий';
  });
  const openRow = $derived(rows.find((item) => item.id === (page.params.id ?? '')) ?? null);
  const sheetItem = $derived(
    sheetId && sections.some((section) => section.items.some((node) => node.item.id === sheetId))
      ? (rows.find((item) => item.id === sheetId) ?? null)
      : null
  );
  // Меню открыто с вкладки группы: закрепление относится к ней, а не к «Все».
  const sheetGroup = $derived.by(() => {
    if (tab.kind !== 'group') return null;
    const id = tab.id;
    return groups.find((group) => group.id === id) ?? null;
  });
  const groupCounts = $derived.by(() => {
    // Делегированные сессии групп не занимают: считают только верхний уровень.
    const counts: Record<string, number> = {};
    for (const item of rows) {
      if (item.parent_id) continue;
      for (const id of item.groups) counts[id] = (counts[id] ?? 0) + 1;
    }
    return counts;
  });

  // Строка о нехватке места живёт, пока машина не вернётся выше порога с запасом.
  $effect(() => {
    const store = runtime;
    if (!store) return;
    const machines = [...store.machines.items.values()];
    const limits = diskLimits(diskConfig);
    untrack(() => {
      const next = lowDiskNotice(machines, limits, lowDiskActive);
      if (next.active.length !== lowDiskActive.length || next.active.some((id, index) => id !== lowDiskActive[index])) {
        lowDiskActive = next.active;
      }
      if (next.notice?.text !== diskNotice?.text || next.notice?.tone !== diskNotice?.tone) {
        diskNotice = next.notice;
      }
    });
  });

  const ready = $derived(runtime ? runtime.list.status === 'live' || runtime.list.status === 'degraded' || rows.length > 0 : false);
  // Строки могут прийти из памяти устройства раньше снимка, а лимиты и счёт вкладок — только со снимком.
  const synced = $derived(runtime ? runtime.list.status === 'live' || runtime.list.status === 'degraded' : false);
  // Счёт, однажды пришедший со снимком, держится и при переподключении: без чисел вкладки перестраиваются и список прыгает.
  let counted = $state(false);
  $effect(() => {
    if (synced) counted = true;
  });

  // Выбор вкладки живёт на устройстве; удалённую группу после снимка заменяет «Все».
  $effect(() => {
    if (!synced) return;
    const next = resolveTab(tab, groups);
    if (next !== tab) tab = next;
  });
  $effect(() => {
    writeTab(tab);
  });

  // Меню принадлежит строке: смена вкладки, поиска или экрана закрывает его, как и уход строки из списка.
  // Закрытие листа подтверждения меняет запись истории, а не экран.
  const path = $derived(page.url.pathname);
  $effect(() => {
    void tab;
    void query;
    void path;
    untrack(() => {
      closeSheet();
    });
  });
  $effect(() => {
    if (sheetId && !sheetItem) closeSheet();
  });

  $effect(() => {
    const node = scroller;
    if (!node || rows.length === 0 || !restore) return;
    // Переход из шапки чата просит открыть список на разделе ожидания.
    const focus = takeFocusSection();
    let alive = true;
    let frames = 0;
    const apply = () => {
      if (!alive) return;
      const target = focus ? node.querySelector<HTMLElement>(`[data-section-slot="${CSS.escape(focus)}"]`) : null;
      if (target) {
        node.scrollTop += Math.round(target.getBoundingClientRect().top - node.getBoundingClientRect().top);
        restore = false;
        return;
      }
      if (focus && frames <= 12) {
        frames += 1;
        requestAnimationFrame(apply);
        return;
      }
      const top = storedScroll();
      node.scrollTop = top;
      frames += 1;
      if (top === 0 || node.scrollTop > 0 || frames > 12) {
        restore = false;
        return;
      }
      requestAnimationFrame(apply);
    };
    apply();
    return () => {
      alive = false;
    };
  });

  function toggle(id: string) {
    collapsed = collapsed.includes(id) ? collapsed.filter((item) => item !== id) : [...collapsed, id];
    writeCollapsed(collapsed);
  }

  function toggleKids(id: string) {
    const node = sections.flatMap((section) => section.items).find((item) => item.item.id === id);
    const isOpen = node ? node.open : kidsExpanded.includes(id);
    if (isOpen) {
      kidsCollapsed = [...kidsCollapsed.filter((item) => item !== id), id];
      kidsExpanded = kidsExpanded.filter((item) => item !== id);
    } else {
      kidsExpanded = [...kidsExpanded.filter((item) => item !== id), id];
      kidsCollapsed = kidsCollapsed.filter((item) => item !== id);
    }
    writeKidsChoice({ collapsed: kidsCollapsed, expanded: kidsExpanded });
  }

  function closeSheet() {
    sheetId = '';
    sheetOrigin = null;
    sheetOpener = null;
  }

  function openSheet(id: string, node: HTMLElement | null = null) {
    const row = node ?? listNode?.querySelector(`[data-session="${CSS.escape(id)}"]`);
    if (!row) return;
    // То же нажатие по той же строке закрывает окно, а не закрывает его снаружи и открывает заново.
    if (sheetId === id && sheetOrigin === row) {
      closeSheet();
      return;
    }
    if (listNode) {
      const box = row.getBoundingClientRect();
      const origin = listNode.getBoundingClientRect().top;
      sheetRow = { top: box.top - origin, bottom: box.bottom - origin };
    }
    const active = document.activeElement instanceof HTMLElement && row.contains(document.activeElement) ? document.activeElement : null;
    // Меню действий открывает кнопка своей строки: при правом клике фокус мог уехать на ссылку строки.
    sheetOrigin = row;
    sheetOpener = row.querySelector<HTMLElement>('button[aria-label^="Действия"]') ?? active;
    sheetSeq += 1;
    sheetId = id;
  }

  function resetSearch() {
    query = '';
  }

  function closeSearch() {
    resetSearch();
    searchOpen = false;
  }

  function selectTab(next: Tab) {
    closeSearch();
    tab = next;
  }

  async function loadTrash(reset: boolean) {
    const request = ++trashRequest;
    trashLoading = true;
    trashLoadError = '';
    try {
      const response = await listConversations({
        filter: 'trashed',
        compact: true,
        limit: 50,
        cursor: reset ? undefined : (trashCursor ?? undefined)
      });
      if (request !== trashRequest) return;
      const page = response.data;
      const pageRows = page.items as unknown as ListRow[];
      const merged = new SvelteMap<string, ListRow>();
      if (!reset) for (const row of trashRows) merged.set(row.id, row);
      for (const row of pageRows) merged.set(row.id, row);
      trashRows = [...merged.values()];
      trashCursor = page.next_cursor ?? null;
      trashMore = Boolean(page.next_cursor);
    } catch (err) {
      if (request === trashRequest) trashLoadError = errorText(err, 'Не удалось открыть корзину');
    } finally {
      if (request === trashRequest) trashLoading = false;
    }
  }

  const visibleTrash = $derived(trashRows
    .map((item) => runtime?.list.items.get(item.id) ?? item)
    .filter((item) => item.trashed_at && !runtime?.list.deleted.has(item.id)));

  $effect(() => {
    const store = runtime;
    if (!store || tab.kind !== 'trash' || searchText) return;
    // Живые события меняют счётчик корзины — перечитываем страницу с сервера.
    void store.list.counts.trashed;
    void store.list.snapshotRevision;
    untrack(() => { void loadTrash(true); });
    return () => {
      trashRequest += 1;
      trashRows = [];
      trashCursor = null;
      trashMore = false;
    };
  });

  function ontrashed(id: string) {
    closeSheet();
    trashToast = { id, key: crypto.randomUUID() };
    trashError = '';
    if (page.params.id === id) void goto(resolve('sessions'));
  }

  async function undoTrash() {
    const pending = trashToast;
    if (!pending) return;
    trashToast = null;
    trashError = '';
    try {
      await restoreConversation(pending.id, pending.key);
    } catch (err) {
      trashError = errorText(err, 'Не удалось вернуть сессию');
    }
  }

  function remember(event: Event) {
    if (restore) return;
    const target = event.currentTarget;
    if (target instanceof HTMLElement) rememberScroll(target.scrollTop);
  }

  beforeNavigate(({ shallow, type }) => {
    if (shallow && type === 'goto') return;
    if (!Groups) groupsOpen = false;
    if (scroller) rememberScroll(scroller.scrollTop);
  });
</script>

<svelte:element this={main ? 'main' : 'div'} bind:this={listNode} id={main ? 'main' : undefined} class="list" class:railed={rail} data-list-ready={ready ? '' : undefined} >
  {#if rail}
    <GroupRail
      tabs={tabs}
      current={tab}
      icons={groupIcons}
      counted={counted}
      waiting={waitingAll}
      {section}
      onselect={selectTab}
    />
  {/if}
  <div class="column">
  <h1 class="sr-only">Сессии</h1>
  <div class="bar" data-top-chrome>
    {#if rail && searchOpen}
      <SearchBar bind:value={query} onreset={resetSearch} inline onclose={closeSearch} />
    {:else if rail}
      <!-- Стол: поле-кнопка открывает тот же поиск, что значок на телефоне. -->
      <button type="button" class="search-field" data-search-field onclick={() => searchOpen = true}>
        <Icon name="search" /><span>Поиск</span>
      </button>
    {:else}
      <p class="brand">Canterlot</p>

      <IconButton
        icon="search"
        label="Поиск"
        onclick={() => { if (searchOpen) closeSearch(); else searchOpen = true; }}
      />
    {/if}

    <IconButton icon="bookmark" label="Избранное" onclick={() => void goto(resolve('/bookmarks'))} />

    <IconButton icon="more" label="Ещё" expanded={menu} onclick={() => menu = !menu} />

    {#if create}
      <a
        class="create"
        href={resolve(newHref as '/new')}
        aria-label="Новая сессия"
      ><Icon name="plus" /></a>
    {/if}

    {#if menu}
      <div class="menu-slot" use:dismissable={{ onclose: () => { menu = false; }, keep: (target) => target.closest('[aria-label="Ещё"]') !== null }}>
        <Menu label="Ещё">
          <!-- На столе настройки живут внизу полосы разделов; в «Ещё» они только без полосы. -->
          {#if !rail}<MenuItem icon="settings" href={resolve('/settings')} onclick={() => { menu = false; }}>Настройки</MenuItem>{/if}
          <MenuItem icon="brain" href={resolve('/model-usage')} onclick={() => { menu = false; }}>Использование моделей</MenuItem>
          <MenuItem icon={theme.effective === 'dark' ? 'sun' : 'moon'} onclick={() => { theme.toggle(); menu = false; }}>{theme.effective === 'dark' ? 'Светлая тема' : 'Тёмная тема'}</MenuItem>
          <MenuItem icon="folder" onclick={() => { openGroups(); menu = false; }}>Группы</MenuItem>
          <MenuItem icon="archive" onclick={() => { selectTab({ kind: 'archive' }); menu = false; }}>Архив</MenuItem>
          {#if runtime && runtime.list.plan.tasks.size > 0}<MenuItem icon="list" href={resolve('/plan')} onclick={() => { menu = false; }}>Планы</MenuItem>{/if}
          <MenuItem icon="retry" onclick={() => { menu = false; void reloadApp(); }}>Обновить страницу</MenuItem>
          {#if canInstall}<MenuItem icon="download" onclick={() => { menu = false; void installation().prompt(); }}>Установить</MenuItem>{/if}
        </Menu>
      </div>
    {/if}
  </div>
  {#if runtime}<UpdatesBanner {runtime} />{/if}
  {#if runtime?.maintenance}<MaintenanceBanner store={runtime.maintenance} context="list" />{/if}
  {#if searchOpen && !rail}
    <SearchBar bind:value={query} onreset={resetSearch} />
  {/if}
  {#if runtime}
    <MainLimits list={runtime.list} providers={runtime.list.limits} now={now} thresholds={limitThresholds} machines={machineRecords} />
    {#if !synced && runtime.list.limits.length === 0}
      <!-- Место лимитов держится до снимка, чтобы строки не съезжали вниз, когда она придёт. -->
      <div class="strip-slot" aria-hidden="true"></div>
    {/if}
    {#if diskNotice}<p class="disk-notice" data-tone={diskNotice.tone} role="status">{diskNotice.text}</p>{/if}

    {#if !rail}
      <GroupTabs
        tabs={tabs}
        current={tab}
        counted={counted}
        onselect={selectTab}
      />
    {/if}
  {:else}
    <div class="strip-slot" aria-hidden="true"></div>
  {/if}
  <div class="scroll" data-list-scroll data-fine-targets bind:this={scroller} onscroll={remember}>
    {#if runtime && runtime.machines.items.size === 0 && ready}
      <EmptyState kind="machines" />
    {/if}
    {#if searchError}
      <div class="search-error">
        <p role="alert">{searchError}</p>
        <Button onclick={() => searchAttempt += 1}>Повторить поиск</Button>
      </div>
    {:else if searchText && !results}
      <p class="loading" role="status">Ищу сессии…</p>
    {:else if found && found.length === 0}
      <EmptyState kind="search" />
    {:else if ready && !hasMore && !showTrash && rows.length === 0 && !results && (runtime?.machines.items.size ?? 0) > 0}
      <EmptyState kind="sessions" />
    {:else if !ready}
      <div class="placeholder" aria-hidden="true">
        {#each [56, 74, 46, 63, 51] as width (width)}
          <div class="ghost"><span class="skeleton" style:width={`var(--bar-${width})`}></span><span class="skeleton" style:width="var(--bar-81)"></span></div>
        {/each}
      </div>
    {:else if showTrash && !results}
      {#if trashLoadError}<p class="search-error" role="alert">{trashLoadError}</p>{/if}
      {#if trashLoading && visibleTrash.length === 0}
        <p class="loading" role="status">Загружаю корзину</p>
      {:else if visibleTrash.length === 0}
        <EmptyState kind="tab" text="В корзине пусто" />
      {:else}
        <!-- Последняя строка корзины уходит вместе с разделом: он складывается, а не исчезает. -->
        <div data-section-slot="trash" out:rowFold>
        {#if Trash}
          <Trash
            items={visibleTrash}
            {now}
            more={trashMore}
            loading={trashLoading}
            onmore={() => void loadTrash(false)}
          />
        {:else}
          <p class="loading" role="status">Загружаю корзину</p>
        {/if}
        </div>
      {/if}
    {:else if emptyTab}
      <EmptyState kind="tab" text={emptyTab} />
    {:else}
      <!-- Смена вкладки или запроса строит список заново и без движения: схлопываются только строки, ушедшие на глазах. -->
      {#key view}
      {#each sections as section (section.id)}
        <!-- Раздел, из которого ушла последняя строка, складывается вместе с заголовком. -->
        <div class="section-slot" data-section-slot={section.id} transition:rowFold>
        <Section
          {...section}
          now={now}
          current={openRow?.id ?? ''}
          copy={section.id === WAITING_SECTION}
          keyPrefix={section.id === WAITING_SECTION ? `${WAITING_SECTION}:` : ''}
          headingLabel={section.id === WAITING_SECTION || section.id === SNOOZE_SECTION ? `${section.title} · ${section.count}` : ''}
          tone={section.id === WAITING_SECTION ? 'warning' : null}
          heading={!results && (section.id === WAITING_SECTION || section.id === SNOOZE_SECTION || tab.kind === 'all' || (tab.kind === 'group' && sections.some((section) => section.id.startsWith('pinned:'))))}
          ontoggle={toggle}
          ontoggleKids={toggleKids}
          onopen={openSheet}
        />
        </div>
      {/each}
      {/key}
    {/if}
    {#if hasMore}
      {#if pageError}<p class="search-error" role="alert">{pageError}</p>{/if}
      <div class="more">
        <Button full busy={loading} onclick={() => void loadMore()}>{loading ? 'Загружаю…' : 'Показать ещё'}</Button>
      </div>
    {/if}
    {#if searchText && (results !== null || searchError)}
      <!-- Поиск по названиям остаётся здесь; текст ответов и сообщений ищет отдельный экран. -->
      <button type="button" class="deep-search" data-deep-search onclick={() => openSearch(searchText)}>
        <Icon name="search" />
        <span class="deep-text">Искать в сообщениях: “{searchText}”</span>
      </button>
    {/if}
  </div>
  </div>
  {#if sheetItem && Sheet}
    {#key sheetSeq}<Sheet
      item={sheetItem}
      groups={groups}
      group={sheetGroup}
      machine={runtime?.machines.items.get(sheetItem.machine.id) ?? null}
      anchor={sheetRow.bottom}
      anchorTop={sheetRow.top}
      anchorNode={sheetOrigin}
      opener={sheetOpener}
      ongroups={() => { closeSheet(); openGroups(); }}
      onclose={() => closeSheet()}
      ontrashed={ontrashed}
    />{/key}
  {/if}
  {#if groupsOpen && Groups}
    <Groups groups={groups} counts={groupCounts} onclose={() => groupsOpen = false} />
  {/if}
  {#if trashToast}
    <TrashToast onundo={() => void undoTrash()} onclose={() => (trashToast = null)} />
  {/if}
  {#if trashError}
    <p class="trash-error" role="alert">{trashError}</p>
  {/if}
</svelte:element>

<style>
  .more { margin: var(--s4) var(--gutter) var(--s8); }
  .deep-search { white-space: nowrap; display: flex; align-items: center; gap: var(--s4); box-sizing: border-box; width: calc(100% - var(--gutter) * 2); min-height: var(--target); margin: var(--s2) var(--gutter) var(--s6); padding: var(--s3) var(--s6); border: var(--s0); border-radius: var(--radius-pill); background: var(--transparent); color: var(--accent-link); font-size: var(--fs-meta); text-align: start; }
  .deep-search :global(svg) { flex: none; width: var(--icon-small); height: var(--icon-small); }
  .deep-text { min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  @media (hover: hover) and (pointer: fine) { .deep-search:hover { background: var(--hover); } }
  .deep-search:focus-visible { outline: var(--focus-width) solid var(--accent); outline-offset: calc(var(--focus-width) * -1); }
  .search-error { margin: var(--s2) var(--gutter); color: var(--danger); font-size: var(--fs-sm); }
  /* Тихая строка в семействе прочих уведомлений: цветом, без эмодзи и заливки. */
  .disk-notice { margin: var(--s0) var(--gutter) var(--s2); color: var(--warning); font-size: var(--fs-sm); }
  .disk-notice[data-tone='danger'] { color: var(--danger); }
  .trash-error { position: fixed; z-index: 6; left: 50%; bottom: calc(var(--target) + var(--s6)); transform: translateX(-50%); margin: 0; color: var(--danger); font-size: var(--fs-sm); }
  .loading { margin: var(--s4) var(--gutter); color: var(--secondary); font-size: var(--fs-sm); }
  .list { --list-bg: var(--bg); position: relative; display: flex; flex: 1; flex-direction: column; min-width: 0; min-height: 0; height: 100%; }
  :global([data-pane='list']) .list { --list-bg: var(--chat-bg); }
  .list.railed { flex-direction: row; }
  .column { position: relative; display: flex; flex: 1; flex-direction: column; min-width: 0; min-height: 0; }
  .railed .bar { flex-wrap: nowrap; gap: var(--s2); margin: var(--s6) var(--s6) var(--s3); padding-block: var(--s0); }
  /* Поле-кнопка поиска на столе: та же капсула, что у открытого поиска. */
  .search-field { white-space: nowrap; flex: 1; min-width: 0; display: flex; align-items: center; gap: var(--s4); min-height: var(--target); padding: var(--s0) var(--s7); border: var(--s0); border-radius: var(--radius-pill); background: var(--surface); color: var(--muted); font-size: var(--fs-body); text-align: start; }
  .search-field :global(svg) { width: var(--icon-small); height: var(--icon-small); }
  @media (hover: hover) and (pointer: fine) { .search-field:hover { background: var(--hover); } }
  .bar { position: relative; display: flex; flex-wrap: wrap; align-items: center; gap: var(--s0); min-width: 0; margin: var(--s5) var(--gutter) var(--s3); padding-block: var(--s2); }
  .brand { flex: 1 0 auto; margin: 0; font-size: var(--fs-title); font-weight: var(--weight-semibold); }
  .create { display: inline-flex; align-items: center; justify-content: center; flex: none; min-width: var(--target); min-height: var(--target); border-radius: var(--radius-round); color: var(--accent-link); }
  .menu-slot { position: absolute; z-index: 4; top: calc(100% + var(--s2)); right: var(--s3); }
  /* Нижний край списка гаснет, а не режет следующую строку полосой верхушек букв над навигацией. */
  .scroll { overflow: auto; min-height: 0; flex: 1; mask-image: linear-gradient(to bottom, var(--text) calc(100% - var(--s8)), var(--transparent)); }
  .strip-slot { min-height: calc(var(--target) + var(--s2) * 2); margin: var(--s0) var(--gutter) var(--s3); }
  .placeholder { display: flex; flex-direction: column; gap: var(--s8); padding: var(--s4) var(--gutter); }
  .ghost { display: flex; flex-direction: column; gap: var(--s3); padding-inline: var(--s6); }
</style>
