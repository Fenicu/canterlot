import { describe, expect, it } from 'vitest';
import { addArrow, addStroke, createEdit, setCrop, arrowGeometry } from '#lib/composer/imageEdit/model.js';
import { cropTransform, drawMarks, type MarkPaint } from '#lib/composer/imageEdit/marks.js';

type Call = [string, ...unknown[]];

/** Записывающий контекст: порядок и аргументы вызовов важнее пикселей. */
function recorder(): { ctx: CanvasRenderingContext2D; calls: Call[] } {
  const calls: Call[] = [];
  const target: Record<string, unknown> = {};
  const ctx = new Proxy(target, {
    get(_, name: string) {
      return (...args: unknown[]) => void calls.push([name, ...args]);
    },
    set(_, name: string, value: unknown) {
      calls.push([`set ${name}`, value]);
      return true;
    }
  }) as unknown as CanvasRenderingContext2D;
  return { ctx, calls };
}

const paint: MarkPaint = {
  colors: { red: '#f00', yellow: '#ff0', green: '#0f0', blue: '#00f' },
  outline: '#000'
};
const image = { width: 400, height: 200 };

describe('export transform', () => {
  it('shifts image points by the crop origin and scales to the output size', () => {
    const crop = { x: 50, y: 20, width: 200, height: 100 };
    const transform = cropTransform(crop, { width: 400, height: 200 });
    expect(transform.map({ x: 50, y: 20 })).toEqual({ x: 0, y: 0 });
    expect(transform.map({ x: 150, y: 70 })).toEqual({ x: 200, y: 100 });
    expect(transform.scale).toBeCloseTo(2);
  });

  it('is the identity for an uncropped image', () => {
    const transform = cropTransform({ x: 0, y: 0, width: 400, height: 200 }, { width: 400, height: 200 });
    expect(transform.map({ x: 7, y: 9 })).toEqual({ x: 7, y: 9 });
    expect(transform.scale).toBe(1);
  });
});

describe('drawing marks', () => {
  it('draws an arrow shifted by the crop: line to the head base, then a filled head at the tip', () => {
    const arrow = { color: 'green' as const, from: { x: 60, y: 30 }, to: { x: 160, y: 30 } };
    const crop = { x: 50, y: 20, width: 200, height: 100 };
    const edit = setCrop(addArrow(createEdit(image), arrow), crop, image);
    const { ctx, calls } = recorder();
    drawMarks(ctx, edit, paint, cropTransform(edit.crop, { width: 200, height: 100 }), 4);

    const moves = calls.filter(([name]) => name === 'moveTo');
    expect(moves[0]).toEqual(['moveTo', 10, 10]);
    const expected = arrowGeometry({ x: 10, y: 10 }, { x: 110, y: 10 }, 4);
    const lines = calls.filter(([name]) => name === 'lineTo');
    expect(lines.some(([, x, y]) => x === expected.shaftEnd.x && y === expected.shaftEnd.y)).toBe(true);
    expect(lines.some(([, x, y]) => x === 110 && y === 10)).toBe(true);
    expect(calls).toContainEqual(['set fillStyle', '#0f0']);
    expect(calls.some(([name]) => name === 'fill')).toBe(true);
    expect(calls).toContainEqual(['set lineWidth', 4]);
  });

  it('draws a stroke as before: outline two units wider, then the colour', () => {
    const edit = addStroke(createEdit(image), { color: 'red', points: [{ x: 0, y: 0 }, { x: 10, y: 10 }] });
    const { ctx, calls } = recorder();
    drawMarks(ctx, edit, paint, cropTransform(edit.crop, image), 3);
    const widths = calls.filter(([name]) => name === 'set lineWidth').map(([, value]) => value);
    expect(widths).toEqual([5, 3]);
    const styles = calls.filter(([name]) => name === 'set strokeStyle').map(([, value]) => value);
    expect(styles).toEqual(['#000', '#f00']);
  });

  it('draws strokes before arrows and nothing for an empty edit', () => {
    const empty = recorder();
    drawMarks(empty.ctx, createEdit(image), paint, cropTransform(createEdit(image).crop, image), 3);
    expect(empty.calls.filter(([name]) => name === 'stroke' || name === 'fill')).toEqual([]);

    const edit = addStroke(
      addArrow(createEdit(image), { color: 'red', from: { x: 0, y: 0 }, to: { x: 50, y: 0 } }),
      { color: 'blue', points: [{ x: 1, y: 1 }, { x: 2, y: 2 }] }
    );
    const { ctx, calls } = recorder();
    drawMarks(ctx, edit, paint, cropTransform(edit.crop, image), 3);
    const firstFill = calls.findIndex(([name]) => name === 'fill');
    const firstMove = calls.findIndex(([name]) => name === 'moveTo');
    expect(firstMove).toBeLessThan(firstFill);
    expect(calls.find(([name]) => name === 'moveTo')).toEqual(['moveTo', 1, 1]);
  });
});
