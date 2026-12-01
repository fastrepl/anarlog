import { z } from "zod";

const MAX_BODY_BYTES = 2 * 1024 * 1024;
const MAX_BODY_DEPTH = 64;
const MAX_BODY_NODES = 50_000;
const MAX_TITLE_BYTES = 4096;

export const shareIdSchema = z.string().uuid();
export const shareLinkIdSchema = z.string().uuid();
export const invitationIdSchema = z.string().uuid();
export const publicShareSlugSchema = z.string().regex(/^s_[0-9a-f]{32}$/);
export const linkSharePreviewTokenSchema = z.string().regex(/^[0-9a-f]{64}$/);
const handoffRequestIdSchema = z
  .string()
  .regex(
    /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/,
  );
export const sharedNoteDesktopSchemeSchema = z
  .enum([
    "anarlog",
    "anarlog-staging",
    "anarlog-nightly",
    "anarlog-dev",
    "hyprnote",
    "hyprnote-staging",
    "hyprnote-nightly",
    "hypr",
  ])
  .catch("anarlog")
  .default("anarlog");
export type SharedNoteDesktopScheme = z.infer<
  typeof sharedNoteDesktopSchemeSchema
>;

export function buildSharedNoteWebPath(
  pathname: string,
  scheme: SharedNoteDesktopScheme = "anarlog",
) {
  const parsedScheme = sharedNoteDesktopSchemeSchema.parse(scheme);
  return parsedScheme === "anarlog"
    ? pathname
    : `${pathname}?scheme=${parsedScheme}`;
}

export function buildAccountShareDeepLink(
  shareId: string,
  scheme: SharedNoteDesktopScheme = "anarlog",
) {
  const parsedShareId = shareIdSchema.parse(shareId);
  const parsedScheme = sharedNoteDesktopSchemeSchema.parse(scheme);
  return `${parsedScheme}://share/open?mode=account&share_id=${parsedShareId}`;
}

export function buildShareHandoffDeepLink(
  requestId: string,
  scheme: SharedNoteDesktopScheme = "anarlog",
) {
  const parsedRequestId = handoffRequestIdSchema.parse(requestId);
  const parsedScheme = sharedNoteDesktopSchemeSchema.parse(scheme);
  return `${parsedScheme}://share/open?mode=handoff&request_id=${parsedRequestId}`;
}

export type SharedNoteCapability = "viewer" | "commenter" | "editor";

export type SharedNoteMark = {
  type: string;
  attrs?: Record<string, string | number | boolean | null>;
};

export type SharedNoteNode = {
  type: string;
  attrs?: Record<string, string | number | boolean | null>;
  content?: SharedNoteNode[];
  marks?: SharedNoteMark[];
  text?: string;
};

export type SharedNoteDocument = SharedNoteNode & { type: "doc" };

export type SharedNoteSnapshot = {
  shareId: string;
  schemaVersion: 1;
  contentRevision: number;
  title: string;
  body: SharedNoteDocument;
  attachments: SharedNoteAttachment[];
  publishedAt: string;
};

export type StableSharedNoteSnapshot = {
  accessScope: "link" | "public";
  snapshot: SharedNoteSnapshot;
};

export type SharedNotePreview = {
  title: string;
  summary: string;
  participants: string[];
  meetingAt: string;
};

export type SharedNoteLinkPreview = SharedNotePreview & {
  shareId: string;
};

export type SharedNoteAttachment = {
  id: string;
  filename: string;
  contentType: string;
  sizeBytes: number;
  sha256: string;
};

export type SharedNoteAttachmentDownload = SharedNoteAttachment & {
  signedUrl: string;
  expiresAt: string;
};

export function isMatchingSharedNoteAttachmentDownload(
  attachment: SharedNoteAttachment,
  download: SharedNoteAttachmentDownload | null | undefined,
): download is SharedNoteAttachmentDownload {
  return Boolean(
    download &&
    download.id === attachment.id &&
    download.filename === attachment.filename &&
    download.contentType === attachment.contentType &&
    download.sizeBytes === attachment.sizeBytes &&
    download.sha256 === attachment.sha256,
  );
}

export type AuthenticatedSharedNote = {
  snapshot: SharedNoteSnapshot;
  capability: SharedNoteCapability;
  manageAccess: boolean;
  accessVersion: number;
};

export type SharedNoteCommentAnchor = {
  quoteExact: string;
  quotePrefix: string;
  quoteSuffix: string;
  fromHint: number | null;
  toHint: number | null;
};

export type SharedNoteComment = {
  commentId: string;
  isAuthor: boolean;
  body: string;
  snapshotRevision: number;
  anchor: SharedNoteCommentAnchor | null;
  createdAt: string;
};

export type SharedNoteCommentCursor = {
  beforeCreatedAt: string;
  beforeCommentId: string;
};

export type SharedNoteCommentPage = {
  comments: SharedNoteComment[];
  nextCursor: SharedNoteCommentCursor | null;
};

