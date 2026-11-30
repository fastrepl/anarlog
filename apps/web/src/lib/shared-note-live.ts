import * as decoding from "lib0/decoding";
import * as encoding from "lib0/encoding";
import * as sha256 from "lib0/hash/sha256";
import * as syncProtocol from "y-protocols/sync";
import * as Y from "yjs";
import { z } from "zod";

import {
  parseGatewaySharedNote,
  type SharedNoteDocument,
  type SharedNoteSnapshot,
  withoutDuplicateLeadingTitle,
} from "./shared-notes.ts";

export const MAX_SHARED_NOTE_DOCUMENT_BYTES = 2 * 1024 * 1024;
export const NOTE_FRAGMENT_NAME = "prosemirror";
export const NOTE_REVISION_MAP_NAME = "shared-note-revisions";

export const LIVE_SOCKET_CONNECTING = 0;
export const LIVE_SOCKET_OPEN = 1;
export const LIVE_SOCKET_CLOSING = 2;
export const LIVE_SOCKET_CLOSED = 3;

const MESSAGE_SYNC = 0;
/** Transaction origin used when this client seeds an empty relay document. */
export const LIVE_SEED_ORIGIN = Symbol("shared-note-live-seed");
/** Transaction origin used when recording durable revision provenance on the Y.Doc. */
export const LIVE_REVISION_META_ORIGIN = Symbol(
  "shared-note-live-revision-meta",
);
const RECONNECT_BASE_MS = 1_000;
const RECONNECT_MAX_MS = 30_000;
const DEFAULT_FLUSH_DEBOUNCE_MS = 2_000;
const DEFAULT_MAX_AUTO_RETRIES = 3;
const MAX_INCORPORATED_SNAPSHOTS = 32;
const textEncoder = new TextEncoder();

const liveCapabilitySchema = z.enum(["editor", "viewer"]);
export type SharedNoteLiveCapability = z.infer<typeof liveCapabilitySchema>;

const liveTicketSchema = z
  .object({
    ticket: z.string().min(1).max(4096),
    capability: liveCapabilitySchema,
    contentRevision: z.number().int().nonnegative().safe(),
    expiresInSeconds: z.number().int().positive().safe(),
  })
  .strict();
export type SharedNoteLiveTicket = z.infer<typeof liveTicketSchema>;

export function parseSharedNoteLiveTicket(
  value: unknown,
): SharedNoteLiveTicket {
  return liveTicketSchema.parse(value);
}

const controlMessageSchema = z.discriminatedUnion("type", [
  z
    .object({
      type: z.literal("ready"),
      capability: liveCapabilitySchema,
      contentRevision: z.number().int().nonnegative().safe(),
      seedRequired: z.boolean(),
    })
    .strict(),
  z.object({ type: z.literal("reset") }).strict(),
]);
export type SharedNoteLiveControlMessage = z.infer<typeof controlMessageSchema>;

export function parseSharedNoteLiveControlMessage(
  text: string,
): SharedNoteLiveControlMessage | null {
  try {
    return controlMessageSchema.parse(JSON.parse(text));
  } catch {
    return null;
  }
}

export type SharedNoteWebEditResult =
  | { status: "ready"; snapshot: SharedNoteSnapshot }
  | { status: "conflict" }
  | { status: "forbidden" }
  | { status: "error" };

const publishedSnapshotSchema = z
  .object({
    shareId: z.string(),
    schemaVersion: z.number(),
    contentRevision: z.number(),
    title: z.string(),
    body: z.unknown(),
    attachments: z.array(z.unknown()).max(64),
    webEditable: z.boolean(),
    accessVersion: z.number(),
    publishedAt: z.string(),
  })
  .strict();

export function parseSharedNoteWebEditResult(
  value: unknown,
): SharedNoteWebEditResult {
  try {
    const parsed = publishedSnapshotSchema.parse(value);
    const {
      webEditable: _webEditable,
      accessVersion: _accessVersion,
      ...rest
    } = parsed;
    return {
      status: "ready",
      snapshot: parseGatewaySharedNote({ ...rest, schemaVersion: 1 }),
    };
  } catch {
    return { status: "error" };
  }
}

export function buildSharedNoteLiveSocketUrl(
  apiUrl: string,
  shareId: string,
  ticket: string,
): string {
  const url = new URL(
    `/sync/shares/${encodeURIComponent(shareId)}/live`,
    apiUrl.endsWith("/") ? apiUrl : `${apiUrl}/`,
  );
  url.protocol = url.protocol === "http:" ? "ws:" : "wss:";
  url.searchParams.set("ticket", ticket);
  return url.toString();
}

/** The subset of `WebSocket` the live client drives; injectable for tests. */
export interface LiveSocket {
  readonly readyState: number;
  binaryType: BinaryType;
  onopen: ((event: Event) => void) | null;
  onclose: ((event: CloseEvent) => void) | null;
  onerror: ((event: Event) => void) | null;
  onmessage: ((event: MessageEvent) => void) | null;
  send(data: string | ArrayBufferLike | ArrayBufferView): void;
  close(code?: number, reason?: string): void;
}

export type SharedNoteLiveStatus =
  | { kind: "connecting" }
  | { kind: "live"; capability: SharedNoteLiveCapability }
  | { kind: "offline" }
  | { kind: "forbidden" }
  | { kind: "closed" };

export type SharedNoteLiveConnection =
  | { status: "ready"; socket: LiveSocket }
  | { status: "forbidden" }
  | { status: "error" };

export interface SharedNoteLiveClientOptions {
  /** Mints a ticket and opens a socket; returns `forbidden` to stop retrying. */
  connect: () => Promise<SharedNoteLiveConnection>;
  /** Called once per connection when the relay reports an empty document. */
  seed: (fragment: Y.XmlFragment) => void;
  /**
   * Called when the relay rejected this peer's seed because another peer
   * seeded first. The client has already replaced its `doc` and entered
   * `"resetting"` to resync; the editor must rebind to the new doc once synced.
   */
  onReset?: () => void;
  onStatus?: (status: SharedNoteLiveStatus) => void;
  onRemoteRevision?: (contentRevision: number) => void;
  setTimeoutFn?: typeof setTimeout;
  clearTimeoutFn?: typeof clearTimeout;
}

type LiveClientState =
  | {
      phase: "disconnected";
      reason: "offline" | "forbidden" | "closed";
    }
  | {
      phase: "connecting";
      socket: LiveSocket | null;
    }
  | {
      phase: "syncing";
      socket: LiveSocket;
      capability: SharedNoteLiveCapability | null;
      syncStep2Received: boolean;
    }
  | {
      phase: "ready";
      socket: LiveSocket;
      capability: SharedNoteLiveCapability;
    }
  | {
      phase: "resetting";
      socket: LiveSocket;
      capability: SharedNoteLiveCapability | null;
    };

function statusForState(state: LiveClientState): SharedNoteLiveStatus {
  switch (state.phase) {
    case "disconnected":
      return { kind: state.reason };
    case "connecting":
      return { kind: "connecting" };
    case "syncing":
    case "resetting":
      return state.capability === null
        ? { kind: "connecting" }
        : { kind: "live", capability: state.capability };
    case "ready":
      return { kind: "live", capability: state.capability };
  }
}

