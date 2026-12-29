import { ApiError } from '#lib/api/http.js';
import { onOwnerRetired } from '#lib/storage/owner.js';
import { browserStorage, compact, newReceipt, PENDING_KEY, readEvidence, requestId, type Evidence, type PendingStorage, type Receipt } from './pendingApply.js';
import { accepted, addressed, dangerous, decision, expectedVersion, historicalRun, mergeLocal, reconcile, refusal, verifiedRefusal } from './reconcile.js';
import { runActive, runSettled, type ApplyState, type HubReleaseApi, type UpdatesView } from './updatesStore.js';

const unsafe = 'Не удалось сохранить заявку или согласовать вкладки. Запуск с телефона недоступен. Проверьте состояние установки.';
const changed = 'Условия изменились. Проверьте версию и число сессий ещё раз.';

export class UpdateFlow {
	view = $state.raw<UpdatesView | null>(null);
	data = $state.raw<Evidence>({});
	legacy = $state(false);
	disconnected = $state(false);
	unverified = $state(false);
	version = $state('');
	warning = $state('');
	error = $state('');
	preview = $state<string | null>(null);
	sending = $state(false);
	reading = $state(false);
	now = $state(Date.now());

	#address = $state.raw<ApplyState | null>(null);
	historical = $derived(historicalRun(this.view, this.data, this.version, this.#address, this.#id(this.data.receipt)));
	receipt = $derived(this.data.receipt);
	installation = $derived(this.data.installation);
	foreign = $derived(this.installation?.id !== this.receipt?.runId ? this.installation : undefined);
	run = $derived(this.receipt?.run);
	// Более поздняя установка не меняет итог старой заявки.
	superseded = $derived(!!this.foreign && !!this.run && runSettled(this.run)
		&& (this.foreign.revision ?? 0) > (this.run.revision ?? 0));
	expected = $derived(expectedVersion(this.superseded || !this.receipt ? this.installation : this.run));
	mismatch = $derived(!this.historical && !!this.expected && !!this.version && (this.expected !== this.version || this.view?.current !== this.version));
	pending = $derived(!!this.receipt && this.receipt.phase !== 'refused'
		&& (this.receipt.phase !== 'confirmed' || !runSettled(this.run ?? null)));
	blocked = $derived(this.disconnected || this.unverified || this.legacy || this.pending || this.mismatch
		|| (!!this.expected && !this.version)
		|| (!this.historical && (dangerous(this.installation) || (!this.superseded && dangerous(this.run)))));
	offer = $derived(this.blocked || this.warning ? null : decision(this.view, this.data, this.historical));

	#stopped = false;
	#retired = false;
	#epoch = 0;
	#again = false;
	#attempt = 0;
	#timer?: ReturnType<typeof setTimeout>;
	#consent = 0;

	constructor(
		private owner: string,
		private api: HubReleaseApi,
		private storage: PendingStorage | null,
		initial: UpdatesView | null,
		private onview?: (view: UpdatesView) => void,
		private onversion?: (version: string) => void
	) {
		this.view = initial;
		this.data = reconcile({}, initial);
	}

	#read() {
		if (!this.storage || this.#retired ||
			(this.storage === browserStorage() && this.storage.getItem('canterlot:current_owner') !== this.owner)) {
			throw Error('Owner unavailable');
		}
		const saved = readEvidence(this.storage, this.owner);
		saved.data = mergeLocal(saved.data, this.data);
		return saved;
	}

	#sync() {
		try {
			const { data, legacy } = this.#read();
			this.legacy = !!legacy;
			this.data = reconcile(data, this.view, this.#id(data.receipt));
			if (this.data.receipt?.phase === 'refused') this.unverified = true;
			if (!navigator.locks) this.warning = unsafe;
			return legacy;
		} catch {
			this.warning = unsafe;
		}
	}

	#id(r?: Receipt) {
		return r && requestId(this.owner, r.idempotency_key);
	}