export type SessionAccessRequestState = {
  requestId: string;
  requestedCapability: SharedNoteCapability;
  status: "pending" | "approved" | "denied" | "cancelled";
  createdAt: string;
  reviewedAt: string | null;
};

export type SessionInvitationState = {
  status: "pending" | "accepted" | "revoked" | "expired";
  capability: SharedNoteCapability;
  shareId: string | null;
};

export type SessionShareAccessEntry =
  | {
      entryType: "grant";
      entryId: string;
      userId: string;
      userEmail: string | null;
      capability: SharedNoteCapability;
      status: "active";
      createdAt: string;
      expiresAt: null;
    }
  | {
      entryType: "invitation";
      entryId: string;
      userId: string | null;
      userEmail: string;
      capability: SharedNoteCapability;
      status: "pending";
      createdAt: string;
      expiresAt: string;
    }
  | {
      entryType: "request";
      entryId: string;
      userId: string;
      userEmail: string;
      capability: SharedNoteCapability;
      status: "pending";
      createdAt: string;
      expiresAt: null;
    };

export type SessionShareAccessCursor = {
  beforeCreatedAt: string;
  beforeEntryId: string;
};

export type SessionShareAccessPage = {
  entries: SessionShareAccessEntry[];
  nextCursor: SessionShareAccessCursor | null;
};

export type ShareHandoff = {
  requestId: string;
  expiresAt: string;
};

const scalarAttributeSchema = z.union([
  z.string(),
  z.number(),
  z.boolean(),
  z.null(),
]);

const markSchema: z.ZodType<SharedNoteMark> = z
  .object({
    type: z.string().min(1).max(64),
    attrs: z.record(z.string(), scalarAttributeSchema).optional(),
  })
  .strip();

const nodeSchema: z.ZodType<SharedNoteNode> = z.lazy(() =>
  z
    .object({
      type: z.string().min(1).max(64),
      attrs: z.record(z.string(), scalarAttributeSchema).optional(),
      content: z.array(nodeSchema).optional(),
      marks: z.array(markSchema).max(16).optional(),
      text: z.string().optional(),
    })
    .strip(),
);

const gatewaySnapshotSchema = z
  .object({
    shareId: shareIdSchema,
    schemaVersion: z.literal(1),
    contentRevision: z.number().int().positive().safe(),
    title: z.string(),
    body: z.unknown(),
    attachments: z.array(z.unknown()).max(64),
    publishedAt: z.string(),
  })
  .strict();

const stableGatewaySnapshotSchema = z
  .object({
    accessScope: z.enum(["link", "public"]),
    snapshot: gatewaySnapshotSchema,
  })
  .strict();

const sharedNotePreviewSchema = z
  .object({
    title: z.string(),
    summary: z
      .string()
      .refine(
        (value) => Array.from(value).length <= 180,
        "summary is too long",
      ),
    participants: z.array(z.string().min(1).max(100)).max(32),
    meetingAt: z.string(),
  })
  .strict();

const sharedNoteLinkPreviewSchema = sharedNotePreviewSchema
  .extend({ shareId: shareIdSchema })
  .strict();

const authenticatedSnapshotRowSchema = z
  .object({
    share_id: shareIdSchema,
    schema_version: z.literal(1),
    content_revision: z.number().int().positive().safe(),
    title: z.string(),
    body_json: z.unknown(),
    attachments_json: z.array(z.unknown()).max(64),
    capability: z.enum(["viewer", "commenter", "editor"]),
    manage_access: z.boolean(),
    access_version: z.number().int().positive().safe(),
    published_at: z.string(),
  })
  .passthrough();

const sharedNoteCapabilitySchema = z.enum(["viewer", "commenter", "editor"]);
const rpcTimestampSchema = z.iso.datetime({ offset: true }).max(64);
const normalizedEmailSchema = z
  .string()
  .regex(/^[^\s@]+@[^\s@]+$/)
  .max(320)
  .refine((value) => value === value.trim().toLowerCase());

const sharedNoteCommentRowSchema = z
  .object({
    comment_id: shareIdSchema,
    is_author: z.boolean(),
    body: z.string().min(1).max(16384),
    snapshot_content_revision: z.number().int().positive().safe(),
    anchor_quote_exact: z.string().min(1).max(4096).nullish(),
    anchor_quote_prefix: z.string().max(256).nullish(),
    anchor_quote_suffix: z.string().max(256).nullish(),
    anchor_from_hint: z.number().int().positive().safe().nullish(),
    anchor_to_hint: z.number().int().positive().safe().nullish(),
    created_at: rpcTimestampSchema,
  })
  .strict()
  .refine(
    ({ anchor_quote_exact, anchor_quote_prefix, anchor_quote_suffix }) =>
      (anchor_quote_exact == null) === (anchor_quote_prefix == null) &&
      (anchor_quote_exact == null) === (anchor_quote_suffix == null),
  )
  .refine(
    ({ anchor_quote_exact, anchor_from_hint, anchor_to_hint }) =>
      (anchor_from_hint == null) === (anchor_to_hint == null) &&
      (anchor_from_hint == null ||
        (anchor_quote_exact != null && anchor_to_hint! > anchor_from_hint)),
  );

