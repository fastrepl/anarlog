export function renamedTitle(input: string, current: string): string | null {
  const title = input.trim();
  return title && title !== current.trim() ? title : null;
}