function statusEquals(
  a: SharedNoteLiveStatus,
  b: SharedNoteLiveStatus,
): boolean {
  if (a.kind !== b.kind) return false;
  if (a.kind === "live" && b.kind === "live") {
    return a.capability === b.capability;
  }
  return true;
}

function encodeSyncUpdate(update: Uint8Array): Uint8Array {
  const encoder = encoding.createEncoder();
  encoding.writeVarUint(encoder, MESSAGE_SYNC);
  syncProtocol.writeUpdate(encoder, update);
  return encoding.toUint8Array(encoder);
}

function encodeSyncStep1(doc: Y.Doc): Uint8Array {
  const encoder = encoding.createEncoder();
  encoding.writeVarUint(encoder, MESSAGE_SYNC);
  syncProtocol.writeSyncStep1(encoder, doc);
  return encoding.toUint8Array(encoder);
}

/**
 * Relays Yjs sync messages between a `Y.Doc` and the api-sync live route.
 * Frames follow y-protocols/sync (message type 0); JSON text frames carry
 * control messages. Awareness is not sent in this phase.
 */
export class SharedNoteLiveClient {
  doc: Y.Doc;
  private state: LiveClientState = { phase: "connecting", socket: null };
  private status: SharedNoteLiveStatus = { kind: "connecting" };
  private destroyed = false;
  private attempts = 0;
  private reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  private pendingUpdates: Uint8Array[] = [];
  private seededDoc: Y.Doc | null = null;
  private readonly listeners = new Set<() => void>();
  private readonly setTimeoutFn: typeof setTimeout;
  private readonly clearTimeoutFn: typeof clearTimeout;

  private readonly options: SharedNoteLiveClientOptions;

  constructor(options: SharedNoteLiveClientOptions) {
    this.options = options;
    this.setTimeoutFn = options.setTimeoutFn ?? setTimeout;
    this.clearTimeoutFn = options.clearTimeoutFn ?? clearTimeout;
    this.doc = this.createDoc();
    void this.open();
  }

  get fragment(): Y.XmlFragment {
    return this.doc.getXmlFragment(NOTE_FRAGMENT_NAME);
  }

  getStatus(): SharedNoteLiveStatus {
    return this.status;
  }

  isSynced(): boolean {
    return this.state.phase === "ready";
  }

  didSeedCurrentDoc(): boolean {
    return this.seededDoc === this.doc;
  }

  subscribe(listener: () => void): () => void {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  }

  destroy(): void {
    if (this.destroyed) return;
    this.destroyed = true;
    if (this.reconnectTimer !== null) {
      this.clearTimeoutFn(this.reconnectTimer);
      this.reconnectTimer = null;
    }
    this.pendingUpdates = [];
    this.detachAndCloseSocket();
    this.doc.destroy();
    this.transition({ phase: "disconnected", reason: "closed" });
  }

  private currentSocket(): LiveSocket | null {
    switch (this.state.phase) {
      case "disconnected":
        return null;
      case "connecting":
        return this.state.socket;
      case "syncing":
      case "ready":
      case "resetting":
        return this.state.socket;
    }
  }

  private currentCapability(): SharedNoteLiveCapability | null {
    switch (this.state.phase) {
      case "syncing":
      case "resetting":
        return this.state.capability;
      case "ready":
        return this.state.capability;
      case "disconnected":
      case "connecting":
        return null;
    }
  }

  private transition(next: LiveClientState): void {
    this.state = next;
    const nextStatus = statusForState(next);
    if (!statusEquals(this.status, nextStatus)) {
      this.status = nextStatus;
      this.options.onStatus?.(nextStatus);
    }
    for (const listener of this.listeners) listener();
  }

  private sendFrame(socket: LiveSocket, payload: Uint8Array): boolean {
    if (socket.readyState !== LIVE_SOCKET_OPEN) {
      return false;
    }
    socket.send(payload);
    return true;
  }

  private sendSyncStep1(socket: LiveSocket): boolean {
    return this.sendFrame(socket, encodeSyncStep1(this.doc));
  }

  private flushPendingUpdates(socket: LiveSocket): void {
    if (this.pendingUpdates.length === 0) return;
    const queued = this.pendingUpdates;
    this.pendingUpdates = [];
    for (let i = 0; i < queued.length; i += 1) {
      if (!this.sendFrame(socket, queued[i]!)) {
        this.pendingUpdates = queued.slice(i);
        return;
      }
    }
  }

  private createDoc(): Y.Doc {
    const doc = new Y.Doc();
    doc.on("update", (update: Uint8Array, origin: unknown) => {
      if (origin === this || this.destroyed || doc !== this.doc) return;
      const frame = encodeSyncUpdate(update);
      if (
        this.state.phase === "ready" &&
        this.state.capability === "editor" &&
        this.sendFrame(this.state.socket, frame)
      ) {
        return;
      }
      if (
        this.state.phase === "syncing" &&
        this.state.capability === "editor" &&
        origin === LIVE_SEED_ORIGIN &&
        this.sendFrame(this.state.socket, frame)
      ) {
        return;
      }
      if (
        this.state.phase === "resetting" ||
        (this.state.phase === "disconnected" &&
          this.state.reason !== "offline") ||
        ((this.state.phase === "syncing" || this.state.phase === "ready") &&
          this.state.capability === "viewer")
      ) {
        return;
      }
      this.pendingUpdates.push(frame);
    });
    return doc;
  }

  private detachAndCloseSocket(): void {
    const socket = this.currentSocket();
    if (!socket) return;
    socket.onopen = null;
    socket.onclose = null;
    socket.onerror = null;
    socket.onmessage = null;
    socket.close();
  }

  private async open(): Promise<void> {
    if (this.destroyed) return;
    if (this.state.phase !== "connecting" || this.state.socket !== null) {
      this.transition({ phase: "connecting", socket: null });
    }
    let connection: SharedNoteLiveConnection;
    try {
      connection = await this.options.connect();
    } catch {
      connection = { status: "error" };
    }
    if (this.destroyed) {
      if (connection.status === "ready") connection.socket.close();
      return;
    }
    if (connection.status === "forbidden") {
      this.pendingUpdates = [];
      this.transition({ phase: "disconnected", reason: "forbidden" });
      return;
    }
    if (connection.status === "error") {
      this.scheduleReconnect();
      return;
    }

    const socket = connection.socket;
    socket.binaryType = "arraybuffer";
    socket.onopen = () => this.handleOpen(socket);
    socket.onmessage = (event) => this.handleMessage(socket, event.data);
    socket.onerror = () => {
      /* onclose follows */
    };
    socket.onclose = () => {
      if (this.destroyed || this.currentSocket() !== socket) return;
      socket.onopen = null;
      socket.onclose = null;
      socket.onerror = null;
      socket.onmessage = null;
      this.scheduleReconnect();
    };
    this.transition({ phase: "connecting", socket });
  }

