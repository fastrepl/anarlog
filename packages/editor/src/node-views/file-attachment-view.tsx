import {
  type NodeViewComponentProps,
  useEditorEventCallback,
} from "@handlewithcare/react-prosemirror";
import type { NodeSpec } from "prosemirror-model";
import { forwardRef } from "react";

import {
  ArrowSquareOut,
  File,
  FileText,
  FileXls,
  Image,
  X,
} from "@anlg/ui/components/icons";
import { cn } from "@anlg/utils";

import {
  useAttachmentEditingEnabled,
  useAttachmentOpener,
  useAttachmentResolver,
} from "./attachment-resolver";
import { getSafeNodePos } from "./error-boundary";

const MIME_ICON_MAP: Record<string, typeof File> = {
  "application/pdf": FileText,
  "text/plain": FileText,
  "text/csv": FileXls,
  "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet": FileXls,
  "application/vnd.ms-excel": FileXls,
  "application/vnd.openxmlformats-officedocument.wordprocessingml.document":
    FileText,
  "application/msword": FileText,
};

function getFileIcon(mimeType: string) {
  if (mimeType.startsWith("image/")) return Image;
  return MIME_ICON_MAP[mimeType] ?? File;
}

function formatFileSize(bytes: number | null): string {
  if (bytes == null) return "";
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

export const fileAttachmentNodeSpec: NodeSpec = {
  group: "block",
  draggable: true,
  atom: true,
  selectable: true,
  attrs: {
    attachmentId: { default: null },
    sharedAttachmentId: { default: null },
    name: { default: "" },
    mimeType: { default: "" },
    src: { default: null },
    path: { default: null },
    size: { default: null },
  },
  parseDOM: [
    {
      tag: 'div[data-type="file-attachment"]',
      getAttrs(dom) {
        const el = dom as HTMLElement;
        return {
          attachmentId: el.getAttribute("data-attachment-id"),
          sharedAttachmentId: el.getAttribute("data-shared-attachment-id"),
          name: el.getAttribute("data-name"),
          mimeType: el.getAttribute("data-mime-type"),
          src: el.getAttribute("data-src"),
          size: el.getAttribute("data-size")
            ? Number(el.getAttribute("data-size"))
            : null,
        };
      },
    },
  ],
  toDOM(node) {
    const attrs: Record<string, string> = {
      "data-type": "file-attachment",
    };
    if (node.attrs.attachmentId) {
      attrs["data-attachment-id"] = node.attrs.attachmentId;
    }
    if (node.attrs.sharedAttachmentId) {
      attrs["data-shared-attachment-id"] = node.attrs.sharedAttachmentId;
    }
    if (node.attrs.name) attrs["data-name"] = node.attrs.name;
    if (node.attrs.mimeType) attrs["data-mime-type"] = node.attrs.mimeType;
    if (node.attrs.src) attrs["data-src"] = node.attrs.src;
    if (node.attrs.size != null) attrs["data-size"] = String(node.attrs.size);
    return ["div", attrs, node.attrs.name || "attachment"];
  },
};

export const FileAttachmentView = forwardRef<
  HTMLDivElement,
  NodeViewComponentProps
>(function FileAttachmentView({ nodeProps, ...htmlAttrs }, ref) {
  const { node, getPos } = nodeProps;
  const resolveAttachment = useAttachmentResolver();
  const openAttachment = useAttachmentOpener();
  const attachmentEditingEnabled = useAttachmentEditingEnabled();
  const attachmentId =
    typeof node.attrs.sharedAttachmentId === "string"
      ? node.attrs.sharedAttachmentId
      : node.attrs.attachmentId;
  const resolvedAttachment =
    typeof attachmentId === "string" ? resolveAttachment?.(attachmentId) : null;
  const { name, mimeType, size } = node.attrs;
  const src = resolvedAttachment?.src ?? node.attrs.src;
  const path = resolvedAttachment?.path ?? node.attrs.path;

  const Icon = getFileIcon(mimeType ?? "");
  const sizeLabel = formatFileSize(size);
  const displayName =
    name && name.length > 60 ? name.slice(0, 60) + "\u2026" : name || "file";

  const handleRemove = useEditorEventCallback((view) => {
    if (!view || !attachmentEditingEnabled || !view.editable) return;
    const pos = getSafeNodePos(getPos);
    if (pos === null) return;

    view.dispatch(view.state.tr.delete(pos, pos + node.nodeSize));
    view.focus();
  });

  const handleOpen = () => {
    if (!path) return;
    if (openAttachment) {
      void openAttachment(path);
      return;
    }
    if (path.startsWith("https://")) {
      window.open(path, "_blank", "noopener,noreferrer");
    }
  };

  const isImage = typeof mimeType === "string" && mimeType.startsWith("image/");

  return (
    <div ref={ref} {...htmlAttrs}>
      <div
        contentEditable={false}
        suppressContentEditableWarning
        className={cn([
          "group border-border bg-muted my-1 flex items-center gap-3 rounded-xl border px-3 py-2.5",
          "hover:border-border hover:bg-accent",
          "transition-colors",
        ])}
      >
        {isImage && src ? (
          <img
            src={src}
            alt={name}
            className="h-10 w-10 shrink-0 rounded-md object-cover"
          />
        ) : (
          <div className="bg-accent/60 flex h-10 w-10 shrink-0 items-center justify-center rounded-md">
            <Icon size={20} className="text-muted-foreground" />
          </div>
        )}

        <div className="min-w-0 flex-1">
          <div className="text-muted-foreground truncate text-sm font-medium">
            {displayName}
          </div>
          {sizeLabel && (
            <div className="text-muted-foreground text-xs">{sizeLabel}</div>
          )}
        </div>

        <div className="flex shrink-0 items-center gap-1 opacity-0 transition-opacity group-hover:opacity-100">
          {src && (
            <button
              type="button"
              onMouseDown={(e) => {
                e.preventDefault();
                e.stopPropagation();
                handleOpen();
              }}
              className="hover:bg-accent rounded-full p-1"
              title="Open file"
            >
              <ArrowSquareOut size={14} className="text-muted-foreground" />
            </button>
          )}
          {attachmentEditingEnabled ? (
            <button
              type="button"
              onMouseDown={(e) => {
                e.preventDefault();
                e.stopPropagation();
                handleRemove();
              }}
              className="hover:bg-accent rounded-full p-1"
              title="Remove attachment"
            >
              <X size={14} className="text-muted-foreground" />
            </button>
          ) : null}
        </div>
      </div>
    </div>
  );
});