const sessionAccessRequestStateRowSchema = z
  .object({
    request_id: shareIdSchema,
    requested_capability: sharedNoteCapabilitySchema,
    status: z.enum(["pending", "approved", "denied", "cancelled"]),
    created_at: rpcTimestampSchema,
    reviewed_at: rpcTimestampSchema.nullable(),
  })
  .strict()
  .refine(({ reviewed_at, status }) =>
    status === "approved" || status === "denied"
      ? reviewed_at !== null
      : reviewed_at === null,
  );

const sessionInvitationStateRowSchema = z
  .object({
    status: z.enum(["pending", "accepted", "revoked", "expired"]),
    capability: sharedNoteCapabilitySchema,
    share_id: shareIdSchema.nullable(),
  })
  .strict();

const sessionShareAccessEntryRowSchema = z.discriminatedUnion("entry_type", [
  z
    .object({
      entry_type: z.literal("grant"),
      entry_id: shareIdSchema,
      user_id: shareIdSchema,
      user_email: normalizedEmailSchema.nullable(),
      capability: sharedNoteCapabilitySchema,
      status: z.literal("active"),
      created_at: rpcTimestampSchema,
      expires_at: z.null(),
    })
    .strict(),
  z
    .object({
      entry_type: z.literal("invitation"),
      entry_id: shareIdSchema,
      user_id: shareIdSchema.nullable(),
      user_email: normalizedEmailSchema,
      capability: sharedNoteCapabilitySchema,
      status: z.literal("pending"),
      created_at: rpcTimestampSchema,
      expires_at: rpcTimestampSchema,
    })
    .strict(),
  z
    .object({
      entry_type: z.literal("request"),
      entry_id: shareIdSchema,
      user_id: shareIdSchema,
      user_email: normalizedEmailSchema,
      capability: sharedNoteCapabilitySchema,
      status: z.literal("pending"),
      created_at: rpcTimestampSchema,
      expires_at: z.null(),
    })
    .strict(),
]);

const handoffSchema = z
  .object({
    requestId: handoffRequestIdSchema,
    expiresAt: z.string(),
  })
  .strict();

const attachmentSchema = z
  .object({
    id: shareIdSchema,
    filename: z.string().min(1).max(1024),
    contentType: z.string().min(1).max(512),
    sizeBytes: z
      .number()
      .int()
      .nonnegative()
      .max(512 * 1024 * 1024),
    sha256: z.string().regex(/^[0-9a-f]{64}$/),
  })
  .strict();

const attachmentDownloadSchema = attachmentSchema
  .extend({
    signedUrl: z.string().url().max(16_384),
    expiresAt: z.string(),
  })
  .strict();

export function parseGatewaySharedNote(value: unknown): SharedNoteSnapshot {
  const parsed = gatewaySnapshotSchema.parse(value);
  return {
    ...parsed,
    title: parseTitle(parsed.title),
    body: parseSharedNoteDocument(parsed.body),
    attachments: parseSharedNoteAttachments(parsed.attachments),
    publishedAt: parseTimestamp(parsed.publishedAt),
  };
}

export function parseStableGatewaySharedNote(
  value: unknown,
): StableSharedNoteSnapshot {
  const parsed = stableGatewaySnapshotSchema.parse(value);
  return {
    accessScope: parsed.accessScope,
    snapshot: parseGatewaySharedNote(parsed.snapshot),
  };
}

export function parseSharedNotePreview(value: unknown): SharedNotePreview {
  const parsed = sharedNotePreviewSchema.parse(value);
  return {
    ...parsed,
    title: parseTitle(parsed.title),
    meetingAt: parseTimestamp(parsed.meetingAt),
  };
}

export function parseSharedNoteLinkPreview(
  value: unknown,
): SharedNoteLinkPreview {
  const parsed = sharedNoteLinkPreviewSchema.parse(value);
  return {
    ...parsed,
    title: parseTitle(parsed.title),
    meetingAt: parseTimestamp(parsed.meetingAt),
  };
}

export function parseAuthenticatedSharedNote(
  value: unknown,
): AuthenticatedSharedNote {
  const parsed = authenticatedSnapshotRowSchema.parse(value);
  return {
    capability: parsed.capability,
    manageAccess: parsed.manage_access,
    accessVersion: parsed.access_version,
    snapshot: {
      shareId: parsed.share_id,
      schemaVersion: parsed.schema_version,
      contentRevision: parsed.content_revision,
      title: parseTitle(parsed.title),
      body: parseSharedNoteDocument(parsed.body_json),
      attachments: parseSharedNoteAttachments(parsed.attachments_json),
      publishedAt: parseTimestamp(parsed.published_at),
    },
  };
}