  private handleOpen(socket: LiveSocket): void {
    if (
      this.destroyed ||
      this.state.phase !== "connecting" ||
      this.state.socket !== socket
    ) {
      return;
    }
    this.transition({
      phase: "syncing",
      socket,
      capability: null,
      syncStep2Received: false,
    });
    this.sendSyncStep1(socket);
  }

  private scheduleReconnect(): void {
    if (this.destroyed) return;
    this.transition({ phase: "disconnected", reason: "offline" });
    if (this.reconnectTimer !== null) return;
    const delay = Math.min(
      RECONNECT_MAX_MS,
      RECONNECT_BASE_MS * 2 ** Math.min(this.attempts, 5),
    );
    this.attempts += 1;
    this.reconnectTimer = this.setTimeoutFn(() => {
      this.reconnectTimer = null;
      void this.open();
    }, delay);
  }

  private handleMessage(socket: LiveSocket, data: unknown): void {
    if (this.destroyed || this.currentSocket() !== socket) return;
    if (typeof data === "string") {
      const control = parseSharedNoteLiveControlMessage(data);
      if (!control) return;
      this.handleControl(socket, control);
      return;
    }
    if (!(data instanceof ArrayBuffer)) return;
    const decoder = decoding.createDecoder(new Uint8Array(data));
    if (decoding.readVarUint(decoder) !== MESSAGE_SYNC) return;
    const encoder = encoding.createEncoder();
    encoding.writeVarUint(encoder, MESSAGE_SYNC);
    const messageType = syncProtocol.readSyncMessage(
      decoder,
      encoder,
      this.doc,
      this,
    );
    if (encoding.length(encoder) > 1) {
      this.sendFrame(socket, encoding.toUint8Array(encoder));
    }
    if (messageType === syncProtocol.messageYjsSyncStep2) {
      if (this.state.phase === "syncing") {
        if (this.state.capability !== null) {
          this.attempts = 0;
          const capability = this.state.capability;
          this.transition({ phase: "ready", socket, capability });
          if (capability === "editor") {
            this.flushPendingUpdates(socket);
          }
        } else if (!this.state.syncStep2Received) {
          this.transition({
            phase: "syncing",
            socket,
            capability: null,
            syncStep2Received: true,
          });
        }
      } else if (this.state.phase === "resetting") {
        this.attempts = 0;
        if (this.state.capability !== null) {
          const capability = this.state.capability;
          this.transition({ phase: "ready", socket, capability });
          if (capability === "editor") {
            this.flushPendingUpdates(socket);
          }
        } else {
          this.transition({
            phase: "syncing",
            socket,
            capability: null,
            syncStep2Received: true,
          });
        }
      }
    }
  }

  private handleControl(
    socket: LiveSocket,
    control: SharedNoteLiveControlMessage,
  ): void {
    if (this.destroyed || this.currentSocket() !== socket) return;
    if (control.type === "reset") {
      const capability = this.currentCapability();
      this.pendingUpdates = [];
      const previous = this.doc;
      this.doc = this.createDoc();
      previous.destroy();
      this.state = { phase: "resetting", socket, capability };
      this.options.onReset?.();
      for (const listener of this.listeners) listener();
      if (this.destroyed || this.currentSocket() !== socket) return;
      if (!this.sendSyncStep1(socket)) {
        this.detachAndCloseSocket();
        this.scheduleReconnect();
      }
      return;
    }

    this.options.onRemoteRevision?.(control.contentRevision);
    if (control.capability === "viewer") {
      this.pendingUpdates = [];
    }
    const syncStep2Received =
      this.state.phase === "syncing"
        ? this.state.syncStep2Received
        : this.state.phase === "ready";
    this.state = {
      phase: "syncing",
      socket,
      capability: control.capability,
      syncStep2Received,
    };
    if (
      control.seedRequired &&
      control.capability === "editor" &&
      this.fragment.length === 0
    ) {
      let seeded = false;
      const seedDoc = this.doc;
      const onSeedUpdate = (_update: Uint8Array, origin: unknown) => {
        if (origin === LIVE_SEED_ORIGIN) seeded = true;
      };
      seedDoc.on("update", onSeedUpdate);
      try {
        seedDoc.transact(
          () => this.options.seed(this.fragment),
          LIVE_SEED_ORIGIN,
        );
      } finally {
        seedDoc.off("update", onSeedUpdate);
      }
      if (seeded) {
        if (this.doc === seedDoc) {
          this.seededDoc = seedDoc;
        }
      } else if (
        !this.destroyed &&
        this.currentSocket() === socket &&
        socket.readyState === LIVE_SOCKET_OPEN
      ) {
        socket.send(JSON.stringify({ type: "seedSkipped" }));
      }
    }
    if (this.destroyed || this.currentSocket() !== socket) return;
    if (syncStep2Received) {
      this.attempts = 0;
      this.transition({
        phase: "ready",
        socket,
        capability: control.capability,
      });
      if (control.capability === "editor") {
        this.flushPendingUpdates(socket);
      }
    } else {
      this.transition({
        phase: "syncing",
        socket,
        capability: control.capability,
        syncStep2Received: false,
      });
    }
  }
}

type FlushPhase = "idle" | "flushing" | "flush_queued";

interface CapturedDraft {
  doc: Y.Doc;
  title: string;
  body: unknown;
  recordedRevisions: ReadonlyMap<number, string>;
}

interface ConflictTarget {
  revision: number;
  signatureHash: string;
}

type ConflictState =
  | { kind: "none" }
  | {
      kind: "blocked";
      source: "initial_reconciliation" | "save_conflict";
      target: ConflictTarget | null;
    };

interface SyncedDocBaseline {
  signatureHash: string;
  fromRemoteAfterBase: boolean;
  boundRevision: number | null;
}

type ConflictAdoption =
  | { kind: "adopted"; revision: number }
  | { kind: "blocked"; target: ConflictTarget | null };

interface FlushAttemptOutcome {
  result: SharedNoteWebEditResult;
  conflictTarget: ConflictTarget | null;
}

function canonicalJson(value: unknown): string {
  if (Array.isArray(value)) {
    return `[${value.map((item) => canonicalJson(item)).join(",")}]`;
  }
  if (typeof value === "object" && value !== null) {
    const entries = Object.entries(value as Record<string, unknown>)
      .filter(([, entryValue]) => entryValue !== undefined)
      .sort(([left], [right]) => (left < right ? -1 : left > right ? 1 : 0));
    return `{${entries
      .map(
        ([key, entryValue]) =>
          `${JSON.stringify(key)}:${canonicalJson(entryValue)}`,
      )
      .join(",")}}`;
  }
  return JSON.stringify(value) ?? "null";
}

function bytesToHex(bytes: Uint8Array): string {
  let hex = "";
  for (let i = 0; i < bytes.length; i += 1) {
    hex += bytes[i]!.toString(16).padStart(2, "0");
  }
  return hex;
}

