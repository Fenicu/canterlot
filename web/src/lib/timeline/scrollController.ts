import { cell } from "#lib/stores/cell.svelte.js";

const PIN_PX = 48;
/** Сколько после колеса, касания или клавиши прокрутка ещё считается рукой владельца: инерция и плавная прокрутка идут дольше самого жеста. */
const INTENT_MS = 400;
/** Жест владельца живёт ещё и это число кадров: под нагрузкой кадр дольше всего срока в миллисекундах, и решение о прижатии успевало забыть про жест. */
const INTENT_FRAMES = 3;
/** Прижатие на промежуточной раскладке доходит событием прокрутки не позже следующего кадра после правки ленты. */
const CHANGE_FRAMES = 2;

/** Содержимое хвоста выросло: по этому поводу можно плавно сдвинуть уже видимые строки. */
export type FollowReason = "tail-growth" | "content";

export interface ScrollHooks {
  /** Автоматическая доводка прижатой ленты сдвинула scrollTop на delta пикселей. */
  onFollow?: (delta: number, reason: FollowReason) => void;
  /** Владелец взял ленту, раскрытие или прыжок: временный сдвиг строк пора снять. */
  onInterrupt?: () => void;
}

/**
 * Держит ленту у низа, пока владелец сам не уведёт её вверх.
 *
 * Уход вверх — это прокрутка, за которой стоит жест владельца: колесо, касание, клавиша или полоса
 * прокрутки. Браузер двигает scrollTop и сам: прижимает его к пределу на промежуточной раскладке,
 * когда хвост на миг короче, а к событию прокрутки высота уже другая. По одному положению такое
 * не отличить от владельца, поэтому подъём без жеста на изменившейся ленте возвращает её к низу.
 * Подъём без жеста на неизменной ленте остаётся прокруткой владельца: так двигают ленту
 * программы чтения экрана и тесты.
 */
export class ScrollController {
  readonly #pinned = cell(true);
  readonly #showJump = cell(false);
  readonly #el: HTMLElement;
  #last = 0;
  #lastHeight = 0;
  #lastView = 0;
  #target: number | null = null;
  /** Сколько кадров ещё считать раскладку ленты свежей после правки строк, распорок или размера. */
  #changing = 0;
  #frame = 0;
  #touching = false;
  #dragging = false;
  #intentUntil = 0;
  /** Сколько кадров ещё считать жест владельца свежим, как бы долго они ни длились. */
  #intentFrames = 0;
  #intentFrame = 0;
  #observer: ResizeObserver | null = null;
  #mutations: MutationObserver | null = null;
  #off: (() => void)[] = [];
  readonly #hooks: ScrollHooks;

