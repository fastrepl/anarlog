const EDITOR_WIDTH_PREFIX = "char-editor-width=";
const MIN_EDITOR_WIDTH = 15;
const MAX_EDITOR_WIDTH = 100;

function clampEditorWidth(value: number) {
  return Math.min(MAX_EDITOR_WIDTH, Math.max(MIN_EDITOR_WIDTH, value));
}

function normalizeEditorWidth(value: unknown) {
  if (typeof value !== "number" || Number.isNaN(value)) {
    return null;
  }

  return clampEditorWidth(Math.round(value));
}

function serializeImageTitleMetadata({
  editorWidth,
  title,
}: {
  editorWidth?: unknown;
  title?: string | null;
}) {
  const normalizedTitle = title || null;
  const normalizedWidth = normalizeEditorWidth(editorWidth);

  if (!normalizedWidth) {
    return normalizedTitle;
  }

  return normalizedTitle
    ? `${EDITOR_WIDTH_PREFIX}${normalizedWidth}|${normalizedTitle}`
    : `${EDITOR_WIDTH_PREFIX}${normalizedWidth}`;
}

export function serializeMarkdownImage({
  src,
  alt,
  title,
  editorWidth,
  escapeAlt = (value) => value.replace(/]/g, "\\]"),
}: {
  src?: string | null;
  alt?: string | null;
  title?: string | null;
  editorWidth?: unknown;
  escapeAlt?: (value: string) => string;
}) {
  const escapedAlt = escapeAlt(alt || "");
  const escapedSrc = src ? src.replace(/[()]/g, "\\$&") : "";
  const metadataTitle = serializeImageTitleMetadata({ editorWidth, title });
  const titlePart = metadataTitle
    ? ` "${metadataTitle.replace(/"/g, '\\"')}"`
    : "";

  return `![${escapedAlt}](${escapedSrc}${titlePart})`;
}