export function snapshotSignatureHash(title: string, body: unknown): string {
  const normalizedBody =
    typeof body === "object" &&
    body !== null &&
    (body as { type?: unknown }).type === "doc"
      ? withoutDuplicateLeadingTitle(body as SharedNoteDocument, title)
      : body;
  const canonical = canonicalJson({
    title: title.trim(),
    body: normalizedBody,
  });
  return bytesToHex(sha256.digest(textEncoder.encode(canonical)));
}

/**
 * Stamps durable revision provenance onto the live `Y.Doc` so other peers and
 * reloaded tabs can tell whether a nonempty relay document incorporates a given
 * stored snapshot revision without trusting historical body matches alone.
 */
export function recordLiveDocRevision(
  doc: Y.Doc | null | undefined,
  snapshot: Pick<SharedNoteSnapshot, "contentRevision" | "title" | "body">,
): void {
  if (
    !doc ||
    !Number.isSafeInteger(snapshot.contentRevision) ||
    snapshot.contentRevision <= 0
  ) {
    return;
  }
  const hash = snapshotSignatureHash(snapshot.title, snapshot.body);
  const key = String(snapshot.contentRevision);
  const revisions = doc.getMap<string>(NOTE_REVISION_MAP_NAME);
  if (revisions.get(key) === hash) {
    return;
  }
  doc.transact(() => {
    revisions.set(key, hash);
    if (revisions.size > MAX_INCORPORATED_SNAPSHOTS) {
      const numericKeys = [...revisions.keys()]
        .map((entry) => Number.parseInt(entry, 10))
        .filter((rev) => Number.isSafeInteger(rev) && rev > 0)
        .sort((left, right) => left - right);
      while (
        revisions.size > MAX_INCORPORATED_SNAPSHOTS &&
        numericKeys.length > 0
      ) {
        const oldest = numericKeys.shift();
        if (oldest === undefined) break;
        revisions.delete(String(oldest));
      }
    }
  }, LIVE_REVISION_META_ORIGIN);
}

function readLiveDocRevisions(doc: Y.Doc): Map<number, string> {
  const map = new Map<number, string>();
  const revisions = doc.getMap<string>(NOTE_REVISION_MAP_NAME);
  revisions.forEach((value, key) => {
    const rev = Number.parseInt(key, 10);
    if (
      Number.isSafeInteger(rev) &&
      rev > 0 &&
      String(rev) === key &&
      typeof value === "string" &&
      value.length > 0
    ) {
      map.set(rev, value);
    }
  });
  return map;
}

function hasRecordedRevision(
  revisions: ReadonlyMap<number, string>,
  revision: number,
  signatureHash: string,
): boolean {
  return revisions.get(revision) === signatureHash;
}

function highestRecordedRevisionBelow(
  revisions: ReadonlyMap<number, string>,
  upperExclusive: number,
): number | null {
  let highest: number | null = null;
  for (const rev of revisions.keys()) {
    if (rev < upperExclusive && (highest === null || rev > highest)) {
      highest = rev;
    }
  }
  return highest;
}

export interface SharedNoteWebEditInput {
  shareId: string;
  baseRevision: number;
  mutationId: string;
  title: string;
  body: unknown;
  attachmentIds: string[];
}

export interface SharedNoteFlushControllerOptions {
  client: SharedNoteLiveClient;
  shareId: string;
  fallbackTitle: string;
  attachmentIds: readonly string[];
  initialRevision: number;
  /**
   * Stored durable snapshot loaded with the page. When supplied, the controller
   * keeps live saves blocked until the collaborative `Y.Doc` is proven to
   * incorporate this snapshot (via seeding, matching content, or recorded
   * revision provenance) so reloading into a stale nonempty relay cannot
   * overwrite newer out-of-band desktop edits.
   */
  initialSnapshot?: Pick<
    SharedNoteSnapshot,
    "contentRevision" | "title" | "body"
  >;
  readBody: (fragment: Y.XmlFragment) => unknown;
  save: (input: SharedNoteWebEditInput) => Promise<SharedNoteWebEditResult>;
  readCurrentSnapshot: () => Promise<SharedNoteSnapshot | null>;
  createMutationId?: () => string;
  debounceMs?: number;
  maxAutoRetries?: number;
  setTimeoutFn?: typeof setTimeout;
  clearTimeoutFn?: typeof clearTimeout;
}

/**
 * Serialized CAS flush state machine for `SharedNoteLiveSurface`.
 *
 * Enforces:
 * - At most one flush in flight at a time (`idle` -> `flushing` -> `flush_queued`).
 * - Binds `draftBaseRevision` strictly to revisions proven to be incorporated in
 *   the active `Y.Doc`; reloading into an older nonempty relay doc keeps saves
 *   blocked until the live document reconciles with the newer stored snapshot.
 * - Requires revision-specific provenance or current/latest synced baseline match
 *   (never superseded historical bodies) before adopting a newer conflicting revision.
 * - Ignores save results from replaced (`reset`) or destroyed documents so stale
 *   responses never advance the replacement document's CAS base.
 * - Re-evaluates conflict blocks once reconnect or remote updates incorporate the
 *   conflicting revision into the live document.
 * - `flushAndDestroy()` captures unsaved edits before teardown and retains the
 *   final draft across bounded retries on transient save errors.
 */
export class SharedNoteFlushController {
  private readonly client: SharedNoteLiveClient;
  private readonly shareId: string;
  private readonly fallbackTitle: string;
  private readonly attachmentIds: string[];
  private readonly initialRevision: number;
  private readonly initialSnapshot: Pick<
    SharedNoteSnapshot,
    "contentRevision" | "title" | "body"
  > | null;
  private readonly initialSnapshotHash: string | null;
  private readonly readBody: (fragment: Y.XmlFragment) => unknown;
  private readonly save: (
    input: SharedNoteWebEditInput,
  ) => Promise<SharedNoteWebEditResult>;
  private readonly readCurrentSnapshot: () => Promise<SharedNoteSnapshot | null>;
  private readonly createMutationId: () => string;
  private readonly debounceMs: number;
  private readonly maxAutoRetries: number;
  private readonly setTimeoutFn: typeof setTimeout;
  private readonly clearTimeoutFn: typeof clearTimeout;

  private phase: FlushPhase = "idle";
  private dirty = false;
  private draftBaseRevision: number | null;
  private observedRemoteRevision: number;
  private flushTimer: ReturnType<typeof setTimeout> | null = null;
  private failedFlushes = 0;
  private flushForbidden = false;
  private conflict: ConflictState = { kind: "none" };
  private liveDocReconciled: boolean;
  private docInitialized = false;
  private conflictRecheckInFlight = false;
  private destroyed = false;
  private wasReady: boolean;
  private boundDoc: Y.Doc;
  private unsubscribeClient: (() => void) | null = null;
  private readonly listeners = new Set<() => void>();
  private latestSyncedBaseline: SyncedDocBaseline | null = null;
  private lastFragmentHash: string | null = null;
  private pendingUnmountDraft: CapturedDraft | null = null;
  private drainPromise: Promise<void> | null = null;

