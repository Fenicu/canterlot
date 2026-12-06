/** Рисование штрихов и стрелок на canvas: одно и то же для экрана редактора и для итогового файла. */
import { arrowGeometry, type Edit, type MarkColor, type Point, type Rect, type Size } from "./model.js";

export interface MarkPaint {
  colors: Record<MarkColor, string>;
  outline: string;
}

/** Перевод точки исходника в точку холста и во сколько раз растягивается толщина. */
export interface MarkTransform {
  map: (point: Point) => Point;
  scale: number;
}

/** Итоговый файл: сдвиг на угол обрезки и масштаб к размеру результата. */
export function cropTransform(crop: Rect, output: Size): MarkTransform {
  const kx = output.width / crop.width;
  const ky = output.height / crop.height;
  return {
    map: (point) => ({ x: (point.x - crop.x) * kx, y: (point.y - crop.y) * ky }),
    scale: (kx + ky) / 2,
  };
}

/** Окантовка шире цветной линии на пиксель с каждой стороны: метка видна на любом фоне. */
const OUTLINE_PAD = 2;

function line(ctx: CanvasRenderingContext2D, points: Point[]): void {
  if (points.length === 0) return;
  ctx.beginPath();
  ctx.moveTo(points[0]!.x, points[0]!.y);
  for (const point of points.slice(1)) ctx.lineTo(point.x, point.y);
  if (points.length === 1) ctx.lineTo(points[0]!.x + 0.01, points[0]!.y + 0.01);
  ctx.stroke();
}

/**
 * Рисует штрихи, затем стрелки поверх. `width` — толщина линии в пикселях исходника;
 * вызывающий уже добавил к `edit` текущий, ещё не завершённый штрих или стрелку, если они есть.
 */
export function drawMarks(
  ctx: CanvasRenderingContext2D,
  edit: Pick<Edit, "strokes" | "arrows">,
  paint: MarkPaint,
  transform: MarkTransform,
  width: number,
): void {
  const lineWidth = width * transform.scale;
  ctx.lineCap = "round";
  ctx.lineJoin = "round";
  for (const stroke of edit.strokes) {
    const points = stroke.points.map(transform.map);
    ctx.strokeStyle = paint.outline;
    ctx.lineWidth = lineWidth + OUTLINE_PAD;
    line(ctx, points);
    ctx.strokeStyle = paint.colors[stroke.color];
    ctx.lineWidth = lineWidth;
    line(ctx, points);
  }
  for (const arrow of edit.arrows) {
    const geometry = arrowGeometry(transform.map(arrow.from), transform.map(arrow.to), lineWidth);
    const start = transform.map(arrow.from);
    const [tip, left, right] = geometry.head;
    const head = (): void => {
      ctx.beginPath();
      ctx.moveTo(left.x, left.y);
      ctx.lineTo(tip.x, tip.y);
      ctx.lineTo(right.x, right.y);
      ctx.closePath();
    };
    ctx.strokeStyle = paint.outline;
    ctx.fillStyle = paint.outline;
    ctx.lineWidth = lineWidth + OUTLINE_PAD;
    line(ctx, [start, geometry.shaftEnd]);
    head();
    ctx.fill();
    ctx.stroke();
    ctx.strokeStyle = paint.colors[arrow.color];
    ctx.fillStyle = paint.colors[arrow.color];
    ctx.lineWidth = lineWidth;
    line(ctx, [start, geometry.shaftEnd]);
    head();
    ctx.fill();
  }
}