export function parseSharedNoteComment(value: unknown): SharedNoteComment {
  const parsed = sharedNoteCommentRowSchema.parse(value);
  return {
    commentId: parsed.comment_id,
    isAuthor: parsed.is_author,
    body: parsed.body,
    snapshotRevision: parsed.snapshot_content_revision,
    anchor:
      parsed.anchor_quote_exact == null
        ? null
        : {
            quoteExact: parsed.anchor_quote_exact,
            quotePrefix: parsed.anchor_quote_prefix ?? "",
            quoteSuffix: parsed.anchor_quote_suffix ?? "",
            fromHint: parsed.anchor_from_hint ?? null,
            toHint: parsed.anchor_to_hint ?? null,
          },
    createdAt: parsed.created_at,
  };
}

export function parseSharedNoteCommentPage(
  value: unknown,
): SharedNoteCommentPage {
  if (!Array.isArray(value) || value.length > 101) {
    throw new Error("invalid shared-note comment page");
  }

  const parsed = value.map(parseSharedNoteComment);
  const descendingComments = parsed.slice(0, 100);
  const oldestComment = descendingComments.at(-1);
  return {
    comments: descendingComments.reverse(),
    nextCursor:
      parsed.length > descendingComments.length && oldestComment
        ? {
            beforeCreatedAt: oldestComment.createdAt,
            beforeCommentId: oldestComment.commentId,
          }
        : null,
  };
}

export function parseSessionAccessRequestState(
  value: unknown,
): SessionAccessRequestState {
  const parsed = sessionAccessRequestStateRowSchema.parse(value);
  return {
    requestId: parsed.request_id,
    requestedCapability: parsed.requested_capability,
    status: parsed.status,
    createdAt: parsed.created_at,
    reviewedAt: parsed.reviewed_at,
  };
}

export function parseSessionInvitationState(
  value: unknown,
): SessionInvitationState {
  const parsed = sessionInvitationStateRowSchema.parse(value);
  return {
    status: parsed.status,
    capability: parsed.capability,
    shareId: parsed.share_id,
  };
}

export function parseSessionShareAccessEntry(
  value: unknown,
): SessionShareAccessEntry {
  const parsed = sessionShareAccessEntryRowSchema.parse(value);
  if (parsed.entry_type === "grant") {
    return {
      entryType: parsed.entry_type,
      entryId: parsed.entry_id,
      userId: parsed.user_id,
      userEmail: parsed.user_email,
      capability: parsed.capability,
      status: parsed.status,
      createdAt: parsed.created_at,
      expiresAt: parsed.expires_at,
    };
  }
  if (parsed.entry_type === "invitation") {
    return {
      entryType: parsed.entry_type,
      entryId: parsed.entry_id,
      userId: parsed.user_id,
      userEmail: parsed.user_email,
      capability: parsed.capability,
      status: parsed.status,
      createdAt: parsed.created_at,
      expiresAt: parsed.expires_at,
    };
  }
  return {
    entryType: parsed.entry_type,
    entryId: parsed.entry_id,
    userId: parsed.user_id,
    userEmail: parsed.user_email,
    capability: parsed.capability,
    status: parsed.status,
    createdAt: parsed.created_at,
    expiresAt: parsed.expires_at,
  };
}

export function parseSessionShareAccessPage(
  value: unknown,
): SessionShareAccessPage {
  if (!Array.isArray(value) || value.length > 101) {
    throw new Error("invalid shared-note access page");
  }

  const parsed = value.map(parseSessionShareAccessEntry);
  const entries = parsed.slice(0, 100);
  const lastEntry = entries.at(-1);
  return {
    entries,
    nextCursor:
      parsed.length > entries.length && lastEntry
        ? {
            beforeCreatedAt: lastEntry.createdAt,
            beforeEntryId: lastEntry.entryId,
          }
        : null,
  };
}

export function parseSharedNoteAttachmentDownload(
  value: unknown,
): SharedNoteAttachmentDownload {
  const parsed = attachmentDownloadSchema.parse(value);
  const signedUrl = new URL(parsed.signedUrl);
  if (
    signedUrl.protocol !== "https:" ||
    signedUrl.username ||
    signedUrl.password ||
    signedUrl.hash
  ) {
    throw new Error("invalid shared-note attachment download");
  }
  return { ...parsed, expiresAt: parseTimestamp(parsed.expiresAt) };
}

function parseSharedNoteAttachments(value: unknown): SharedNoteAttachment[] {
  const parsed = z.array(attachmentSchema).max(64).parse(value);
  const ids = new Set<string>();
  for (const attachment of parsed) {
    if (ids.has(attachment.id)) {
      throw new Error("duplicate shared-note attachment");
    }
    ids.add(attachment.id);
  }
  return parsed;
}

export function parseShareHandoff(value: unknown): ShareHandoff {
  const parsed = handoffSchema.parse(value);
  return {
    requestId: parsed.requestId,
    expiresAt: parseTimestamp(parsed.expiresAt),
  };
}

export function parseSharedNoteDocument(value: unknown): SharedNoteDocument {
  validateDocumentBudget(value);
  const parsed = nodeSchema.parse(value);
  if (parsed.type !== "doc") {
    throw new Error("invalid shared note");
  }
  return parsed as SharedNoteDocument;
}