	async #lookup(id?: string) {
		if (!id) return null;
		try { return await this.api.request(id); }
		catch (error) {
			if (error instanceof ApiError && error.status === 404) return null;
			throw error;
		}
	}

	start() {
		if (!this.owner) return;
		const retireOwner = () => {
			this.#retired = true;
			this.stop();
			this.data = {};
			this.view = null;
			this.version = '';
			this.warning = unsafe;
			this.legacy = false;
		};
		const retire = onOwnerRetired(retireOwner);
		const offline = () => {
			this.cancel();
			this.disconnected = true;
			this.#epoch++;
			this.#schedule();
		};
		const refresh = () => void this.refresh();
		const storage = (event: StorageEvent) => {
			if (event.key === null || event.key === 'canterlot:current_owner') {
				if (event.newValue !== this.owner) retireOwner();
				return;
			}
			if (event.key !== PENDING_KEY && event.key !== PENDING_KEY + '.' + this.owner) return;
			this.#epoch++;
			this.cancel();
			this.version = '';
			this.#sync();
			refresh();
		};
		window.addEventListener('offline', offline);
		window.addEventListener('online', refresh);
		window.addEventListener('pageshow', refresh);
		window.addEventListener('storage', storage);
		refresh();
		return () => {
			this.stop();
			window.removeEventListener('offline', offline);
			window.removeEventListener('online', refresh);
			window.removeEventListener('pageshow', refresh);
			window.removeEventListener('storage', storage);
			retire();
		};
	}

	stop() {
		this.cancel();
		this.#stopped = true;
		this.#epoch++;
		clearTimeout(this.#timer);
	}

	#schedule() {
		clearTimeout(this.#timer);
		if (this.#stopped) return;
		if (this.disconnected || this.pending || this.legacy || this.unverified || this.mismatch ||
			runActive(this.installation ?? null) || (this.expected && !this.version)) {
			const delay = Math.min(30_000, 2_000 * 2 ** Math.min(this.#attempt, 4));
			this.#timer = setTimeout(() => void this.refresh(), delay);
		}
	}

	// Чтения идут последовательно. Сетевые запросы опроса не держат блокировку вкладок.
	async refresh() {
		if (this.#stopped) return;
		if (this.reading || this.sending) {
			this.#again = true;
			return;
		}
		clearTimeout(this.#timer);
		this.reading = true;
		this.#again = false;
		const epoch = this.#epoch;
		const legacy = this.#sync();
		const prior = this.data.receipt;
		const migrate = !!legacy && (!prior || prior.phase === 'refused' || runSettled(prior.run ?? null));
		const candidate: Receipt | undefined = migrate ? { ...legacy, phase: 'sent' } : prior;
		const id = this.#id(candidate);
		try {
			const [general, lookup] = await Promise.allSettled([
				this.api.get(), this.#lookup(id)
			]);
			if (epoch !== this.#epoch) return;
			const view = general.status === 'fulfilled' ? general.value : null;
			const response = lookup.status === 'fulfilled' ? lookup.value : null;
			let disconnected = !view || lookup.status === 'rejected';
			const uncertain = !!candidate && candidate.phase !== 'refused' &&
				(!response || (!!candidate.runId && response.state !== 'confirmed'));
			const applyRead = (stored: Evidence): Evidence => {
				let data = stored;
				if (response && candidate && id) {
					const receipt = addressed(migrate ? candidate : stored.receipt ?? candidate, id, response);
					if (!migrate || receipt.phase !== 'conflict') {
						data = { ...stored, receipt, legacyId: migrate ? id : stored.legacyId };
					}
				}
				return reconcile(data, view, this.#id(data.receipt));
			};
			const observed = applyRead(this.data);
			let version = '';
			if (observed.receipt?.phase === 'refused' || runSettled(observed.receipt?.run ?? null) || runSettled(observed.installation ?? null)) {
				try { version = await this.api.version(); } catch { disconnected = true; }
			}
			if (epoch !== this.#epoch) return;
			const commit = (write: boolean) => {
				if (epoch !== this.#epoch) return;
				let next = observed;
				try {
					const saved = this.#read();
					if (saved.data.receipt?.idempotency_key !== prior?.idempotency_key ||
						saved.legacy?.idempotency_key !== legacy?.idempotency_key) {
						this.#again = true;
						return;
					}
					next = applyRead(saved.data);
					if (write && (next.receipt || next.installation)) saved.save(next);
				} catch { this.warning = unsafe; }
				this.data = next;
				this.#address = response;
				this.legacy = !!legacy && next.legacyId !== requestId(this.owner, legacy.idempotency_key);
				this.disconnected = disconnected;
				const replaced = compact(observed) !== compact(next);
				const unverified = next.receipt?.phase === 'refused'
					? replaced || !verifiedRefusal(view, next, version, response, id)
					: uncertain;
				this.unverified = unverified;
				if (view) {
					this.view = view;
					this.onview?.(view);
				}
				// Если другая вкладка увидела новый итог за время чтения config,
				// эту версию к нему не привязываем.
				this.version = disconnected || unverified || replaced ? '' : version;
				if (replaced) this.#again = true;
				if (this.version) this.onversion?.(this.version);
				this.now = Date.now();
				this.#attempt = disconnected || unverified ? this.#attempt + 1 : 0;
				if (this.preview && this.preview !== this.offer) {
					this.cancel();
					this.error = changed;
				}
			};
			if (navigator.locks && !this.warning) {
				try { await navigator.locks.request(PENDING_KEY, () => commit(true)); }
				catch { this.warning = unsafe; commit(false); }
			} else commit(false);
		} finally {
			this.reading = false;
			if (this.#again && !this.sending) void this.refresh();
			else this.#schedule();
		}
	}

	cancel() {
		this.#consent++;
		this.preview = null;
	}

	async send() {
		const preview = this.preview;
		if (!preview || this.sending || this.#stopped) return;
		this.sending = true;
		this.error = '';
		const consent = this.#consent;
		try {
			await navigator.locks.request(PENDING_KEY, async () => {
				if (consent !== this.#consent) return;
				let view: UpdatesView;
				let version = '';
				let address: ApplyState | null = null;
				const prior = this.historical;
				const retry = this.receipt?.phase === 'refused';
				const id = this.#id(this.receipt);
				try {
					if (prior || retry) {
						[version, address] = await Promise.all([this.api.version(), this.#lookup(id)]);
					}
					view = await this.api.get();
				} catch { this.disconnected = true; return; }
				if (consent !== this.#consent || !navigator.onLine) return;
				const saved = this.#read();
				const data = reconcile(saved.data, view, this.#id(saved.data.receipt));
				if (prior && data.receipt && address && id) {
					data.receipt = addressed(data.receipt, id, address);
				}
				const historical = prior && historicalRun(view, data, version, address, id);
				this.view = view;
				this.onview?.(view);
				if (retry && !verifiedRefusal(view, data, version, address, id)) this.unverified = true;
				if (saved.legacy || this.offer !== preview || decision(view, data, historical) !== preview ||
					compact(saved.data) !== compact(this.data) || (prior && compact(data) !== compact(saved.data))) {
					this.error = changed;
					return;
				}
				const receipt = newReceipt(this.owner, view.latest!.version);
				const next = { ...data, receipt };
				saved.save(next);
				this.#epoch++;
				this.data = next;
				this.version = '';
				this.cancel();
				// Отправка начинается под блокировкой. Потеря вкладки оставит читаемую заявку.
				void this.#dispatch(receipt);
			});
		} catch { this.warning = unsafe; }
		finally {
			this.sending = false;
			this.cancel();
			void this.refresh();
		}
	}

	async #dispatch(sent: Receipt) {
		let runId: string | undefined;
		let reason: string | undefined;
		try { runId = (await this.api.apply(sent.version, sent.idempotency_key)).run_id; }
		catch (error) { reason = refusal(error); }
		if (this.#retired || (!runId && !reason)) return;
		try {
			await navigator.locks.request(PENDING_KEY, () => {
				const saved = this.#read();
				const r = saved.data.receipt;
				if (!r || r.idempotency_key !== sent.idempotency_key) return;
				const receipt: Receipt = runId ? accepted(r, runId)
					: r.runId || r.phase === 'conflict' ? r : { ...r, phase: 'refused', reason };
				const next = { ...saved.data, receipt };
				if (!this.#stopped) {
					this.#epoch++;
					this.data = next;
					if (receipt.phase === 'refused') this.unverified = true;
				}
				saved.save(next);
			});
		} catch { this.warning = unsafe; }
		void this.refresh();
	}
}
