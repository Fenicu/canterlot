import { describe, expect, it } from 'vitest';
import {
  addArrow,
  addStroke,
  arrowGeometry,
  createEdit,
  isArrowDrag,
  setCrop,
  undo,
  type Arrow
} from '#lib/composer/imageEdit/model.js';

const bounds = { width: 400, height: 200 };
const arrow: Arrow = { color: 'red', from: { x: 10, y: 20 }, to: { x: 110, y: 20 } };
const stroke = { color: 'blue' as const, points: [{ x: 1, y: 2 }, { x: 3, y: 4 }] };

describe('arrow geometry', () => {
  it('puts the tip on the end point and the base behind it along the line', () => {
    const { head, shaftEnd } = arrowGeometry(arrow.from, arrow.to, 4);
    expect(head[0]).toEqual({ x: 110, y: 20 });
    // Основание наконечника перпендикулярно линии: обе точки на одном x левее острия.
    expect(head[1]!.x).toBeCloseTo(head[2]!.x);
    expect(head[1]!.x).toBeLessThan(110);
    expect(head[1]!.y + head[2]!.y).toBeCloseTo(40);
    expect(shaftEnd.y).toBeCloseTo(20);
    expect(shaftEnd.x).toBeCloseTo(head[1]!.x);
  });

  it('follows the direction of an arrow drawn at an angle', () => {
    const { head } = arrowGeometry({ x: 0, y: 0 }, { x: 0, y: 100 }, 4);
    expect(head[0]).toEqual({ x: 0, y: 100 });
    expect(head[1]!.y).toBeCloseTo(head[2]!.y);
    expect(head[1]!.y).toBeLessThan(100);
    expect(head[1]!.x + head[2]!.x).toBeCloseTo(0);
  });

  it('sizes the head from the line width on a long arrow', () => {
    const { headLength } = arrowGeometry({ x: 0, y: 0 }, { x: 1000, y: 0 }, 4);
    expect(headLength).toBeCloseTo(20);
    expect(arrowGeometry({ x: 0, y: 0 }, { x: 1000, y: 0 }, 8).headLength).toBeCloseTo(40);
  });

  it('caps the head at a third of a short arrow', () => {
    const { headLength, head } = arrowGeometry({ x: 0, y: 0 }, { x: 30, y: 0 }, 10);
    expect(headLength).toBeCloseTo(10);
    expect(head[0]).toEqual({ x: 30, y: 0 });
    expect(head[1]!.x).toBeCloseTo(20);
  });

  it('survives a zero-length arrow without NaN', () => {
    const { head, shaftEnd } = arrowGeometry({ x: 5, y: 5 }, { x: 5, y: 5 }, 4);
    for (const point of [...head, shaftEnd]) {
      expect(Number.isFinite(point.x)).toBe(true);
      expect(Number.isFinite(point.y)).toBe(true);
    }
  });
});

describe('arrow drag threshold', () => {
  it('ignores a drag shorter than three line widths', () => {
    expect(isArrowDrag({ x: 0, y: 0 }, { x: 11, y: 0 }, 4)).toBe(false);
    expect(isArrowDrag({ x: 0, y: 0 }, { x: 0, y: 0 }, 4)).toBe(false);
    expect(isArrowDrag({ x: 0, y: 0 }, { x: 9, y: 9 }, 4)).toBe(true);
  });

  it('accepts a drag of exactly three line widths', () => {
    expect(isArrowDrag({ x: 0, y: 0 }, { x: 12, y: 0 }, 4)).toBe(true);
  });
});

describe('arrows in the edit history', () => {
  it('starts without arrows', () => {
    expect(createEdit(bounds).arrows).toEqual([]);
  });

  it('undoes strokes and arrows in the order they were drawn', () => {
    const first = addStroke(createEdit(bounds), stroke);
    const second = addArrow(first, arrow);
    const third = addStroke(second, { ...stroke, color: 'green' });
    const fourth = addArrow(third, { ...arrow, color: 'yellow' });
    expect(fourth.history.map((action) => action.kind)).toEqual(['stroke', 'arrow', 'stroke', 'arrow']);

    const one = undo(fourth);
    expect(one.arrows).toEqual([arrow]);
    expect(one.strokes).toHaveLength(2);
    const two = undo(one);
    expect(two.strokes).toEqual([stroke]);
    expect(two.arrows).toEqual([arrow]);
    const three = undo(two);
    expect(three.arrows).toEqual([]);
    expect(three.strokes).toEqual([stroke]);
    expect(undo(three).strokes).toEqual([]);
  });

  it('keeps arrows in image coordinates when the crop changes and when it is undone', () => {
    const drawn = addArrow(createEdit(bounds), arrow);
    const cropped = setCrop(drawn, { x: 50, y: 0, width: 200, height: 100 }, bounds);
    expect(cropped.arrows).toEqual([arrow]);
    const afterUndo = undo(cropped);
    expect(afterUndo.arrows).toEqual([arrow]);
    expect(afterUndo.crop).toEqual({ x: 0, y: 0, width: 400, height: 200 });
  });
});