export function getSafeSharedNoteHref(value: unknown): string | null {
  if (typeof value !== "string") {
    return null;
  }

  try {
    const url = new URL(value.trim());
    if (
      (url.protocol === "http:" || url.protocol === "https:") &&
      url.hostname &&
      !url.username &&
      !url.password
    ) {
      return url.toString();
    }
    if (url.protocol === "mailto:" && url.pathname) {
      return url.toString();
    }
  } catch {
    return null;
  }

  return null;
}

export function getSharedNoteDescription(document: SharedNoteDocument) {
  const text = getSharedNotePlainText(document).replace(/\s+/g, " ").trim();
  return text.length <= 180 ? text : `${text.slice(0, 177).trimEnd()}…`;
}

export function getSharedNotePlainText(node: SharedNoteNode): string {
  const text = node.type === "text" ? (node.text ?? "") : "";
  const children = node.content?.map(getSharedNotePlainText).join(" ") ?? "";
  return `${text} ${children}`.trim();
}

export function withoutDuplicateLeadingTitle(
  document: SharedNoteDocument,
  title: string,
): SharedNoteDocument {
  const first = document.content?.[0];
  if (
    first?.type !== "heading" ||
    getSharedNotePlainText(first).trim() !== title.trim()
  ) {
    return document;
  }

  return {
    ...document,
    content: document.content?.slice(1),
  };
}

const NODE_KEYS = new Set(["type", "attrs", "content"]);
const TEXT_NODE_KEYS = new Set(["type", "text", "marks"]);
const MARK_KEYS = new Set(["type", "attrs"]);
const HEADING_EDITOR_ATTRS = new Set(["level"]);
const ORDERED_LIST_EDITOR_ATTRS = new Set(["start"]);
const TASK_ITEM_EDITOR_ATTRS = new Set([
  "status",
  "checked",
  "taskId",
  "taskItemId",
]);
const TABLE_CELL_EDITOR_ATTRS = new Set(["colspan", "rowspan", "colwidth"]);
const IMAGE_EDITOR_ATTRS = new Set([
  "src",
  "alt",
  "title",
  "attachmentId",
  "sharedAttachmentId",
  "editorWidth",
]);
const FILE_ATTACHMENT_EDITOR_ATTRS = new Set([
  "attachmentId",
  "sharedAttachmentId",
  "name",
  "mimeType",
  "src",
  "path",
  "size",
]);
const CLIP_EDITOR_ATTRS = new Set(["src", "sharedAttachmentId"]);
const LINK_EDITOR_ATTRS = new Set(["href", "target"]);

/**
 * Strips editor-only default attributes and normalizes supported shared-note
 * nodes and marks to the canonical shape accepted by the web-edit API
 * (`crates/api-sync/src/snapshot.rs`). Unsupported nodes, marks, or unexpected
 * attributes are left intact so the API still rejects non-editable content.
 */
export function canonicalizeSharedNoteWebEditBody(
  body: unknown,
  allowedAttachmentIds?: ReadonlySet<string>,
): unknown {
  if (
    !isRecord(body) ||
    body.type !== "doc" ||
    !hasOnlyKeys(body, NODE_KEYS) ||
    !hasNoNonEmptyAttrs(body.attrs) ||
    (body.content !== undefined && !Array.isArray(body.content))
  ) {
    return body;
  }

  const content = (body.content ?? []).map((child) =>
    canonicalizeBlock(child, 1, allowedAttachmentIds),
  );
  return {
    type: "doc",
    content: content.length > 0 ? content : [{ type: "paragraph" }],
  };
}

