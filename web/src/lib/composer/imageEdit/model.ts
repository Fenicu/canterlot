/** Чистая модель правки изображения: без DOM, без загрузки файлов. */

export interface Point {
  x: number;
  y: number;
}

export interface Size {
  width: number;
  height: number;
}

export interface Rect extends Point, Size {}

export type CropHandle = "nw" | "n" | "ne" | "e" | "se" | "s" | "sw" | "w";

export type MarkColor = "red" | "yellow" | "green" | "blue";

export const MARK_COLORS: readonly MarkColor[] = ["red", "yellow", "green", "blue"];

export interface Stroke {
  color: MarkColor;
  points: Point[];
}

/** Прямая стрелка: наконечник на конце `to`. Координаты в пикселях исходника, как у штриха. */
export interface Arrow {
  color: MarkColor;
  from: Point;
  to: Point;
}

/** Каждое действие знает, как откатить только его. */
export type EditAction = { kind: "crop"; previous: Rect } | { kind: "stroke" } | { kind: "arrow" };

export interface Edit {
  crop: Rect;
  strokes: Stroke[];
  arrows: Arrow[];
  history: EditAction[];
}

export function createEdit(image: Size): Edit {
  return {
    crop: { x: 0, y: 0, width: image.width, height: image.height },
    strokes: [],
    arrows: [],
    history: [],
  };
}

export function setCrop(edit: Edit, rect: Rect, bounds: Size): Edit {
  const crop = clampRect(rect, bounds);
  if (
    crop.x === edit.crop.x &&
    crop.y === edit.crop.y &&
    crop.width === edit.crop.width &&
    crop.height === edit.crop.height
  )
    return edit;
  return {
    ...edit,
    crop,
    history: [...edit.history, { kind: "crop", previous: edit.crop }],
  };
}

export function addStroke(edit: Edit, stroke: Stroke): Edit {
  return {
    ...edit,
    strokes: [...edit.strokes, stroke],
    history: [...edit.history, { kind: "stroke" }],
  };
}

export function addArrow(edit: Edit, arrow: Arrow): Edit {
  return {
    ...edit,
    arrows: [...edit.arrows, arrow],
    history: [...edit.history, { kind: "arrow" }],
  };
}

export function undo(edit: Edit): Edit {
  const last = edit.history.at(-1);
  if (!last) return edit;
  const history = edit.history.slice(0, -1);
  if (last.kind === "crop") return { ...edit, crop: last.previous, history };
  if (last.kind === "arrow") return { ...edit, arrows: edit.arrows.slice(0, -1), history };
  return { ...edit, strokes: edit.strokes.slice(0, -1), history };
}

/** Короче этого (в толщинах линии) жест считается случайным касанием, а не стрелкой. */
const ARROW_MIN_LENGTH = 3;
/** Длина наконечника в толщинах линии; у короткой стрелки ограничена третью её длины. */
const ARROW_HEAD_LENGTH = 5;
/** Полуширина наконечника относительно его длины: чуть шире линии даже у короткой стрелки. */
const ARROW_HEAD_HALF_WIDTH = 0.6;

export function isArrowDrag(from: Point, to: Point, width: number): boolean {
  return Math.hypot(to.x - from.x, to.y - from.y) >= width * ARROW_MIN_LENGTH;
}

export interface ArrowGeometry {
  /** Острие, затем два угла основания. */
  head: [Point, Point, Point];
  /** Конец линии: центр основания наконечника, чтобы круглый конец не торчал за острие. */
  shaftEnd: Point;
  headLength: number;
}

export function arrowGeometry(from: Point, to: Point, width: number): ArrowGeometry {
  const length = Math.hypot(to.x - from.x, to.y - from.y);
  // Нулевая стрелка: направление не определено, наконечник вырождается в точку.
  const dx = length > 0 ? (to.x - from.x) / length : 0;
  const dy = length > 0 ? (to.y - from.y) / length : 0;
  const headLength = Math.min(width * ARROW_HEAD_LENGTH, length / 3);
  const half = headLength * ARROW_HEAD_HALF_WIDTH;
  const base = { x: to.x - dx * headLength, y: to.y - dy * headLength };
  return {
    head: [
      { x: to.x, y: to.y },
      { x: base.x - dy * half, y: base.y + dx * half },
      { x: base.x + dy * half, y: base.y - dx * half },
    ],
    shaftEnd: base,
    headLength,
  };
}