  constructor(el: HTMLElement, hooks: ScrollHooks = {}) {
    this.#el = el;
    this.#hooks = hooks;
    this.#last = el.scrollTop;
    this.#remember();
    this.#listen(el, "scroll", () => this.#readScroll());
    this.#listen(el, "wheel", () => this.#intent());
    this.#listen(el, "touchstart", () => {
      this.#touching = true;
      this.#intent();
    });
    this.#listen(el, "touchmove", () => this.#intent());
    const lift = () => {
      if (!this.#touching && !this.#dragging) return;
      this.#touching = false;
      this.#dragging = false;
      // Инерция после отпускания пальца ещё несёт ленту: это та же прокрутка владельца.
      this.#intent();
      // Отпустили у низа — лента снова держится хвоста; отпустили выше — остаётся владельцу.
      if (this.#gap() <= PIN_PX) {
        this.#pinned.set(true);
        this.#showJump.set(false);
      }
    };
    this.#listen(el, "touchend", lift);
    this.#listen(el, "touchcancel", lift);
    // Клавиши прокрутки и переход фокуса двигают ленту рукой владельца.
    this.#listen(el, "keydown", () => this.#intent());
    this.#listen(el, "focusin", () => this.#intent());
    // Нажатие по самой ленте, а не по строке в ней, — это полоса прокрутки.
    this.#listen(el, "pointerdown", (event) => {
      if (event.target !== el) return;
      this.#dragging = true;
      this.#intent();
    });
    if (typeof window !== "undefined") this.#listen(window, "pointerup", lift);
    if (typeof ResizeObserver !== "undefined") {
      this.#observer = new ResizeObserver(() => this.onContentChange("resize"));
      this.#observer.observe(el);
    }
    if (typeof MutationObserver !== "undefined" && typeof Node !== "undefined" && el instanceof Node) {
      this.#mutations = new MutationObserver(() => this.#touch());
      // Распорки окна меняют высоту через style: промежуточная раскладка бывает и без новых строк.
      // Текст не в счёт: часы хода тикают каждую секунду, а раскладку правят строки и стили.
      this.#mutations.observe(el, { childList: true, subtree: true, attributes: true, attributeFilter: ["style", "class", "hidden", "open"] });
    }
  }

  get pinned(): boolean {
    return this.#pinned.get();
  }

  get showJump(): boolean {
    return this.#showJump.get();
  }

  /**
   * Жест владельца ещё идёт: колесо, касание, клавиша или инерция после них.
   * Пока он идёт, рост хвоста не тянет ленту из-под пальца.
   */
  get ownerActive(): boolean {
    return this.#touching || this.#dragging || this.#now() < this.#intentUntil || this.#intentFrames > 0;
  }

  onContentChange(
    kind: "tail-growth" | "prepend" | "height-above" | "resize" | "content",
  ): void {
    this.#touch();
    if (kind === "prepend" || kind === "height-above") {
      this.#hooks.onInterrupt?.();
      return;
    }
    if (this.pinned) this.#toBottom(false, kind);
    if (this.pinned) return;
    // Хвост вырос, а окно уже не прижато: показываем кнопку возврата.
    if (kind !== "tail-growth" && kind !== "content") return;
    if (this.#gap() <= PIN_PX) this.#pinned.set(true);
    else this.#showJump.set(true);
  }

  /** За низом уже следят замеры. Дельта не должна прижимать ленту под пальцем. */
  onStreamGrowth(): void {
    if (!this.pinned && !this.showJump && this.#gap() > PIN_PX) this.#showJump.set(true);
  }

  ownScroll(top: number): void {
    this.#el.scrollTop = top;
    this.#last = this.#el.scrollTop;
    this.#target = this.#last;
    this.#remember();
  }

  /**
   * Прерванный сдвиг строк переносится в положение прокрутки: содержимое остаётся
   * на том же месте экрана, а движение дальше не тянет ленту за владельца.
   */
  absorbShift(offset: number): void {
    if (!(offset > 0.01)) return;
    // До события scroll браузер уже мог сдвинуть ленту. Зазор от снятого
    // transform к этому движению не относится и сам прижатие не меняет.
    const top = this.#el.scrollTop;
    if (this.ownerActive && top + 1 < this.#last) this.#pinned.set(false);
    this.ownScroll(top - offset);
  }

  /** Владелец раскрыл строку: окно перестаёт следовать за хвостом до возвращения вниз. */
  release(): void {
    this.#hooks.onInterrupt?.();
    this.#pinned.set(false);
  }

  jumpToBottom(): void {
    this.#hooks.onInterrupt?.();
    this.#pinned.set(true);
    this.#showJump.set(false);
    this.#toBottom(true);
  }

  destroy(): void {
    for (const off of this.#off.splice(0)) off();
    this.#observer?.disconnect();
    this.#mutations?.disconnect();
    if (this.#frame) cancelAnimationFrame(this.#frame);
    if (this.#intentFrame) cancelAnimationFrame(this.#intentFrame);
  }

  #listen(target: EventTarget, type: string, fn: (event: Event) => void): void {
    target.addEventListener(type, fn, { passive: true });
    this.#off.push(() => target.removeEventListener(type, fn));
  }

  #now(): number {
    return typeof performance === "undefined" ? Date.now() : performance.now();
  }

  #touch(): void {
    // Счёт в кадрах, а не в миллисекундах: на медленном телефоне кадр длится дольше любого порога.
    this.#changing = CHANGE_FRAMES;
    if (this.#frame || typeof requestAnimationFrame === "undefined") return;
    const step = () => {
      this.#changing -= 1;
      this.#frame = this.#changing > 0 ? requestAnimationFrame(step) : 0;
    };
    this.#frame = requestAnimationFrame(step);
  }

  #intent(): void {
    this.#intentUntil = this.#now() + INTENT_MS;
    this.#hooks.onInterrupt?.();
    if (typeof requestAnimationFrame === "undefined") return;
    this.#intentFrames = INTENT_FRAMES;
    if (this.#intentFrame) return;
    const step = () => {
      this.#intentFrames = Math.max(0, this.#intentFrames - 1);
      // После касания мог остаться зазор от въезда или от роста под пальцем.
      // Нового замера может уже не быть. Отпускание само запустит эту проверку.
      const resume = this.pinned && !this.#touching && !this.#dragging;
      if (this.#intentFrames > 0 || (resume && this.ownerActive)) {
        this.#intentFrame = requestAnimationFrame(step);
        return;
      }
      this.#intentFrame = 0;
      if (resume && this.#gap() > 1) this.#toBottom(false, "content");
    };
    this.#intentFrame = requestAnimationFrame(step);
  }

  #owner(): boolean {
    if (this.#touching || this.#dragging || this.#now() < this.#intentUntil || this.#intentFrames > 0) {
      // Пока лента едет под жестом, инерция продлевает его.
      this.#intent();
      return true;
    }
    const { scrollHeight: height, clientHeight: view } = this.#el;
    return this.#changing === 0 && height === this.#lastHeight && view === this.#lastView;
  }

  #toBottom(explicit = false, kind?: "tail-growth" | "prepend" | "height-above" | "resize" | "content"): void {
    // Прокрутка идёт в том же кадре, что и рост текста: иначе кадр рисуется
    // с подвалом ниже низа, а следующий кадр рывком возвращает его на место.
    if (!this.pinned) return;
    // Событие scroll могло ещё не дойти: владелец уже сдвинул ленту, и решение
    // «прижато» нельзя брать из прошлого кадра, иначе подвал уедет к низу.
    if (!explicit && this.#el.scrollTop !== this.#last) this.#readScroll();
    if (!this.pinned) return;
    // Жест владельца ведёт ленту сам: рост под пальцем не тянет её к низу.
    if (!explicit && this.ownerActive) return;
    const before = this.#el.scrollTop;
    this.ownScroll(this.#el.scrollHeight);
    const delta = this.#el.scrollTop - before;
    if (
      !explicit &&
      delta > 0 &&
      (kind === "tail-growth" || kind === "content")
    )
      this.#hooks.onFollow?.(delta, kind);
  }

  /** Геометрия запоминается вместе с положением: другая высота к событию прокрутки значит, что scrollTop мог сдвинуть браузер. */
  #remember(): void {
    this.#lastHeight = this.#el.scrollHeight;
    this.#lastView = this.#el.clientHeight;
  }

  #gap(): number {
    return this.#el.scrollHeight - this.#el.clientHeight - this.#el.scrollTop;
  }

  #readScroll(): void {
    const top = this.#el.scrollTop;
    const own = this.#target !== null && Math.abs(top - this.#target) <= 1;
    this.#target = null;
    // Событие от поправки раскладки не возвращает к хвосту после release().
    if (own) return;
    const up = top + 1 < this.#last;
    const owner = up && this.#owner();
    if (up && !owner && this.pinned) {
      // Браузер прижал scrollTop на промежуточной раскладке: лента остаётся у низа.
      this.ownScroll(this.#el.scrollHeight);
      return;
    }
    this.#last = top;
    this.#remember();
    if (owner) {
      // Продолжение жеста не отменяет уже пришедшие сообщения.
      this.#pinned.set(false);
      return;
    }
    if (this.#gap() <= PIN_PX) {
      // Палец на ленте: прижатие подождёт его конца, иначе следующая правка высоты
      // дёрнет ленту к низу из-под пальца.
      if (this.#touching || this.#dragging) return;
      this.#pinned.set(true);
      this.#showJump.set(false);
    }
  }
}
