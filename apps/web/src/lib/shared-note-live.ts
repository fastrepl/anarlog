import * as decoding from "lib0/decoding";
import * as encoding from "lib0/encoding";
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

export const LIVE_SOCKET_CONNECTING = 0;
export const LIVE_SOCKET_OPEN = 1;
export const LIVE_SOCKET_CLOSING = 2;
export const LIVE_SOCKET_CLOSED = 3;

const MESSAGE_SYNC = 0;
/** Transaction origin used when this client seeds an empty relay document. */
export const LIVE_SEED_ORIGIN = Symbol("shared-note-live-seed");
const RECONNECT_BASE_MS = 1_000;
const RECONNECT_MAX_MS = 30_000;
const DEFAULT_FLUSH_DEBOUNCE_MS = 2_000;
const DEFAULT_MAX_AUTO_RETRIES = 3;
const MAX_INCORPORATED_SNAPSHOTS = 32;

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
      if (
        !seeded &&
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
  title: string;
  body: unknown;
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
 * - Keeps the draft's CAS base revision separate from observed remote revisions so
 *   reconnecting or retrying after an out-of-band publish never overwrites unmerged
 *   durable edits without incorporating their content.
 * - Conflict retries and queued flushes always re-read the CURRENT live `Y.Doc`
 *   fragment and mark captured edits flushed so retries never double-publish.
 * - Local edits made before or during a transient disconnect stay marked dirty
 *   and automatically drain once the live client reconnects and reaches `"ready"`.
 * - `flushAndDestroy()` captures any unsaved edits before the `Y.Doc` is torn
 *   down so an outliving drain publishes the final draft after unmount.
 */
export class SharedNoteFlushController {
  private readonly client: SharedNoteLiveClient;
  private readonly shareId: string;
  private readonly fallbackTitle: string;
  private readonly attachmentIds: string[];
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
  private draftBaseRevision: number;
  private observedRemoteRevision: number;
  private flushTimer: ReturnType<typeof setTimeout> | null = null;
  private failedFlushes = 0;
  private flushForbidden = false;
  private conflictBlocked = false;
  private destroyed = false;
  private wasReady: boolean;
  private boundDoc: Y.Doc;
  private unsubscribeClient: (() => void) | null = null;
  private readonly listeners = new Set<() => void>();
  private readonly incorporatedSnapshots = new Set<string>();
  private pendingUnmountDraft: CapturedDraft | null = null;
  private drainPromise: Promise<void> | null = null;

  constructor(options: SharedNoteFlushControllerOptions) {
    this.client = options.client;
    this.shareId = options.shareId;
    this.fallbackTitle = options.fallbackTitle;
    this.attachmentIds = [...options.attachmentIds];
    this.draftBaseRevision = options.initialRevision;
    this.observedRemoteRevision = options.initialRevision;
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
      this.recordCurrentDocSnapshot();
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
    return this.conflictBlocked;
  }

  getRevision(): number {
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
    this.dirty = false;
    this.failedFlushes = 0;
    this.flushForbidden = false;
    this.conflictBlocked = false;
    this.incorporatedSnapshots.clear();
    this.clearFlushTimer();
    if (this.phase === "flush_queued") {
      this.phase = "flushing";
    }
    this.notify();
  }

  flushNow(): void {
    if (this.destroyed || !this.dirty || this.conflictBlocked) return;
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
      !this.flushForbidden &&
      !this.conflictBlocked
    ) {
      const body = this.readBody(this.client.fragment);
      const title = titleFromDocument(body, this.fallbackTitle);
      this.pendingUnmountDraft = { title, body };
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

  private snapshotSignature(title: string, body: unknown): string {
    const normalizedBody =
      typeof body === "object" &&
      body !== null &&
      (body as { type?: unknown }).type === "doc"
        ? withoutDuplicateLeadingTitle(body as SharedNoteDocument, title)
        : body;
    return canonicalJson({
      title: title.trim(),
      body: normalizedBody,
    });
  }

  private recordIncorporatedSnapshot(title: string, body: unknown): void {
    const signature = this.snapshotSignature(title, body);
    this.incorporatedSnapshots.delete(signature);
    this.incorporatedSnapshots.add(signature);
    while (this.incorporatedSnapshots.size > MAX_INCORPORATED_SNAPSHOTS) {
      const oldest = this.incorporatedSnapshots.values().next().value;
      if (oldest === undefined) break;
      this.incorporatedSnapshots.delete(oldest);
    }
  }

  private recordCurrentDocSnapshot(): void {
    const body = this.readBody(this.client.fragment);
    this.recordIncorporatedSnapshot(
      titleFromDocument(body, this.fallbackTitle),
      body,
    );
  }

  private hasIncorporatedSnapshot(
    remote: SharedNoteSnapshot,
    currentTitle: string,
    currentBody: unknown,
  ): boolean {
    const remoteSignature = this.snapshotSignature(remote.title, remote.body);
    if (this.incorporatedSnapshots.has(remoteSignature)) {
      return true;
    }
    return (
      this.snapshotSignature(currentTitle, currentBody) === remoteSignature
    );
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
        this.recordCurrentDocSnapshot();
      }
      return;
    }
    // Only edits authored in this tab are flushed: remote peers flush their
    // own, and relay-applied updates carry the client as origin.
    if (origin === LIVE_SEED_ORIGIN) {
      return;
    }
    this.dirty = true;
    this.flushForbidden = false;
    if (this.conflictBlocked) {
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
      this.boundDoc.off("update", this.onDocUpdate);
      this.boundDoc = this.client.doc;
      this.boundDoc.on("update", this.onDocUpdate);
    }
    const nowReady = this.canFlushNow();
    const becameReady = !this.wasReady && nowReady;
    this.wasReady = nowReady;
    if (becameReady) {
      this.failedFlushes = 0;
      this.recordCurrentDocSnapshot();
    }
    if (
      nowReady &&
      this.dirty &&
      !this.flushForbidden &&
      !this.conflictBlocked &&
      this.phase === "idle" &&
      this.flushTimer === null
    ) {
      this.flushNow();
    }
  }

  private async tryAdoptIncorporatedConflict(
    readCurrent: () => CapturedDraft | null,
  ): Promise<boolean> {
    const remoteSnapshot = await this.readCurrentSnapshot();
    if (remoteSnapshot === null) return false;
    this.observedRemoteRevision = Math.max(
      this.observedRemoteRevision,
      remoteSnapshot.contentRevision,
    );
    const current = readCurrent();
    if (current === null) return false;
    if (
      remoteSnapshot.contentRevision > this.draftBaseRevision &&
      this.hasIncorporatedSnapshot(remoteSnapshot, current.title, current.body)
    ) {
      this.draftBaseRevision = remoteSnapshot.contentRevision;
      return true;
    }
    return false;
  }

  private async executeFlushAttempt(
    flushDoc: Y.Doc,
  ): Promise<SharedNoteWebEditResult> {
    const attempt = async (): Promise<SharedNoteWebEditResult> => {
      // Re-read the live fragment right before every request so conflict retries
      // never overwrite newer edits with a stale pre-conflict body snapshot, and
      // mark already-captured queued edits as included in this request.
      const body = this.readBody(this.client.fragment);
      const title = titleFromDocument(body, this.fallbackTitle);
      this.dirty = false;
      if (this.phase === "flush_queued") {
        this.phase = "flushing";
      }
      this.recordIncorporatedSnapshot(title, body);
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
    if (
      result.status === "conflict" &&
      !this.destroyed &&
      this.client.doc === flushDoc
    ) {
      const adopted = await this.tryAdoptIncorporatedConflict(() => {
        if (
          this.destroyed ||
          this.client.doc !== flushDoc ||
          !this.canFlushNow()
        ) {
          return null;
        }
        const body = this.readBody(this.client.fragment);
        return { title: titleFromDocument(body, this.fallbackTitle), body };
      });
      if (
        adopted &&
        !this.destroyed &&
        this.client.doc === flushDoc &&
        this.canFlushNow()
      ) {
        result = await attempt();
      }
    }
    if (result.status === "ready") {
      this.draftBaseRevision = Math.max(
        this.draftBaseRevision,
        result.snapshot.contentRevision,
      );
      this.observedRemoteRevision = Math.max(
        this.observedRemoteRevision,
        result.snapshot.contentRevision,
      );
      this.recordIncorporatedSnapshot(
        result.snapshot.title,
        result.snapshot.body,
      );
    }
    return result;
  }

  private async saveCapturedDraft(
    draft: CapturedDraft,
  ): Promise<SharedNoteWebEditResult> {
    const attempt = async (): Promise<SharedNoteWebEditResult> => {
      this.recordIncorporatedSnapshot(draft.title, draft.body);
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
    if (result.status === "conflict") {
      const adopted = await this.tryAdoptIncorporatedConflict(() => draft);
      if (adopted) {
        result = await attempt();
      }
    }
    if (result.status === "ready") {
      this.draftBaseRevision = Math.max(
        this.draftBaseRevision,
        result.snapshot.contentRevision,
      );
      this.observedRemoteRevision = Math.max(
        this.observedRemoteRevision,
        result.snapshot.contentRevision,
      );
      this.recordIncorporatedSnapshot(
        result.snapshot.title,
        result.snapshot.body,
      );
      this.dirty = false;
    } else if (result.status === "conflict") {
      this.conflictBlocked = true;
      this.dirty = true;
    } else {
      this.dirty = true;
    }
    return result;
  }

  private async runFlushLoop(): Promise<void> {
    while (true) {
      if (this.destroyed) {
        if (this.pendingUnmountDraft !== null) {
          const finalDraft = this.pendingUnmountDraft;
          this.pendingUnmountDraft = null;
          try {
            await this.saveCapturedDraft(finalDraft);
          } catch {
            this.dirty = true;
          }
        }
        this.phase = "idle";
        return;
      }

      const flushDoc = this.client.doc;
      let result: SharedNoteWebEditResult;
      try {
        result = await this.executeFlushAttempt(flushDoc);
      } catch {
        result = { status: "error" };
      }

      if (this.destroyed) {
        const finalDraft = this.pendingUnmountDraft;
        this.pendingUnmountDraft = null;
        if (finalDraft !== null) {
          if (result.status === "ready") {
            try {
              await this.saveCapturedDraft(finalDraft);
            } catch {
              this.dirty = true;
            }
          } else if (result.status === "conflict") {
            try {
              const adopted = await this.tryAdoptIncorporatedConflict(
                () => finalDraft,
              );
              if (adopted) {
                await this.saveCapturedDraft(finalDraft);
              } else {
                this.conflictBlocked = true;
                this.dirty = true;
              }
            } catch {
              this.dirty = true;
            }
          } else {
            this.dirty = true;
          }
        } else if (result.status === "conflict") {
          this.conflictBlocked = true;
          this.dirty = true;
        }
        this.phase = "idle";
        return;
      }

      if (this.client.doc !== flushDoc) {
        if (
          this.dirty &&
          !this.flushForbidden &&
          !this.conflictBlocked &&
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
        this.conflictBlocked = false;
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
        this.conflictBlocked = true;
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