function clamp(value: number, min: number, max: number): number {
  return Math.min(Math.max(value, min), max);
}

/** Прямоугольник целиком внутри изображения, с минимальным размером. */
export function clampRect(rect: Rect, bounds: Size, minSize = 1): Rect {
  const width = clamp(rect.width, Math.min(minSize, bounds.width), bounds.width);
  const height = clamp(rect.height, Math.min(minSize, bounds.height), bounds.height);
  return {
    x: clamp(rect.x, 0, bounds.width - width),
    y: clamp(rect.y, 0, bounds.height - height),
    width,
    height,
  };
}

export function moveRect(rect: Rect, dx: number, dy: number, bounds: Size): Rect {
  return clampRect({ ...rect, x: rect.x + dx, y: rect.y + dy }, bounds);
}

/** Тянет сторону или угол: противоположная сторона остаётся на месте. */
export function resizeRect(
  rect: Rect,
  handle: CropHandle,
  dx: number,
  dy: number,
  bounds: Size,
  minSize = 1,
): Rect {
  let { x, y, width, height } = rect;
  if (handle.includes("w")) {
    const right = x + width;
    x = clamp(x + dx, 0, right - minSize);
    width = right - x;
  }
  if (handle.includes("e")) width = clamp(width + dx, minSize, bounds.width - x);
  if (handle.includes("n")) {
    const bottom = y + height;
    y = clamp(y + dy, 0, bottom - minSize);
    height = bottom - y;
  }
  if (handle.includes("s")) height = clamp(height + dy, minSize, bounds.height - y);
  return { x, y, width, height };
}

/** Вписанное в экран изображение: его прямоугольник в координатах экрана. */
export function fitImage(image: Size, viewport: Size): Rect {
  const scale = Math.min(viewport.width / image.width, viewport.height / image.height);
  const width = image.width * scale;
  const height = image.height * scale;
  return { x: (viewport.width - width) / 2, y: (viewport.height - height) / 2, width, height };
}

export function toImagePoint(point: Point, view: Rect, image: Size): Point {
  return {
    x: clamp(((point.x - view.x) * image.width) / view.width, 0, image.width),
    y: clamp(((point.y - view.y) * image.height) / view.height, 0, image.height),
  };
}

export function toScreenPoint(point: Point, view: Rect, image: Size): Point {
  return {
    x: view.x + (point.x * view.width) / image.width,
    y: view.y + (point.y * view.height) / image.height,
  };
}

/** Толщина обводки в пикселях исходника: видна и на большом снимке. */
export function strokeWidth(image: Size): number {
  return Math.max(2, Math.round(Math.min(image.width, image.height) * 0.006));
}

export const EDITABLE_MIMES: ReadonlySet<string> = new Set([
  "image/png",
  "image/jpeg",
  "image/webp",
]);

/** Предел сторона*сторона, который принимает canvas на iOS. */
export const MAX_IMAGE_PIXELS = 16_777_216;

/** Картинку такого размера canvas осилит и на iOS. */
export function editableSize(size: Size): boolean {
  return size.width > 0 && size.height > 0 && size.width * size.height <= MAX_IMAGE_PIXELS;
}

export interface OutputPlan {
  width: number;
  height: number;
  mime: string;
  name: string;
  quality?: number;
}

/** Обрезка без уменьшения: размер, тип и имя будущего файла. */
export function outputPlan(name: string, type: string, image: Size, crop: Rect): OutputPlan {
  const x = clamp(Math.round(crop.x), 0, image.width);
  const y = clamp(Math.round(crop.y), 0, image.height);
  const width = clamp(Math.round(crop.width), 1, image.width - x);
  const height = clamp(Math.round(crop.height), 1, image.height - y);
  if (type === "image/jpeg")
    return { width, height, mime: type, name, quality: 0.92 };
  if (type === "image/webp")
    return { width, height, mime: "image/png", name: name.replace(/\.[^./\\]+$/, "") + ".png" };
  return { width, height, mime: "image/png", name };
}