  constructor(options: SharedNoteFlushControllerOptions) {
    this.client = options.client;
    this.shareId = options.shareId;
    this.fallbackTitle = options.fallbackTitle;
    this.attachmentIds = [...options.attachmentIds];
    this.initialRevision = options.initialRevision;
    this.initialSnapshot = options.initialSnapshot ?? null;
    this.initialSnapshotHash = this.initialSnapshot
      ? snapshotSignatureHash(
          this.initialSnapshot.title,
          this.initialSnapshot.body,
        )
      : null;
    this.draftBaseRevision =
      this.initialSnapshot === null ? options.initialRevision : null;
    this.liveDocReconciled = this.initialSnapshot === null;
    this.observedRemoteRevision = Math.max(
      options.initialRevision,
      this.initialSnapshot?.contentRevision ?? 0,
    );
    this.readBody = options.readBody;
    this.save = options.save;
    this.readCurrentSnapshot = options.readCurrentSnapshot;
    this.createMutationId =
      options.createMutationId ?? (() => crypto.randomUUID());
    this.debounceMs = options.debounceMs ?? DEFAULT_FLUSH_DEBOUNCE_MS;
    this.maxAutoRetries = options.maxAutoRetries ?? DEFAULT_MAX_AUTO_RETRIES;
    this.setTimeoutFn = options.setTimeoutFn ?? setTimeout;
    this.clearTimeoutFn = options.clearTimeoutFn ?? clearTimeout;
    this.wasReady = this.canFlushNow();
    this.boundDoc = this.client.doc;
    if (this.wasReady) {
      this.initializeReadyDoc();
    }
    this.boundDoc.on("update", this.onDocUpdate);
    this.unsubscribeClient = this.client.subscribe(() =>
      this.handleClientChange(),
    );
  }

  isDirty(): boolean {
    return this.dirty;
  }

  hasConflict(): boolean {
    return this.conflict.kind === "blocked";
  }

  isLiveDocReconciled(): boolean {
    return this.liveDocReconciled;
  }

  getRevision(): number | null {
    return this.draftBaseRevision;
  }

  getObservedRemoteRevision(): number {
    return this.observedRemoteRevision;
  }

  subscribe(listener: () => void): () => void {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  }

  observeRemoteRevision(contentRevision: number): void {
    // Only record what the server reported; never advance `draftBaseRevision`
    // without proving that revision's content is incorporated in the live Y.Doc.
    this.observedRemoteRevision = Math.max(
      this.observedRemoteRevision,
      contentRevision,
    );
  }

  handleReset(): void {
    if (this.destroyed) return;
    this.resetForReplacedDoc();
    this.notify();
  }

  private resetForReplacedDoc(): void {
    if (this.client.doc !== this.boundDoc) {
      this.boundDoc.off("update", this.onDocUpdate);
      this.boundDoc = this.client.doc;
      this.boundDoc.on("update", this.onDocUpdate);
    }
    this.dirty = false;
    this.failedFlushes = 0;
    this.flushForbidden = false;
    this.conflict = { kind: "none" };
    this.latestSyncedBaseline = null;
    this.lastFragmentHash = null;
    this.docInitialized = false;
    this.conflictRecheckInFlight = false;
    if (this.initialSnapshot !== null) {
      this.liveDocReconciled = false;
      this.draftBaseRevision = null;
    } else {
      this.liveDocReconciled = true;
      this.draftBaseRevision = this.initialRevision;
    }
    this.clearFlushTimer();
    if (this.phase === "flush_queued") {
      this.phase = "flushing";
    }
  }

  flushNow(): void {
    if (
      this.destroyed ||
      !this.dirty ||
      this.conflict.kind === "blocked" ||
      !this.liveDocReconciled ||
      this.draftBaseRevision === null
    ) {
      return;
    }
    if (!this.canFlushNow()) {
      // Keep `dirty = true` with no timer so reconnecting to `"ready"` drains it.
      this.clearFlushTimer();
      return;
    }
    if (this.phase === "flushing") {
      this.clearFlushTimer();
      this.phase = "flush_queued";
      this.notify();
      return;
    }
    if (this.phase === "flush_queued") {
      this.clearFlushTimer();
      return;
    }
    this.clearFlushTimer();
    this.dirty = false;
    this.phase = "flushing";
    this.notify();
    this.startDrainLoop();
  }

  /**
   * Captures any unsaved edits synchronously before the editor/Y.Doc tears down,
   * detaches UI subscriptions, and lets an outliving drain publish the final
   * draft after any in-flight save settles.
   */
  flushAndDestroy(): Promise<void> {
    if (this.destroyed) {
      return this.drainPromise ?? Promise.resolve();
    }
    const hasUnsavedChanges = this.dirty || this.phase === "flush_queued";
    if (
      hasUnsavedChanges &&
      this.canFlushNow() &&
      this.liveDocReconciled &&
      this.draftBaseRevision !== null &&
      !this.flushForbidden &&
      this.conflict.kind === "none"
    ) {
      const body = this.readBody(this.client.fragment);
      const title = titleFromDocument(body, this.fallbackTitle);
      this.pendingUnmountDraft = {
        doc: this.client.doc,
        title,
        body,
        recordedRevisions: readLiveDocRevisions(this.client.doc),
      };
    }
    this.destroyed = true;
    this.clearFlushTimer();
    this.boundDoc.off("update", this.onDocUpdate);
    this.unsubscribeClient?.();
    this.unsubscribeClient = null;
    this.listeners.clear();

    if (this.phase === "idle" && this.pendingUnmountDraft !== null) {
      this.dirty = false;
      this.phase = "flushing";
      this.startDrainLoop();
    }
    return this.drainPromise ?? Promise.resolve();
  }

  destroy(): void {
    if (this.destroyed) return;
    this.destroyed = true;
    this.pendingUnmountDraft = null;
    this.clearFlushTimer();
    this.boundDoc.off("update", this.onDocUpdate);
    this.unsubscribeClient?.();
    this.unsubscribeClient = null;
    this.listeners.clear();
  }

  private startDrainLoop(): void {
    const loop = this.runFlushLoop().finally(() => {
      if (this.drainPromise === loop) {
        this.drainPromise = null;
      }
    });
    this.drainPromise = loop;
  }

  private canFlushNow(): boolean {
    const status = this.client.getStatus();
    return (
      this.client.isSynced() &&
      status.kind === "live" &&
      status.capability === "editor"
    );
  }

  private notify(): void {
    if (this.destroyed) return;
    for (const listener of this.listeners) listener();
  }

  private clearFlushTimer(): void {
    if (this.flushTimer !== null) {
      this.clearTimeoutFn(this.flushTimer);
      this.flushTimer = null;
    }
  }

  private scheduleFlush(delayMs: number = this.debounceMs): void {
    if (this.destroyed) return;
    this.clearFlushTimer();
    this.flushTimer = this.setTimeoutFn(() => {
      this.flushTimer = null;
      this.flushNow();
    }, delayMs);
  }

  private readCurrentDraft(): { title: string; body: unknown; hash: string } {
    const body = this.readBody(this.client.fragment);
    const title = titleFromDocument(body, this.fallbackTitle);
    return {
      title,
      body,
      hash: snapshotSignatureHash(title, body),
    };
  }

