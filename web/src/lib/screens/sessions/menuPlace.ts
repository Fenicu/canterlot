/** Меню целиком на экране: под строкой, иначе над ней, иначе поверх неё у нижнего края списка. */
export function menuTop(place: { full: number; height: number; rowTop: number; rowBottom: number }): number {
  const { full, height, rowTop, rowBottom } = place;
  let top: number;
  if (full <= height - rowBottom) top = rowBottom;
  else if (full <= rowTop) top = rowTop - full;
  else top = Math.max(0, height - full);
  const limit = Math.max(0, height - Math.min(full, height));
  return Math.min(Math.max(0, top), limit);
}