function canonicalizeBlock(
  node: unknown,
  depth: number,
  allowedAttachmentIds?: ReadonlySet<string>,
): unknown {
  if (
    depth > MAX_BODY_DEPTH ||
    !isRecord(node) ||
    typeof node.type !== "string" ||
    !hasOnlyKeys(node, NODE_KEYS)
  ) {
    return node;
  }
  if (node.content !== undefined && !Array.isArray(node.content)) {
    return node;
  }
  const rawContent = node.content ?? [];

  switch (node.type) {
    case "paragraph": {
      if (!hasNoNonEmptyAttrs(node.attrs)) return node;
      const content = rawContent.flatMap((child) =>
        canonicalizeInline(child, depth + 1),
      );
      return content.length > 0
        ? { type: "paragraph", content }
        : { type: "paragraph" };
    }
    case "heading": {
      if (
        node.attrs !== undefined &&
        (!isRecord(node.attrs) ||
          !hasOnlyKeys(node.attrs, HEADING_EDITOR_ATTRS))
      ) {
        return node;
      }
      const level = canonicalPositiveInt(
        isRecord(node.attrs) ? node.attrs : undefined,
        "level",
        6,
        1,
      );
      if (level === null) return node;
      const content = rawContent.flatMap((child) =>
        canonicalizeInline(child, depth + 1),
      );
      return content.length > 0
        ? { type: "heading", attrs: { level }, content }
        : { type: "heading", attrs: { level } };
    }
    case "blockquote": {
      if (!hasNoNonEmptyAttrs(node.attrs)) return node;
      const content = rawContent.map((child) =>
        canonicalizeBlock(child, depth + 1, allowedAttachmentIds),
      );
      return {
        type: "blockquote",
        content: content.length > 0 ? content : [{ type: "paragraph" }],
      };
    }
    case "codeBlock": {
      if (!hasNoNonEmptyAttrs(node.attrs)) return node;
      const content: unknown[] = [];
      for (const child of rawContent) {
        if (
          isRecord(child) &&
          child.type === "text" &&
          hasOnlyKeys(child, TEXT_NODE_KEYS) &&
          typeof child.text === "string" &&
          (child.marks === undefined ||
            (Array.isArray(child.marks) && child.marks.length === 0))
        ) {
          if (child.text.length > 0) {
            content.push({ type: "text", text: child.text });
          }
        } else {
          content.push(child);
        }
      }
      return content.length > 0
        ? { type: "codeBlock", content }
        : { type: "codeBlock" };
    }
    case "horizontalRule": {
      if (!hasNoNonEmptyAttrs(node.attrs) || rawContent.length > 0) {
        return node;
      }
      return { type: "horizontalRule" };
    }
    case "bulletList": {
      if (!hasNoNonEmptyAttrs(node.attrs) || rawContent.length === 0) {
        return node;
      }
      const content = rawContent.map((child) =>
        canonicalizeListItem(child, depth + 1, allowedAttachmentIds),
      );
      return { type: "bulletList", content };
    }
    case "orderedList": {
      if (
        rawContent.length === 0 ||
        (node.attrs !== undefined &&
          (!isRecord(node.attrs) ||
            !hasOnlyKeys(node.attrs, ORDERED_LIST_EDITOR_ATTRS)))
      ) {
        return node;
      }
      const start = canonicalPositiveInt(
        isRecord(node.attrs) ? node.attrs : undefined,
        "start",
        1_000_000,
        1,
      );
      if (start === null) return node;
      const content = rawContent.map((child) =>
        canonicalizeListItem(child, depth + 1, allowedAttachmentIds),
      );
      return { type: "orderedList", attrs: { start }, content };
    }
    case "taskList": {
      if (!hasNoNonEmptyAttrs(node.attrs) || rawContent.length === 0) {
        return node;
      }
      const content = rawContent.map((child) =>
        canonicalizeTaskItem(child, depth + 1, allowedAttachmentIds),
      );
      return { type: "taskList", content };
    }
    case "table": {
      if (!hasNoNonEmptyAttrs(node.attrs) || rawContent.length === 0) {
        return node;
      }
      const content = rawContent.map((child) =>
        canonicalizeTableRow(child, depth + 1, allowedAttachmentIds),
      );
      return { type: "table", content };
    }
    case "image":
    case "fileAttachment":
    case "clip":
      return canonicalAttachmentNode(node, node.type, allowedAttachmentIds);
    default:
      return node;
  }
}

function canonicalizeListItem(
  node: unknown,
  depth: number,
  allowedAttachmentIds?: ReadonlySet<string>,
): unknown {
  if (
    depth > MAX_BODY_DEPTH ||
    !isRecord(node) ||
    node.type !== "listItem" ||
    !hasOnlyKeys(node, NODE_KEYS) ||
    !hasNoNonEmptyAttrs(node.attrs) ||
    (node.content !== undefined && !Array.isArray(node.content))
  ) {
    return node;
  }
  const content = (node.content ?? []).map((child) =>
    canonicalizeBlock(child, depth + 1, allowedAttachmentIds),
  );
  return {
    type: "listItem",
    content: content.length > 0 ? content : [{ type: "paragraph" }],
  };
}

function canonicalizeTaskItem(
  node: unknown,
  depth: number,
  allowedAttachmentIds?: ReadonlySet<string>,
): unknown {
  if (
    depth > MAX_BODY_DEPTH ||
    !isRecord(node) ||
    node.type !== "taskItem" ||
    !hasOnlyKeys(node, NODE_KEYS) ||
    (node.content !== undefined && !Array.isArray(node.content))
  ) {
    return node;
  }
  if (node.attrs !== undefined && !isRecord(node.attrs)) {
    return node;
  }
  const attrs = canonicalTaskItemAttrs(
    isRecord(node.attrs) ? node.attrs : undefined,
  );
  if (attrs === null) {
    return node;
  }
  const content = (node.content ?? []).map((child) =>
    canonicalizeBlock(child, depth + 1, allowedAttachmentIds),
  );
  return {
    type: "taskItem",
    attrs,
    content: content.length > 0 ? content : [{ type: "paragraph" }],
  };
}