  private initializeReadyDoc(): void {
    const { hash } = this.readCurrentDraft();
    this.lastFragmentHash = hash;
    this.docInitialized = true;

    if (this.initialSnapshot === null || this.initialSnapshotHash === null) {
      this.liveDocReconciled = true;
      this.draftBaseRevision = this.draftBaseRevision ?? this.initialRevision;
      this.latestSyncedBaseline = {
        signatureHash: hash,
        fromRemoteAfterBase: true,
        boundRevision: null,
      };
      return;
    }

    const expectedRevision = this.initialSnapshot.contentRevision;
    const expectedHash = this.initialSnapshotHash;
    const recordedRevisions = readLiveDocRevisions(this.client.doc);

    if (this.client.didSeedCurrentDoc()) {
      recordLiveDocRevision(this.client.doc, this.initialSnapshot);
      this.draftBaseRevision = expectedRevision;
      this.liveDocReconciled = true;
      this.conflict = { kind: "none" };
      this.latestSyncedBaseline = {
        signatureHash: hash,
        fromRemoteAfterBase: false,
        boundRevision: expectedRevision,
      };
      this.notify();
      return;
    }

    if (
      hasRecordedRevision(recordedRevisions, expectedRevision, expectedHash)
    ) {
      this.draftBaseRevision = expectedRevision;
      this.liveDocReconciled = true;
      this.conflict = { kind: "none" };
      this.latestSyncedBaseline = {
        signatureHash: hash,
        fromRemoteAfterBase: hash !== expectedHash,
        boundRevision: hash === expectedHash ? expectedRevision : null,
      };
      this.notify();
      return;
    }

    if (hash === expectedHash) {
      this.draftBaseRevision = expectedRevision;
      this.liveDocReconciled = true;
      this.conflict = { kind: "none" };
      this.latestSyncedBaseline = {
        signatureHash: hash,
        fromRemoteAfterBase: false,
        boundRevision: expectedRevision,
      };
      this.notify();
      return;
    }

    // Relay served an existing nonempty Y.Doc that does not prove it
    // incorporates the newer stored snapshot from the page loader. Keep saves
    // blocked and bind the base only to a proven older revision (or unbound).
    // If the live doc or relay has already advanced past `initialSnapshot`
    // (for example after a reset re-seeded by another peer), recheck the
    // authoritative stored snapshot before reconciling.
    const hasNewerRevisionSignal =
      this.observedRemoteRevision > expectedRevision ||
      [...recordedRevisions.keys()].some((rev) => rev > expectedRevision);
    this.draftBaseRevision = highestRecordedRevisionBelow(
      recordedRevisions,
      expectedRevision,
    );
    this.liveDocReconciled = false;
    this.conflict = {
      kind: "blocked",
      source: "initial_reconciliation",
      target: hasNewerRevisionSignal
        ? null
        : {
            revision: expectedRevision,
            signatureHash: expectedHash,
          },
    };
    this.latestSyncedBaseline = {
      signatureHash: hash,
      fromRemoteAfterBase: false,
      boundRevision: this.draftBaseRevision,
    };
    this.notify();
    if (hasNewerRevisionSignal) {
      this.startUnknownConflictRecheck();
    }
  }

  private isRevisionIncorporated(
    revisions: ReadonlyMap<number, string>,
    target: ConflictTarget,
    currentTitle: string,
    currentBody: unknown,
  ): boolean {
    if (hasRecordedRevision(revisions, target.revision, target.signatureHash)) {
      return true;
    }
    const currentHash = snapshotSignatureHash(currentTitle, currentBody);
    if (currentHash === target.signatureHash) {
      return true;
    }
    return (
      this.latestSyncedBaseline !== null &&
      this.latestSyncedBaseline.signatureHash === target.signatureHash &&
      this.latestSyncedBaseline.fromRemoteAfterBase &&
      (this.latestSyncedBaseline.boundRevision === null ||
        this.latestSyncedBaseline.boundRevision >= target.revision)
    );
  }

  private tryReconcileBlockedConflict(): boolean {
    if (
      this.destroyed ||
      !this.canFlushNow() ||
      this.conflict.kind !== "blocked"
    ) {
      return false;
    }
    const target = this.conflict.target;
    if (target === null) {
      this.startUnknownConflictRecheck();
      return false;
    }
    const { title, body, hash } = this.readCurrentDraft();
    const revisions = readLiveDocRevisions(this.client.doc);
    if (!this.isRevisionIncorporated(revisions, target, title, body)) {
      return false;
    }
    this.draftBaseRevision = Math.max(
      this.draftBaseRevision ?? 0,
      target.revision,
    );
    if (
      this.latestSyncedBaseline !== null &&
      this.latestSyncedBaseline.signatureHash === target.signatureHash
    ) {
      this.latestSyncedBaseline = {
        signatureHash: target.signatureHash,
        fromRemoteAfterBase: false,
        boundRevision: target.revision,
      };
    }
    if (hash === target.signatureHash) {
      this.dirty = false;
    }
    this.liveDocReconciled = true;
    this.conflict = { kind: "none" };
    this.failedFlushes = 0;
    this.notify();
    return true;
  }

  private startUnknownConflictRecheck(): void {
    if (this.conflictRecheckInFlight || this.destroyed || !this.canFlushNow()) {
      return;
    }
    const recheckDoc = this.client.doc;
    this.conflictRecheckInFlight = true;
    void (async () => {
      try {
        const remoteSnapshot = await this.readCurrentSnapshot();
        if (
          this.destroyed ||
          this.client.doc !== recheckDoc ||
          this.conflict.kind !== "blocked" ||
          remoteSnapshot === null
        ) {
          return;
        }
        this.observedRemoteRevision = Math.max(
          this.observedRemoteRevision,
          remoteSnapshot.contentRevision,
        );
        this.conflict = {
          ...this.conflict,
          target: {
            revision: remoteSnapshot.contentRevision,
            signatureHash: snapshotSignatureHash(
              remoteSnapshot.title,
              remoteSnapshot.body,
            ),
          },
        };
        if (
          this.tryReconcileBlockedConflict() &&
          this.dirty &&
          !this.flushForbidden &&
          this.phase === "idle" &&
          this.flushTimer === null
        ) {
          this.flushNow();
        }
      } catch {
        // Keep conflict blocked until the next reconnect/sync can verify.
      } finally {
        this.conflictRecheckInFlight = false;
      }
    })();
  }

