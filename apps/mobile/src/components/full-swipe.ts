export const FULL_SWIPE_RATIO = 0.6;

export function fullSwipeAction(
  travel: number,
  width: number,
): "delete" | "moveToFolder" | null {
  if (width <= 0) return null;
  if (travel <= -width * FULL_SWIPE_RATIO) return "delete";
  if (travel >= width * FULL_SWIPE_RATIO) return "moveToFolder";
  return null;
}