function canonicalizeTableRow(
  node: unknown,
  depth: number,
  allowedAttachmentIds?: ReadonlySet<string>,
): unknown {
  if (
    depth > MAX_BODY_DEPTH ||
    !isRecord(node) ||
    node.type !== "tableRow" ||
    !hasOnlyKeys(node, NODE_KEYS) ||
    !hasNoNonEmptyAttrs(node.attrs) ||
    !Array.isArray(node.content) ||
    node.content.length === 0
  ) {
    return node;
  }
  return {
    type: "tableRow",
    content: node.content.map((child) =>
      canonicalizeTableCell(child, depth + 1, allowedAttachmentIds),
    ),
  };
}

function canonicalizeTableCell(
  node: unknown,
  depth: number,
  allowedAttachmentIds?: ReadonlySet<string>,
): unknown {
  if (
    depth > MAX_BODY_DEPTH ||
    !isRecord(node) ||
    (node.type !== "tableCell" && node.type !== "tableHeader") ||
    !hasOnlyKeys(node, NODE_KEYS) ||
    (node.content !== undefined && !Array.isArray(node.content))
  ) {
    return node;
  }
  if (
    node.attrs !== undefined &&
    (!isRecord(node.attrs) || !hasOnlyKeys(node.attrs, TABLE_CELL_EDITOR_ATTRS))
  ) {
    return node;
  }
  const rawAttrs = isRecord(node.attrs) ? node.attrs : undefined;
  const colspan = canonicalPositiveInt(rawAttrs, "colspan", 1000, 1);
  const rowspan = canonicalPositiveInt(rawAttrs, "rowspan", 1000, 1);
  if (colspan === null || rowspan === null) {
    return node;
  }
  const content = (node.content ?? []).map((child) =>
    canonicalizeBlock(child, depth + 1, allowedAttachmentIds),
  );
  return {
    type: node.type,
    attrs: { colspan, rowspan },
    content: content.length > 0 ? content : [{ type: "paragraph" }],
  };
}

function canonicalAttachmentNode(
  node: Record<string, unknown>,
  nodeType: "image" | "fileAttachment" | "clip",
  allowedAttachmentIds?: ReadonlySet<string>,
): unknown {
  if (
    !hasOnlyKeys(node, NODE_KEYS) ||
    (node.content !== undefined &&
      (!Array.isArray(node.content) || node.content.length > 0)) ||
    !isRecord(node.attrs)
  ) {
    return node;
  }
  const attrs = node.attrs;
  const sharedAttachmentId = attrs.sharedAttachmentId;
  if (
    typeof sharedAttachmentId !== "string" ||
    sharedAttachmentId.length === 0 ||
    (allowedAttachmentIds !== undefined &&
      !allowedAttachmentIds.has(sharedAttachmentId))
  ) {
    return node;
  }
  if (nodeType === "image") {
    if (
      !hasOnlyKeys(attrs, IMAGE_EDITOR_ATTRS) ||
      attrs.src != null ||
      attrs.alt != null ||
      attrs.title != null ||
      attrs.attachmentId != null ||
      (attrs.editorWidth != null && typeof attrs.editorWidth !== "number")
    ) {
      return node;
    }
  } else if (nodeType === "fileAttachment") {
    if (
      !hasOnlyKeys(attrs, FILE_ATTACHMENT_EDITOR_ATTRS) ||
      attrs.attachmentId != null ||
      (attrs.name != null && attrs.name !== "") ||
      (attrs.mimeType != null && attrs.mimeType !== "") ||
      attrs.src != null ||
      attrs.path != null ||
      attrs.size != null
    ) {
      return node;
    }
  } else if (!hasOnlyKeys(attrs, CLIP_EDITOR_ATTRS) || attrs.src != null) {
    return node;
  }
  return {
    type: nodeType,
    attrs: { sharedAttachmentId },
  };
}

function canonicalizeInline(node: unknown, depth: number): unknown[] {
  if (
    depth > MAX_BODY_DEPTH ||
    !isRecord(node) ||
    typeof node.type !== "string"
  ) {
    return [node];
  }
  if (node.type === "text") {
    if (!hasOnlyKeys(node, TEXT_NODE_KEYS) || typeof node.text !== "string") {
      return [node];
    }
    if (node.text.length === 0) {
      return [];
    }
    const marks = canonicalizeMarks(node.marks);
    return [
      marks !== undefined
        ? { type: "text", text: node.text, marks }
        : { type: "text", text: node.text },
    ];
  }
  if (node.type === "hardBreak") {
    if (
      hasOnlyKeys(node, NODE_KEYS) &&
      hasNoNonEmptyAttrs(node.attrs) &&
      (node.content === undefined ||
        (Array.isArray(node.content) && node.content.length === 0))
    ) {
      return [{ type: "hardBreak" }];
    }
    return [node];
  }
  return [node];
}