  private readonly onDocUpdate = (
    _update: Uint8Array,
    origin: unknown,
    doc: Y.Doc,
  ): void => {
    if (this.destroyed || doc !== this.client.doc) {
      return;
    }
    if (origin === this.client) {
      if (this.canFlushNow()) {
        const { hash } = this.readCurrentDraft();
        if (hash !== this.lastFragmentHash) {
          this.lastFragmentHash = hash;
          this.latestSyncedBaseline = {
            signatureHash: hash,
            fromRemoteAfterBase: true,
            boundRevision: null,
          };
        }
        if (
          this.conflict.kind === "blocked" &&
          this.tryReconcileBlockedConflict() &&
          this.dirty &&
          !this.flushForbidden &&
          this.phase === "idle" &&
          this.flushTimer === null
        ) {
          this.flushNow();
        }
      }
      return;
    }
    // Only edits authored in this tab are flushed: remote peers flush their
    // own, and relay/seed/revision-meta updates carry dedicated origins.
    if (origin === LIVE_SEED_ORIGIN || origin === LIVE_REVISION_META_ORIGIN) {
      return;
    }
    this.lastFragmentHash = this.readCurrentDraft().hash;
    this.dirty = true;
    this.flushForbidden = false;
    if (
      this.conflict.kind === "blocked" ||
      !this.liveDocReconciled ||
      this.draftBaseRevision === null
    ) {
      this.notify();
      return;
    }
    if (this.phase === "flushing") {
      this.clearFlushTimer();
      this.phase = "flush_queued";
      this.notify();
      return;
    }
    if (this.phase === "flush_queued") {
      return;
    }
    this.scheduleFlush(this.debounceMs);
    this.notify();
  };

  private handleClientChange(): void {
    if (this.destroyed) return;
    if (this.client.doc !== this.boundDoc) {
      this.resetForReplacedDoc();
    }
    const nowReady = this.canFlushNow();
    const becameReady = !this.wasReady && nowReady;
    this.wasReady = nowReady;
    if (becameReady) {
      this.failedFlushes = 0;
      if (!this.docInitialized) {
        this.initializeReadyDoc();
      } else {
        const { hash } = this.readCurrentDraft();
        if (hash !== this.lastFragmentHash) {
          this.lastFragmentHash = hash;
          this.latestSyncedBaseline = {
            signatureHash: hash,
            fromRemoteAfterBase: true,
            boundRevision: null,
          };
        }
        if (this.conflict.kind === "blocked") {
          this.tryReconcileBlockedConflict();
        }
      }
    }
    if (
      nowReady &&
      this.liveDocReconciled &&
      this.draftBaseRevision !== null &&
      this.dirty &&
      !this.flushForbidden &&
      this.conflict.kind === "none" &&
      this.phase === "idle" &&
      this.flushTimer === null
    ) {
      this.flushNow();
    }
  }

  private async tryAdoptIncorporatedConflict(
    flushDoc: Y.Doc,
    readCurrent: () => { title: string; body: unknown } | null,
    capturedRevisions?: ReadonlyMap<number, string>,
  ): Promise<ConflictAdoption> {
    const remoteSnapshot = await this.readCurrentSnapshot();
    const docStillActive = !this.destroyed && this.client.doc === flushDoc;
    const appliesToUnmountDrain =
      this.destroyed &&
      this.pendingUnmountDraft !== null &&
      this.pendingUnmountDraft.doc === flushDoc;
    if (!docStillActive && !appliesToUnmountDrain) {
      return { kind: "blocked", target: null };
    }
    if (remoteSnapshot === null) {
      return { kind: "blocked", target: null };
    }
    this.observedRemoteRevision = Math.max(
      this.observedRemoteRevision,
      remoteSnapshot.contentRevision,
    );
    const target: ConflictTarget = {
      revision: remoteSnapshot.contentRevision,
      signatureHash: snapshotSignatureHash(
        remoteSnapshot.title,
        remoteSnapshot.body,
      ),
    };
    const current = readCurrent();
    if (current === null) {
      return { kind: "blocked", target };
    }
    const revisions = capturedRevisions ?? readLiveDocRevisions(flushDoc);
    if (
      this.draftBaseRevision !== null &&
      remoteSnapshot.contentRevision > this.draftBaseRevision &&
      this.isRevisionIncorporated(
        revisions,
        target,
        current.title,
        current.body,
      )
    ) {
      this.draftBaseRevision = remoteSnapshot.contentRevision;
      if (
        this.latestSyncedBaseline !== null &&
        this.latestSyncedBaseline.signatureHash === target.signatureHash
      ) {
        this.latestSyncedBaseline = {
          signatureHash: target.signatureHash,
          fromRemoteAfterBase: false,
          boundRevision: remoteSnapshot.contentRevision,
        };
      }
      return { kind: "adopted", revision: remoteSnapshot.contentRevision };
    }
    return { kind: "blocked", target };
  }

  private async executeFlushAttempt(
    flushDoc: Y.Doc,
  ): Promise<FlushAttemptOutcome> {
    let baselineBeforeAttempt = this.latestSyncedBaseline;
    const attempt = async (): Promise<SharedNoteWebEditResult> => {
      if (this.draftBaseRevision === null) {
        return { status: "conflict" };
      }
      // Re-read the live fragment right before every request so conflict retries
      // never overwrite newer edits with a stale pre-conflict body snapshot, and
      // mark already-captured queued edits as included in this request.
      const body = this.readBody(this.client.fragment);
      const title = titleFromDocument(body, this.fallbackTitle);
      this.dirty = false;
      if (this.phase === "flush_queued") {
        this.phase = "flushing";
      }
      baselineBeforeAttempt = this.latestSyncedBaseline;
      return this.save({
        shareId: this.shareId,
        baseRevision: this.draftBaseRevision,
        mutationId: this.createMutationId(),
        title,
        body,
        attachmentIds: this.attachmentIds,
      });
    };

    let result = await attempt();
    let conflictTarget: ConflictTarget | null = null;
    if (
      result.status === "conflict" &&
      !this.destroyed &&
      this.client.doc === flushDoc
    ) {
      const resolution = await this.tryAdoptIncorporatedConflict(
        flushDoc,
        () => {
          if (
            this.destroyed ||
            this.client.doc !== flushDoc ||
            !this.canFlushNow()
          ) {
            return null;
          }
          const body = this.readBody(this.client.fragment);
          return { title: titleFromDocument(body, this.fallbackTitle), body };
        },
      );
      if (
        resolution.kind === "adopted" &&
        !this.destroyed &&
        this.client.doc === flushDoc &&
        this.canFlushNow()
      ) {
        result = await attempt();
        if (result.status === "conflict") {
          conflictTarget = null;
        }
      } else if (resolution.kind === "blocked") {
        conflictTarget = resolution.target;
      }
    }
    const docStillActive = !this.destroyed && this.client.doc === flushDoc;
    const appliesToUnmountDrain =
      this.destroyed &&
      this.pendingUnmountDraft !== null &&
      this.pendingUnmountDraft.doc === flushDoc;
    if (
      result.status === "ready" &&
      (docStillActive || appliesToUnmountDrain)
    ) {
      this.draftBaseRevision = Math.max(
        this.draftBaseRevision ?? 0,
        result.snapshot.contentRevision,
      );
      this.observedRemoteRevision = Math.max(
        this.observedRemoteRevision,
        result.snapshot.contentRevision,
      );
      if (docStillActive) {
        recordLiveDocRevision(flushDoc, result.snapshot);
        const savedHash = snapshotSignatureHash(
          result.snapshot.title,
          result.snapshot.body,
        );
        if (this.latestSyncedBaseline === baselineBeforeAttempt) {
          this.latestSyncedBaseline = {
            signatureHash: savedHash,
            fromRemoteAfterBase: false,
            boundRevision: result.snapshot.contentRevision,
          };
        }
      }
    }
    return { result, conflictTarget };
  }

  private async saveCapturedDraft(
    draft: CapturedDraft,
  ): Promise<SharedNoteWebEditResult> {
    const attempt = async (): Promise<SharedNoteWebEditResult> => {
      if (this.draftBaseRevision === null) {
        return { status: "conflict" };
      }
      return this.save({
        shareId: this.shareId,
        baseRevision: this.draftBaseRevision,
        mutationId: this.createMutationId(),
        title: draft.title,
        body: draft.body,
        attachmentIds: this.attachmentIds,
      });
    };

    let result = await attempt();
    let conflictTarget: ConflictTarget | null = null;
    if (result.status === "conflict") {
      const resolution = await this.tryAdoptIncorporatedConflict(
        draft.doc,
        () => draft,
        draft.recordedRevisions,
      );
      if (resolution.kind === "adopted") {
        result = await attempt();
      } else {
        conflictTarget = resolution.target;
      }
    }
    if (result.status === "ready") {
      this.draftBaseRevision = Math.max(
        this.draftBaseRevision ?? 0,
        result.snapshot.contentRevision,
      );
      this.observedRemoteRevision = Math.max(
        this.observedRemoteRevision,
        result.snapshot.contentRevision,
      );
      this.dirty = false;
    } else if (result.status === "conflict") {
      this.conflict = {
        kind: "blocked",
        source: "save_conflict",
        target: conflictTarget,
      };
      this.dirty = true;
    } else if (result.status === "forbidden") {
      this.flushForbidden = true;
      this.dirty = true;
    } else {
      this.dirty = true;
    }
    return result;
  }

  private async drainCapturedDraft(
    draft: CapturedDraft,
    afterInFlightError: boolean,
  ): Promise<void> {
    const maxAttempts = afterInFlightError
      ? Math.max(1, this.maxAutoRetries)
      : 1 + Math.max(0, this.maxAutoRetries);
    try {
      for (let attempt = 0; attempt < maxAttempts; attempt += 1) {
        let result: SharedNoteWebEditResult;
        try {
          result = await this.saveCapturedDraft(draft);
        } catch {
          result = { status: "error" };
          this.dirty = true;
        }
        if (
          result.status === "ready" ||
          result.status === "conflict" ||
          result.status === "forbidden"
        ) {
          return;
        }
      }
    } finally {
      if (this.pendingUnmountDraft === draft) {
        this.pendingUnmountDraft = null;
      }
    }
  }

  private async runFlushLoop(): Promise<void> {
    while (true) {
      if (this.destroyed) {
        const finalDraft = this.pendingUnmountDraft;
        if (finalDraft !== null) {
          await this.drainCapturedDraft(finalDraft, false);
        }
        this.phase = "idle";
        return;
      }

      const flushDoc = this.client.doc;
      let outcome: FlushAttemptOutcome;
      try {
        outcome = await this.executeFlushAttempt(flushDoc);
      } catch {
        outcome = { result: { status: "error" }, conflictTarget: null };
      }
      const { result, conflictTarget } = outcome;

      if (this.destroyed) {
        const finalDraft = this.pendingUnmountDraft;
        if (finalDraft !== null) {
          if (result.status === "forbidden") {
            this.pendingUnmountDraft = null;
            this.flushForbidden = true;
            this.dirty = true;
          } else if (result.status === "ready") {
            await this.drainCapturedDraft(finalDraft, false);
          } else if (result.status === "conflict") {
            let canProceed = false;
            if (finalDraft.doc === flushDoc) {
              try {
                const resolution = await this.tryAdoptIncorporatedConflict(
                  finalDraft.doc,
                  () => finalDraft,
                  finalDraft.recordedRevisions,
                );
                if (resolution.kind === "adopted") {
                  canProceed = true;
                } else {
                  this.conflict = {
                    kind: "blocked",
                    source: "save_conflict",
                    target: resolution.target,
                  };
                  this.dirty = true;
                }
              } catch {
                this.dirty = true;
              }
            } else {
              canProceed = true;
            }
            if (canProceed) {
              await this.drainCapturedDraft(finalDraft, false);
            } else {
              this.pendingUnmountDraft = null;
            }
          } else {
            await this.drainCapturedDraft(finalDraft, true);
          }
        } else if (
          result.status === "conflict" &&
          this.client.doc === flushDoc
        ) {
          this.conflict = {
            kind: "blocked",
            source: "save_conflict",
            target: conflictTarget,
          };
          this.dirty = true;
        }
        this.phase = "idle";
        return;
      }

      if (this.client.doc !== flushDoc) {
        if (
          this.dirty &&
          !this.flushForbidden &&
          this.conflict.kind === "none" &&
          this.liveDocReconciled &&
          this.draftBaseRevision !== null &&
          this.canFlushNow()
        ) {
          this.dirty = false;
          this.phase = "flushing";
          this.notify();
          continue;
        }
        this.phase = "idle";
        this.notify();
        return;
      }

      if (result.status === "ready") {
        this.failedFlushes = 0;
        this.flushForbidden = false;
        this.conflict = { kind: "none" };
        if (this.phase === "flush_queued" || this.dirty) {
          if (this.canFlushNow()) {
            this.dirty = false;
            this.phase = "flushing";
            this.notify();
            continue;
          }
          // Socket dropped while flushing: keep dirty so reconnect drains it.
          this.dirty = true;
          this.phase = "idle";
          this.notify();
          return;
        }
        this.phase = "idle";
        this.notify();
        return;
      }

      this.dirty = true;
      this.phase = "idle";
      this.failedFlushes += 1;
      if (result.status === "forbidden") {
        this.flushForbidden = true;
      } else if (result.status === "conflict") {
        this.conflict = {
          kind: "blocked",
          source: "save_conflict",
          target: conflictTarget,
        };
        if (
          conflictTarget !== null &&
          this.canFlushNow() &&
          this.tryReconcileBlockedConflict() &&
          this.dirty &&
          !this.flushForbidden
        ) {
          this.dirty = false;
          this.phase = "flushing";
          this.notify();
          continue;
        }
      } else if (
        this.failedFlushes <= this.maxAutoRetries &&
        this.canFlushNow()
      ) {
        this.scheduleFlush(this.debounceMs * 2 ** this.failedFlushes);
      }
      this.notify();
      return;
    }
  }
}

/** Extracts the note title from the leading heading, if present. */
export function titleFromDocument(body: unknown, fallback: string): string {
  if (typeof body !== "object" || body === null) return fallback;
  const content = (body as { content?: unknown }).content;
  if (!Array.isArray(content) || content.length === 0) return fallback;
  const first = content[0] as { type?: unknown; content?: unknown };
  if (first.type !== "heading" || !Array.isArray(first.content)) {
    return fallback;
  }
  const text = first.content
    .map((node: { text?: unknown }) =>
      typeof node.text === "string" ? node.text : "",
    )
    .join("")
    .trim();
  return text.length > 0 ? text : fallback;
}