function canonicalizeMarks(rawMarks: unknown): unknown {
  if (rawMarks === undefined) {
    return undefined;
  }
  if (!Array.isArray(rawMarks)) {
    return rawMarks;
  }
  const canonical: unknown[] = [];
  const seenKnown = new Set<string>();
  let hasCode = false;
  let hasUnsupported = false;

  for (const mark of rawMarks) {
    if (
      !isRecord(mark) ||
      typeof mark.type !== "string" ||
      !hasOnlyKeys(mark, MARK_KEYS)
    ) {
      hasUnsupported = true;
      canonical.push(mark);
      continue;
    }
    switch (mark.type) {
      case "bold":
      case "italic":
      case "strike":
      case "highlight": {
        if (!hasNoNonEmptyAttrs(mark.attrs)) {
          hasUnsupported = true;
          canonical.push(mark);
          continue;
        }
        if (!seenKnown.has(mark.type)) {
          seenKnown.add(mark.type);
          canonical.push({ type: mark.type });
        }
        break;
      }
      case "code": {
        if (!hasNoNonEmptyAttrs(mark.attrs)) {
          hasUnsupported = true;
          canonical.push(mark);
          continue;
        }
        hasCode = true;
        if (!seenKnown.has("code")) {
          seenKnown.add("code");
          canonical.push({ type: "code" });
        }
        break;
      }
      case "link": {
        if (
          !isRecord(mark.attrs) ||
          !hasOnlyKeys(mark.attrs, LINK_EDITOR_ATTRS)
        ) {
          hasUnsupported = true;
          canonical.push(mark);
          continue;
        }
        const safeHref = getSafeSharedNoteHref(mark.attrs.href);
        if (!safeHref) {
          hasUnsupported = true;
          canonical.push(mark);
          continue;
        }
        if (!seenKnown.has("link")) {
          seenKnown.add("link");
          canonical.push({ type: "link", attrs: { href: safeHref } });
        }
        break;
      }
      default: {
        hasUnsupported = true;
        canonical.push(mark);
      }
    }
  }

  if (hasCode && !hasUnsupported) {
    return [{ type: "code" }];
  }
  return canonical.length > 0 ? canonical : undefined;
}

function canonicalPositiveInt(
  attrs: Record<string, unknown> | undefined,
  key: string,
  max: number,
  fallback: number,
): number | null {
  if (!attrs || attrs[key] === undefined) {
    return fallback;
  }
  const value = attrs[key];
  if (
    typeof value === "number" &&
    Number.isInteger(value) &&
    value >= 1 &&
    value <= max
  ) {
    return value;
  }
  return null;
}

function canonicalTaskItemAttrs(
  attrs: Record<string, unknown> | undefined,
): { status: "todo" | "in_progress" | "done"; checked: boolean } | null {
  if (attrs !== undefined && !hasOnlyKeys(attrs, TASK_ITEM_EDITOR_ATTRS)) {
    return null;
  }
  const rawStatus = attrs?.status;
  const rawChecked = attrs?.checked;
  if (
    rawChecked !== undefined &&
    rawChecked !== null &&
    typeof rawChecked !== "boolean"
  ) {
    return null;
  }
  let status: "todo" | "in_progress" | "done";
  if (
    rawStatus === "todo" ||
    rawStatus === "in_progress" ||
    rawStatus === "done"
  ) {
    status = rawStatus;
  } else if (rawStatus === undefined || rawStatus === null) {
    status = rawChecked === true ? "done" : "todo";
  } else {
    return null;
  }
  return { status, checked: status === "done" };
}

function hasOnlyKeys(
  record: Record<string, unknown>,
  allowed: ReadonlySet<string>,
): boolean {
  for (const [key, value] of Object.entries(record)) {
    if (value !== undefined && !allowed.has(key)) {
      return false;
    }
  }
  return true;
}

function hasNoNonEmptyAttrs(value: unknown): boolean {
  return (
    value === undefined ||
    (isRecord(value) &&
      Object.values(value).every((entry) => entry === undefined))
  );
}

function parseTitle(value: string) {
  const title = value.trim();
  if (new TextEncoder().encode(title).byteLength > MAX_TITLE_BYTES) {
    throw new Error("invalid shared note");
  }
  return title;
}

function parseTimestamp(value: string) {
  if (!value || Number.isNaN(Date.parse(value))) {
    throw new Error("invalid shared note");
  }
  return value;
}

function validateDocumentBudget(value: unknown) {
  const encoded = JSON.stringify(value);
  if (new TextEncoder().encode(encoded).byteLength > MAX_BODY_BYTES) {
    throw new Error("invalid shared note");
  }

  const stack: Array<{ depth: number; value: unknown }> = [{ depth: 0, value }];
  let nodes = 0;

  while (stack.length > 0) {
    const current = stack.pop();
    if (
      !current ||
      current.depth > MAX_BODY_DEPTH ||
      !isRecord(current.value)
    ) {
      throw new Error("invalid shared note");
    }

    nodes += 1;
    if (nodes > MAX_BODY_NODES || typeof current.value.type !== "string") {
      throw new Error("invalid shared note");
    }

    if (current.value.content !== undefined) {
      if (!Array.isArray(current.value.content)) {
        throw new Error("invalid shared note");
      }
      for (const child of current.value.content) {
        stack.push({ depth: current.depth + 1, value: child });
      }
    }
  }
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}
