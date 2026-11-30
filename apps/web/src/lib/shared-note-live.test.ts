import * as decoding from "lib0/decoding";
import * as encoding from "lib0/encoding";
import assert from "node:assert/strict";
import test from "node:test";
import { Schema } from "prosemirror-model";
import {
  prosemirrorJSONToYXmlFragment,
  yXmlFragmentToProsemirrorJSON,
} from "y-prosemirror";
import * as syncProtocol from "y-protocols/sync";
import * as Y from "yjs";

import {
  buildSharedNoteLiveSocketUrl,
  LIVE_SOCKET_CLOSED,
  LIVE_SOCKET_CONNECTING,
  LIVE_SOCKET_OPEN,
  type LiveSocket,
  NOTE_FRAGMENT_NAME,
  NOTE_REVISION_MAP_NAME,
  parseSharedNoteLiveControlMessage,
  parseSharedNoteLiveTicket,
  recordLiveDocRevision,
  SharedNoteFlushController,
  SharedNoteLiveClient,
  snapshotSignatureHash,
  type SharedNoteWebEditInput,
  type SharedNoteWebEditResult,
} from "./shared-note-live.ts";
import {
  type SharedNoteDocument,
  type SharedNoteSnapshot,
  withoutDuplicateLeadingTitle,
} from "./shared-notes.ts";

/** In-memory socket paired with a yjs doc standing in for the relay. */
class FakeRelay {
  readonly doc = new Y.Doc();
  readonly sockets: FakeSocket[] = [];
  seedRequired: boolean;
  asyncReplies: boolean;

  constructor(seedRequired: boolean, options?: { asyncReplies?: boolean }) {
    this.seedRequired = seedRequired;
    this.asyncReplies = options?.asyncReplies ?? false;
  }

  open(
    capability: "editor" | "viewer" = "editor",
    options?: { manualOpen?: boolean; contentRevision?: number },
  ): FakeSocket {
    const socket = new FakeSocket(this, capability);
    this.sockets.push(socket);
    if (!options?.manualOpen) {
      setTimeout(() => {
        this.completeOpen(socket, capability, options?.contentRevision ?? 7);
      }, 0);
    }
    return socket;
  }

  completeOpen(
    socket: FakeSocket,
    capability: "editor" | "viewer" = "editor",
    contentRevision = 7,
  ): void {
    if (socket.closed) return;
    socket.readyState = LIVE_SOCKET_OPEN;
    socket.onopen?.(new Event("open"));
    socket.onmessage?.(
      new MessageEvent("message", {
        data: JSON.stringify({
          type: "ready",
          capability,
          contentRevision,
          seedRequired: this.seedRequired,
        }),
      }),
    );
    this.seedRequired = false;
  }

  /**
   * Emulates `crates/api-sync/src/live_docs.rs` on seed rejection: sends
   * `{"type":"reset"}` followed immediately by `SyncStep2` with the full
   * authoritative document state.
   */
  sendReset(socket: FakeSocket): void {
    if (socket.closed) return;
    const encoder = encoding.createEncoder();
    encoding.writeVarUint(encoder, 0);
    syncProtocol.writeSyncStep2(encoder, this.doc);
    const fullStateFrame = encoding.toUint8Array(encoder).buffer;
    const deliverFullState = () => {
      if (socket.closed) return;
      socket.onmessage?.(new MessageEvent("message", { data: fullStateFrame }));
    };

    if (this.asyncReplies) {
      // Queue full state ahead of any reply to the client's subsequent SyncStep1.
      setTimeout(deliverFullState, 0);
      socket.onmessage?.(
        new MessageEvent("message", {
          data: JSON.stringify({ type: "reset" }),
        }),
      );
    } else {
      socket.onmessage?.(
        new MessageEvent("message", {
          data: JSON.stringify({ type: "reset" }),
        }),
      );
      deliverFullState();
    }
  }
}

class FakeSocket implements LiveSocket {
  readyState: number = LIVE_SOCKET_CONNECTING;
  binaryType: BinaryType = "arraybuffer";
  onopen: ((event: Event) => void) | null = null;
  onclose: ((event: CloseEvent) => void) | null = null;
  onerror: ((event: Event) => void) | null = null;
  onmessage: ((event: MessageEvent) => void) | null = null;
  closed = false;
  readonly sentControls: unknown[] = [];
  sentCount = 0;
  private readonly relay: FakeRelay;
  private readonly capability: "editor" | "viewer";

  constructor(relay: FakeRelay, capability: "editor" | "viewer") {
    this.relay = relay;
    this.capability = capability;
  }

  send(data: string | ArrayBufferLike | ArrayBufferView): void {
    assert.equal(
      this.readyState,
      LIVE_SOCKET_OPEN,
      "WebSocket.send() must never be called unless readyState === OPEN",
    );
    this.sentCount += 1;
    if (typeof data === "string") {
      this.sentControls.push(JSON.parse(data));
      return;
    }
    assert.ok(data instanceof Uint8Array);
    const decoder = decoding.createDecoder(data);
    assert.equal(decoding.readVarUint(decoder), 0);
    const encoder = encoding.createEncoder();
    encoding.writeVarUint(encoder, 0);
    const messageType = decoding.peekVarUint(decoder);
    if (messageType === syncProtocol.messageYjsUpdate) {
      decoding.readVarUint(decoder);
      if (this.capability !== "editor") return;
      const update = decoding.readVarUint8Array(decoder);
      Y.applyUpdate(this.relay.doc, update, this);
      for (const other of this.relay.sockets) {
        if (other === this || other.closed) continue;
        const relayed = encoding.createEncoder();
        encoding.writeVarUint(relayed, 0);
        syncProtocol.writeUpdate(relayed, update);
        other.onmessage?.(
          new MessageEvent("message", {
            data: encoding.toUint8Array(relayed).buffer,
          }),
        );
      }
      return;
    }
    syncProtocol.readSyncMessage(decoder, encoder, this.relay.doc, this);
    if (encoding.length(encoder) > 1) {
      const payload = encoding.toUint8Array(encoder).buffer;
      const deliver = () => {
        if (this.closed) return;
        this.onmessage?.(new MessageEvent("message", { data: payload }));
      };
      if (this.relay.asyncReplies) {
        setTimeout(deliver, 0);
      } else {
        deliver();
      }
    }
  }

  disconnect(): void {
    this.closed = true;
    this.readyState = LIVE_SOCKET_CLOSED;
    this.onclose?.(new Event("close") as CloseEvent);
  }

  close(): void {
    this.closed = true;
    this.readyState = LIVE_SOCKET_CLOSED;
  }
}

const flush = () => new Promise((resolve) => setTimeout(resolve, 0));

function readParagraphTexts(fragment: Y.XmlFragment): {
  type: "doc";
  content: Array<{
    type: "paragraph";
    content: Array<{ type: "text"; text: string }>;
  }>;
} {
  const paragraphs: Array<{
    type: "paragraph";
    content: Array<{ type: "text"; text: string }>;
  }> = [];
  for (let i = 0; i < fragment.length; i += 1) {
    const child = fragment.get(i);
    if (child instanceof Y.XmlElement) {
      const text = child.toString().replace(/<[^>]+>/g, "");
      paragraphs.push({
        type: "paragraph",
        content: [{ type: "text", text }],
      });
    }
  }
  return { type: "doc", content: paragraphs };
}

function appendParagraph(client: SharedNoteLiveClient, text: string): void {
  client.doc.transact(() => {
    const paragraph = new Y.XmlElement("paragraph");
    paragraph.insert(0, [new Y.XmlText(text)]);
    client.fragment.insert(client.fragment.length, [paragraph]);
  });
}

function paragraphDoc(texts: readonly string[]) {
  return {
    type: "doc" as const,
    content: texts.map((text) => ({
      type: "paragraph" as const,
      content: [{ type: "text" as const, text }],
    })),
  };
}

function broadcastRelayUpdate(relay: FakeRelay, mutate: () => void): void {
  const onUpdate = (update: Uint8Array) => {
    for (const socket of relay.sockets) {
      if (socket.closed || socket.readyState !== LIVE_SOCKET_OPEN) continue;
      const encoder = encoding.createEncoder();
      encoding.writeVarUint(encoder, 0);
      syncProtocol.writeUpdate(encoder, update);
      socket.onmessage?.(
        new MessageEvent("message", {
          data: encoding.toUint8Array(encoder).buffer,
        }),
      );
    }
  };
  relay.doc.on("update", onUpdate);
  try {
    mutate();
  } finally {
    relay.doc.off("update", onUpdate);
  }
}

function setFragmentParagraphs(
  fragment: Y.XmlFragment,
  texts: readonly string[],
): void {
  if (fragment.length > 0) {
    fragment.delete(0, fragment.length);
  }
  const paragraphs = texts.map((text) => {
    const paragraph = new Y.XmlElement("paragraph");
    paragraph.insert(0, [new Y.XmlText(text)]);
    return paragraph;
  });
  if (paragraphs.length > 0) {
    fragment.insert(0, paragraphs);
  }
}

function fakeSnapshot(revision: number, body: unknown): SharedNoteSnapshot {
  return {
    shareId: "11111111-1111-4111-8111-111111111111",
    schemaVersion: 1,
    contentRevision: revision,
    title: "Shared Note",
    body: body as SharedNoteSnapshot["body"],
    attachments: [],
    publishedAt: "2026-07-21T12:00:00Z",
  };
}

test("builds ws/wss urls from the API base", () => {
  assert.equal(
    buildSharedNoteLiveSocketUrl("http://localhost:3001", "abc", "t k"),
    "ws://localhost:3001/sync/shares/abc/live?ticket=t+k",
  );
  assert.equal(
    buildSharedNoteLiveSocketUrl("https://api.anarlog.so/", "abc", "x"),
    "wss://api.anarlog.so/sync/shares/abc/live?ticket=x",
  );
});

test("parses control and ticket payloads strictly", () => {
  assert.deepEqual(
    parseSharedNoteLiveControlMessage(
      '{"type":"ready","capability":"viewer","contentRevision":3,"seedRequired":false}',
    ),
    {
      type: "ready",
      capability: "viewer",
      contentRevision: 3,
      seedRequired: false,
    },
  );
  assert.deepEqual(parseSharedNoteLiveControlMessage('{"type":"reset"}'), {
    type: "reset",
  });
  assert.equal(parseSharedNoteLiveControlMessage("not json"), null);
  assert.equal(parseSharedNoteLiveControlMessage('{"type":"nope"}'), null);
  assert.throws(() => parseSharedNoteLiveTicket({ ticket: "" }));
  assert.equal(
    parseSharedNoteLiveTicket({
      ticket: "abc",
      capability: "editor",
      contentRevision: 0,
      expiresInSeconds: 60,
    }).capability,
    "editor",
  );
});

test("seeds an empty relay document once and syncs two editors", async () => {
  const relay = new FakeRelay(true);
  const statuses: string[] = [];
  let seeds = 0;
  const a = new SharedNoteLiveClient({
    connect: async () => ({ status: "ready", socket: relay.open() }),
    seed: (fragment) => {
      seeds += 1;
      const paragraph = new Y.XmlElement("paragraph");
      paragraph.insert(0, [new Y.XmlText("seeded")]);
      fragment.insert(0, [paragraph]);
    },
    onStatus: (status) => statuses.push(status.kind),
    onRemoteRevision: (revision) => assert.equal(revision, 7),
  });
  await flush();
  assert.deepEqual(statuses, ["live"]);
  assert.equal(seeds, 1);
  assert.ok(a.isSynced());
  assert.equal(relay.doc.getXmlFragment(NOTE_FRAGMENT_NAME).length, 1);

  const b = new SharedNoteLiveClient({
    connect: async () => ({ status: "ready", socket: relay.open() }),
    seed: () => assert.fail("second peer must not seed"),
  });
  await flush();
  assert.equal(b.fragment.length, 1);
  assert.equal(b.fragment.toString(), a.fragment.toString());

  b.doc.transact(() => {
    const paragraph = new Y.XmlElement("paragraph");
    paragraph.insert(0, [new Y.XmlText("from b")]);
    b.fragment.insert(1, [paragraph]);
  });
  assert.equal(a.fragment.length, 2);
  assert.equal(a.fragment.toString(), b.fragment.toString());

  a.destroy();
  b.destroy();
  assert.equal(a.getStatus().kind, "closed");
});

test("viewer edits are dropped by the relay and forbidden stops retrying", async () => {
  const relay = new FakeRelay(false);
  const viewer = new SharedNoteLiveClient({
    connect: async () => ({ status: "ready", socket: relay.open("viewer") }),
    seed: () => assert.fail("viewers never seed"),
  });
  await flush();
  assert.deepEqual(viewer.getStatus(), { kind: "live", capability: "viewer" });
  viewer.fragment.insert(0, [new Y.XmlElement("paragraph")]);
  assert.equal(relay.doc.getXmlFragment(NOTE_FRAGMENT_NAME).length, 0);
  viewer.destroy();

  let attempts = 0;
  const denied = new SharedNoteLiveClient({
    connect: async () => {
      attempts += 1;
      return { status: "forbidden" };
    },
    seed: () => {},
    setTimeoutFn: ((fn: () => void) => {
      fn();
      return 0;
    }) as unknown as typeof setTimeout,
  });
  await flush();
  assert.equal(denied.getStatus().kind, "forbidden");
  assert.equal(attempts, 1);
  denied.destroy();
});

test("buffers local edits while socket is CONNECTING instead of calling send() before open", async () => {
  const relay = new FakeRelay(false);
  const sockets: FakeSocket[] = [];
  const client = new SharedNoteLiveClient({
    connect: async () => {
      const socket = relay.open("editor", { manualOpen: true });
      sockets.push(socket);
      return { status: "ready", socket };
    },
    seed: () => {},
  });
  await flush();
  const pendingSocket = sockets[0];
  assert.ok(pendingSocket !== undefined);
  assert.equal(client.getStatus().kind, "connecting");
  assert.equal(client.isSynced(), false);
  assert.equal(pendingSocket.readyState, LIVE_SOCKET_CONNECTING);

  // Editing while CONNECTING must not call socket.send(); FakeSocket asserts readyState === OPEN.
  appendParagraph(client, "typed while connecting");
  assert.equal(pendingSocket.sentCount, 0);

  relay.completeOpen(pendingSocket, "editor");
  await flush();
  assert.deepEqual(client.getStatus(), { kind: "live", capability: "editor" });
  assert.ok(client.isSynced());
  assert.equal(
    relay.doc.getXmlFragment(NOTE_FRAGMENT_NAME).toString(),
    "<paragraph>typed while connecting</paragraph>",
  );
  client.destroy();
});

test("reset swaps in a fresh doc, resyncs authoritative state, and re-enables editing", async () => {
  const relay = new FakeRelay(false, { asyncReplies: true });
  relay.doc.transact(() => {
    const paragraph = new Y.XmlElement("paragraph");
    paragraph.insert(0, [new Y.XmlText("winner")]);
    relay.doc.getXmlFragment(NOTE_FRAGMENT_NAME).insert(0, [paragraph]);
  });

  let resets = 0;
  const client = new SharedNoteLiveClient({
    connect: async () => ({ status: "ready", socket: relay.open() }),
    seed: () => {},
    onReset: () => {
      resets += 1;
    },
  });
  await flush();
  await flush();
  assert.ok(client.isSynced());

  const before = client.doc;
  const socket = relay.sockets[0];
  assert.ok(socket !== undefined);
  relay.sendReset(socket);
  assert.equal(resets, 1);
  assert.notEqual(client.doc, before);
  assert.equal(client.isSynced(), false);

  // Server queued SyncStep2 with full authoritative state immediately after "reset",
  // and also replies to the client's follow-up SyncStep1; editing restores without duplicating state.
  await flush();
  assert.equal(client.isSynced(), true);
  assert.equal(client.fragment.toString(), "<paragraph>winner</paragraph>");

  appendParagraph(client, "after reset");
  assert.equal(
    relay.doc.getXmlFragment(NOTE_FRAGMENT_NAME).toString(),
    "<paragraph>winner</paragraph><paragraph>after reset</paragraph>",
  );
  client.destroy();
});

test("serializes concurrent flushes, re-reads current Y.Doc on incorporated conflict retry, and avoids double-publishing", async () => {
  const relay = new FakeRelay(false);
  relay.doc.transact(() => {
    const paragraph = new Y.XmlElement("paragraph");
    paragraph.insert(0, [new Y.XmlText("Peer B edit")]);
    relay.doc.getXmlFragment(NOTE_FRAGMENT_NAME).insert(0, [paragraph]);
  });
  const client = new SharedNoteLiveClient({
    connect: async () => ({ status: "ready", socket: relay.open() }),
    seed: () => {},
  });
  await flush();
  assert.ok(client.isSynced());

  const scheduledTimers: Array<() => void> = [];
  const calls: SharedNoteWebEditInput[] = [];
  const pendingResolvers: Array<(result: SharedNoteWebEditResult) => void> = [];
  let inFlight = 0;
  let maxConcurrent = 0;

  // Durable rev 6 holds Peer B's edit, which is already synced into this live Y.Doc.
  const peerBBody = {
    type: "doc",
    content: [
      {
        type: "paragraph",
        content: [{ type: "text", text: "Peer B edit" }],
      },
    ],
  };

  const flusher = new SharedNoteFlushController({
    client,
    shareId: "11111111-1111-4111-8111-111111111111",
    fallbackTitle: "Shared Note",
    attachmentIds: [],
    initialRevision: 5,
    readBody: readParagraphTexts,
    save: (input) => {
      calls.push(input);
      inFlight += 1;
      maxConcurrent = Math.max(maxConcurrent, inFlight);
      return new Promise<SharedNoteWebEditResult>((resolve) => {
        pendingResolvers.push((result) => {
          inFlight -= 1;
          resolve(result);
        });
      });
    },
    readCurrentSnapshot: async () => fakeSnapshot(6, peerBBody),
    setTimeoutFn: ((fn: () => void) => {
      scheduledTimers.push(fn);
      return scheduledTimers.length;
    }) as unknown as typeof setTimeout,
    clearTimeoutFn: (() => {
      scheduledTimers.length = 0;
    }) as unknown as typeof clearTimeout,
  });

  // 1. Edit D1 -> fire debounce -> R1 enters flight at baseRevision 5.
  appendParagraph(client, "D1");
  const fireDebounce = scheduledTimers.pop();
  assert.ok(fireDebounce !== undefined);
  fireDebounce();
  assert.equal(calls.length, 1);
  assert.equal(calls[0]?.baseRevision, 5);
  assert.deepEqual(calls[0]?.body, {
    type: "doc",
    content: [
      { type: "paragraph", content: [{ type: "text", text: "Peer B edit" }] },
      { type: "paragraph", content: [{ type: "text", text: "D1" }] },
    ],
  });

  // 2. While R1 is in flight, edit D2 arrives -> must queue instead of starting a concurrent flush.
  appendParagraph(client, "D2");
  assert.equal(calls.length, 1);
  assert.equal(flusher.isDirty(), true);

  // 3. R1 hits 409 conflict against Peer B's already-incorporated rev 6. Retry MUST re-read the
  //    CURRENT live Y.Doc body (Peer B + D1 + D2) and mark those queued edits flushed.
  pendingResolvers.shift()!({ status: "conflict" });
  await flush();
  assert.equal(maxConcurrent, 1);
  assert.equal(calls.length, 2);
  assert.equal(calls[1]?.baseRevision, 6);
  assert.deepEqual(calls[1]?.body, {
    type: "doc",
    content: [
      { type: "paragraph", content: [{ type: "text", text: "Peer B edit" }] },
      { type: "paragraph", content: [{ type: "text", text: "D1" }] },
      { type: "paragraph", content: [{ type: "text", text: "D2" }] },
    ],
  });

  // Completing the retry at rev 7 must settle cleanly without double-publishing unchanged content.
  pendingResolvers.shift()!({
    status: "ready",
    snapshot: fakeSnapshot(7, calls[1]?.body),
  });
  await flush();
  assert.equal(maxConcurrent, 1);
  assert.equal(calls.length, 2);
  assert.equal(flusher.isDirty(), false);
  assert.equal(flusher.getRevision(), 7);

  flusher.destroy();
  client.destroy();
});

test("drains queued edits on unmount after in-flight save completes without firing post-unmount listeners", async () => {
  const relay = new FakeRelay(false);
  const client = new SharedNoteLiveClient({
    connect: async () => ({ status: "ready", socket: relay.open() }),
    seed: () => {},
  });
  await flush();
  assert.ok(client.isSynced());

  const scheduledTimers: Array<() => void> = [];
  const calls: SharedNoteWebEditInput[] = [];
  const pendingResolvers: Array<(result: SharedNoteWebEditResult) => void> = [];
  let inFlight = 0;
  let maxConcurrent = 0;

  const flusher = new SharedNoteFlushController({
    client,
    shareId: "11111111-1111-4111-8111-111111111111",
    fallbackTitle: "Shared Note",
    attachmentIds: [],
    initialRevision: 5,
    readBody: readParagraphTexts,
    save: (input) => {
      calls.push(input);
      inFlight += 1;
      maxConcurrent = Math.max(maxConcurrent, inFlight);
      return new Promise<SharedNoteWebEditResult>((resolve) => {
        pendingResolvers.push((result) => {
          inFlight -= 1;
          resolve(result);
        });
      });
    },
    readCurrentSnapshot: async () => null,
    setTimeoutFn: ((fn: () => void) => {
      scheduledTimers.push(fn);
      return scheduledTimers.length;
    }) as unknown as typeof setTimeout,
    clearTimeoutFn: (() => {
      scheduledTimers.length = 0;
    }) as unknown as typeof clearTimeout,
  });

  // 1. First edit enters flight and stays open.
  appendParagraph(client, "D1");
  const fireDebounce = scheduledTimers.pop();
  assert.ok(fireDebounce !== undefined);
  fireDebounce();
  assert.equal(calls.length, 1);

  // 2. Second edit queues while the first save is still in flight.
  appendParagraph(client, "D2");
  assert.equal(calls.length, 1);

  let postUnmountNotifications = 0;
  let unmounted = false;
  flusher.subscribe(() => {
    if (unmounted) postUnmountNotifications += 1;
  });

  // 3. Navigate away: capture queued draft before tearing down the flusher and Y.Doc.
  unmounted = true;
  const drain = flusher.flushAndDestroy();
  client.destroy();
  assert.equal(calls.length, 1);

  // 4. First save resolves at rev 6 -> outliving drain publishes the captured D1 + D2 at rev 6.
  pendingResolvers.shift()!({
    status: "ready",
    snapshot: fakeSnapshot(6, calls[0]?.body),
  });
  await flush();
  assert.equal(maxConcurrent, 1);
  assert.equal(calls.length, 2);
  assert.equal(calls[1]?.baseRevision, 6);
  assert.deepEqual(calls[1]?.body, {
    type: "doc",
    content: [
      { type: "paragraph", content: [{ type: "text", text: "D1" }] },
      { type: "paragraph", content: [{ type: "text", text: "D2" }] },
    ],
  });

  pendingResolvers.shift()!({
    status: "ready",
    snapshot: fakeSnapshot(7, calls[1]?.body),
  });
  await drain;
  assert.equal(postUnmountNotifications, 0);
  assert.equal(flusher.getRevision(), 7);
  assert.equal(flusher.isDirty(), false);
});

test("drains pending edits automatically after a transient socket drop during debounce", async () => {
  const relay = new FakeRelay(false);
  const reconnectTimers: Array<() => void> = [];
  const flushTimers: Array<() => void> = [];

  const client = new SharedNoteLiveClient({
    connect: async () => ({ status: "ready", socket: relay.open() }),
    seed: () => {},
    setTimeoutFn: ((fn: () => void) => {
      reconnectTimers.push(fn);
      return reconnectTimers.length;
    }) as unknown as typeof setTimeout,
    clearTimeoutFn: (() => {
      reconnectTimers.length = 0;
    }) as unknown as typeof clearTimeout,
  });
  await flush();
  assert.ok(client.isSynced());

  const saved: SharedNoteWebEditInput[] = [];
  const flusher = new SharedNoteFlushController({
    client,
    shareId: "11111111-1111-4111-8111-111111111111",
    fallbackTitle: "Shared Note",
    attachmentIds: [],
    initialRevision: 4,
    readBody: readParagraphTexts,
    save: async (input) => {
      saved.push(input);
      return {
        status: "ready",
        snapshot: fakeSnapshot(input.baseRevision + 1, input.body),
      };
    },
    readCurrentSnapshot: async () => null,
    setTimeoutFn: ((fn: () => void) => {
      flushTimers.push(fn);
      return flushTimers.length;
    }) as unknown as typeof setTimeout,
    clearTimeoutFn: (() => {
      flushTimers.length = 0;
    }) as unknown as typeof clearTimeout,
  });

  // 1. Local edit schedules 2s debounce.
  appendParagraph(client, "survives transient drop");
  assert.equal(flusher.isDirty(), true);
  const fireDebounce = flushTimers.pop();
  assert.ok(fireDebounce !== undefined);

  // 2. Socket drops before debounce fires; debounce fires while offline.
  relay.sockets[0]?.disconnect();
  assert.equal(client.getStatus().kind, "offline");
  assert.equal(client.isSynced(), false);
  fireDebounce();
  await flush();
  assert.equal(saved.length, 0);
  assert.equal(flusher.isDirty(), true);

  // 3. Socket reconnects and reaches synced live state: pending edits drain automatically.
  const fireReconnect = reconnectTimers.pop();
  assert.ok(fireReconnect !== undefined);
  fireReconnect();
  await flush();
  await flush();
  assert.ok(client.isSynced());
  assert.equal(saved.length, 1);
  assert.deepEqual(saved[0]?.body, {
    type: "doc",
    content: [
      {
        type: "paragraph",
        content: [{ type: "text", text: "survives transient drop" }],
      },
    ],
  });
  assert.equal(flusher.isDirty(), false);
  assert.equal(flusher.getRevision(), 5);

  flusher.destroy();
  client.destroy();
});

test("does not silently overwrite newer desktop revision after offline edit and reconnect", async () => {
  const relay = new FakeRelay(false);
  relay.doc.transact(() => {
    const paragraph = new Y.XmlElement("paragraph");
    paragraph.insert(0, [new Y.XmlText("Initial rev 5")]);
    relay.doc.getXmlFragment(NOTE_FRAGMENT_NAME).insert(0, [paragraph]);
  });

  const reconnectTimers: Array<() => void> = [];
  const flushTimers: Array<() => void> = [];
  let serverRevision = 5;
  let flusher: SharedNoteFlushController | null = null;

  const client = new SharedNoteLiveClient({
    connect: async () => {
      const observedRevision = serverRevision;
      flusher?.observeRemoteRevision(observedRevision);
      return {
        status: "ready",
        socket: relay.open("editor", { contentRevision: observedRevision }),
      };
    },
    seed: () => {},
    onRemoteRevision: (revision) => flusher?.observeRemoteRevision(revision),
    setTimeoutFn: ((fn: () => void) => {
      reconnectTimers.push(fn);
      return reconnectTimers.length;
    }) as unknown as typeof setTimeout,
    clearTimeoutFn: (() => {
      reconnectTimers.length = 0;
    }) as unknown as typeof clearTimeout,
  });

  const desktopRev6Body = {
    type: "doc",
    content: [
      {
        type: "paragraph",
        content: [{ type: "text", text: "Published from desktop at rev 6" }],
      },
    ],
  };
  let durableSnapshot = fakeSnapshot(5, {
    type: "doc",
    content: [
      { type: "paragraph", content: [{ type: "text", text: "Initial rev 5" }] },
    ],
  });

  const attempts: SharedNoteWebEditInput[] = [];
  flusher = new SharedNoteFlushController({
    client,
    shareId: "11111111-1111-4111-8111-111111111111",
    fallbackTitle: "Shared Note",
    attachmentIds: [],
    initialRevision: 5,
    readBody: readParagraphTexts,
    save: async (input) => {
      attempts.push(input);
      if (input.baseRevision !== durableSnapshot.contentRevision) {
        return { status: "conflict" };
      }
      durableSnapshot = fakeSnapshot(input.baseRevision + 1, input.body);
      return { status: "ready", snapshot: durableSnapshot };
    },
    readCurrentSnapshot: async () => durableSnapshot,
    setTimeoutFn: ((fn: () => void) => {
      flushTimers.push(fn);
      return flushTimers.length;
    }) as unknown as typeof setTimeout,
    clearTimeoutFn: (() => {
      flushTimers.length = 0;
    }) as unknown as typeof clearTimeout,
  });

  await flush();
  assert.ok(client.isSynced());

  // 1. Collaborator drops offline and makes a local edit based on rev 5.
  relay.sockets[0]?.disconnect();
  assert.equal(client.getStatus().kind, "offline");
  appendParagraph(client, "Offline web edit");
  const fireDebounce = flushTimers.pop();
  assert.ok(fireDebounce !== undefined);
  fireDebounce();
  await flush();
  assert.equal(attempts.length, 0);

  // 2. Owner publishes rev 6 from desktop (out-of-band from the live Y.Doc).
  serverRevision = 6;
  durableSnapshot = fakeSnapshot(6, desktopRev6Body);

  // 3. Collaborator reconnects; ticket and ready control frames report rev 6.
  //    The flush MUST keep draftBaseRevision = 5 so CAS rejects with conflict instead of
  //    adopting rev 6 and overwriting the desktop publish.
  const fireReconnect = reconnectTimers.pop();
  assert.ok(fireReconnect !== undefined);
  fireReconnect();
  await flush();
  await flush();

  assert.ok(client.isSynced());
  assert.equal(attempts.length, 1);
  assert.equal(attempts[0]?.baseRevision, 5);
  assert.equal(durableSnapshot.contentRevision, 6);
  assert.deepEqual(durableSnapshot.body, desktopRev6Body);
  assert.equal(flusher.hasConflict(), true);
  assert.equal(flusher.isDirty(), true);
  assert.equal(flusher.getRevision(), 5);
  assert.equal(flusher.getObservedRemoteRevision(), 6);
  assert.equal(flushTimers.length, 0);

  flusher.destroy();
  client.destroy();
});

test("sends seedSkipped when seedRequired produces no updates", async () => {
  const emptyRelay = new FakeRelay(true);
  const emptyClient = new SharedNoteLiveClient({
    connect: async () => ({ status: "ready", socket: emptyRelay.open() }),
    seed: () => {},
  });
  await flush();
  assert.deepEqual(emptyRelay.sockets[0]?.sentControls, [
    { type: "seedSkipped" },
  ]);
  emptyClient.destroy();

  const seededRelay = new FakeRelay(true);
  const seededClient = new SharedNoteLiveClient({
    connect: async () => ({ status: "ready", socket: seededRelay.open() }),
    seed: (fragment) => {
      const paragraph = new Y.XmlElement("paragraph");
      paragraph.insert(0, [new Y.XmlText("body")]);
      fragment.insert(0, [paragraph]);
    },
  });
  await flush();
  assert.deepEqual(seededRelay.sockets[0]?.sentControls, []);
  seededClient.destroy();
});

test("keeps live saves blocked across conflict reload when nonempty relay still serves stale document", async () => {
  const relay = new FakeRelay(true);
  const rev5Body = paragraphDoc(["Agenda"]);
  const rev5Snapshot = fakeSnapshot(5, rev5Body);
  const rev6Body = paragraphDoc(["Agenda", "Budget approved"]);
  let durableSnapshot = rev5Snapshot;

  const attempts: SharedNoteWebEditInput[] = [];
  const timers1: Array<() => void> = [];
  const client1 = new SharedNoteLiveClient({
    connect: async () => ({
      status: "ready",
      socket: relay.open("editor", {
        contentRevision: durableSnapshot.contentRevision,
      }),
    }),
    seed: (fragment) => {
      setFragmentParagraphs(fragment, ["Agenda"]);
      recordLiveDocRevision(fragment.doc, rev5Snapshot);
    },
  });
  const flusher1 = new SharedNoteFlushController({
    client: client1,
    shareId: rev5Snapshot.shareId,
    fallbackTitle: rev5Snapshot.title,
    attachmentIds: [],
    initialRevision: rev5Snapshot.contentRevision,
    initialSnapshot: rev5Snapshot,
    readBody: readParagraphTexts,
    save: async (input) => {
      attempts.push(input);
      if (input.baseRevision !== durableSnapshot.contentRevision) {
        return { status: "conflict" };
      }
      durableSnapshot = fakeSnapshot(input.baseRevision + 1, input.body);
      return { status: "ready", snapshot: durableSnapshot };
    },
    readCurrentSnapshot: async () => durableSnapshot,
    setTimeoutFn: ((fn: () => void) => {
      timers1.push(fn);
      return timers1.length;
    }) as unknown as typeof setTimeout,
    clearTimeoutFn: (() => {
      timers1.length = 0;
    }) as unknown as typeof clearTimeout,
  });

  await flush();
  assert.ok(client1.isSynced());
  assert.equal(flusher1.isLiveDocReconciled(), true);
  assert.equal(flusher1.getRevision(), 5);

  // Owner publishes rev 6 from desktop without replacing the nonempty relay Y.Doc.
  durableSnapshot = fakeSnapshot(6, rev6Body);

  // Browser 1 edits, hits conflict, and reloads.
  appendParagraph(client1, "Draft before reload");
  timers1.pop()!();
  await flush();
  assert.equal(attempts.length, 1);
  assert.equal(attempts[0]?.baseRevision, 5);
  assert.equal(flusher1.hasConflict(), true);
  flusher1.destroy();
  client1.destroy();

  // Browser 2 reloads with the loader's rev 6 snapshot, while the relay still serves the stale doc.
  const rev6Snapshot = durableSnapshot;
  const timers2: Array<() => void> = [];
  const client2 = new SharedNoteLiveClient({
    connect: async () => ({
      status: "ready",
      socket: relay.open("editor", { contentRevision: 6 }),
    }),
    seed: () =>
      assert.fail("nonempty relay must not ask reloaded peer to seed"),
  });
  const flusher2 = new SharedNoteFlushController({
    client: client2,
    shareId: rev6Snapshot.shareId,
    fallbackTitle: rev6Snapshot.title,
    attachmentIds: [],
    initialRevision: rev6Snapshot.contentRevision,
    initialSnapshot: rev6Snapshot,
    readBody: readParagraphTexts,
    save: async (input) => {
      attempts.push(input);
      if (input.baseRevision !== durableSnapshot.contentRevision) {
        return { status: "conflict" };
      }
      durableSnapshot = fakeSnapshot(input.baseRevision + 1, input.body);
      return { status: "ready", snapshot: durableSnapshot };
    },
    readCurrentSnapshot: async () => durableSnapshot,
    setTimeoutFn: ((fn: () => void) => {
      timers2.push(fn);
      return timers2.length;
    }) as unknown as typeof setTimeout,
    clearTimeoutFn: (() => {
      timers2.length = 0;
    }) as unknown as typeof clearTimeout,
  });

  await flush();
  assert.ok(client2.isSynced());
  assert.equal(flusher2.isLiveDocReconciled(), false);
  assert.equal(flusher2.hasConflict(), true);
  assert.equal(flusher2.getRevision(), 5);

  // Subsequent edits while the relay is still stale MUST NOT save against rev 6.
  appendParagraph(client2, "Next steps");
  assert.equal(timers2.length, 0);
  flusher2.flushNow();
  await flush();
  assert.equal(attempts.length, 1);
  assert.equal(durableSnapshot.contentRevision, 6);
  assert.deepEqual(durableSnapshot.body, rev6Body);

  // Once the collaborative document reconciles with rev 6, editing and saving resume safely.
  broadcastRelayUpdate(relay, () => {
    relay.doc.transact(() => {
      setFragmentParagraphs(relay.doc.getXmlFragment(NOTE_FRAGMENT_NAME), [
        "Agenda",
        "Budget approved",
      ]);
    });
  });
  await flush();
  assert.equal(flusher2.isLiveDocReconciled(), true);
  assert.equal(flusher2.hasConflict(), false);
  assert.equal(flusher2.getRevision(), 6);
  assert.equal(flusher2.isDirty(), false);

  appendParagraph(client2, "Next steps");
  timers2.pop()!();
  await flush();
  assert.equal(attempts.length, 2);
  assert.equal(attempts[1]?.baseRevision, 6);
  assert.deepEqual(
    durableSnapshot.body,
    paragraphDoc(["Agenda", "Budget approved", "Next steps"]),
  );
  assert.equal(durableSnapshot.contentRevision, 7);

  await flusher2.flushAndDestroy();
  client2.destroy();
});

test("rejects superseded historical body match on conflict while allowing edits on a live-restored snapshot", async () => {
  const bodyA = paragraphDoc(["Body A"]);
  const bodyB = paragraphDoc(["Body B"]);

  // Part 1: Saw A at rev 5, received peer B, desktop restored A at rev 6 out-of-band,
  // then user adds C -> B+C MUST NOT adopt rev 6 and overwrite the desktop restore.
  const relay1 = new FakeRelay(false);
  relay1.doc.transact(() => {
    setFragmentParagraphs(relay1.doc.getXmlFragment(NOTE_FRAGMENT_NAME), [
      "Body A",
    ]);
  });
  const client1 = new SharedNoteLiveClient({
    connect: async () => ({
      status: "ready",
      socket: relay1.open("editor", { contentRevision: 5 }),
    }),
    seed: () => {},
  });
  await flush();

  let durable1 = fakeSnapshot(5, bodyA);
  const attempts1: SharedNoteWebEditInput[] = [];
  const timers1: Array<() => void> = [];
  const flusher1 = new SharedNoteFlushController({
    client: client1,
    shareId: durable1.shareId,
    fallbackTitle: durable1.title,
    attachmentIds: [],
    initialRevision: 5,
    initialSnapshot: durable1,
    readBody: readParagraphTexts,
    save: async (input) => {
      attempts1.push(input);
      if (input.baseRevision !== durable1.contentRevision) {
        return { status: "conflict" };
      }
      durable1 = fakeSnapshot(input.baseRevision + 1, input.body);
      return { status: "ready", snapshot: durable1 };
    },
    readCurrentSnapshot: async () => durable1,
    setTimeoutFn: ((fn: () => void) => {
      timers1.push(fn);
      return timers1.length;
    }) as unknown as typeof setTimeout,
    clearTimeoutFn: (() => {
      timers1.length = 0;
    }) as unknown as typeof clearTimeout,
  });

  // Peer replaces A with B in the live document.
  broadcastRelayUpdate(relay1, () => {
    relay1.doc.transact(() => {
      setFragmentParagraphs(relay1.doc.getXmlFragment(NOTE_FRAGMENT_NAME), [
        "Body B",
      ]);
    });
  });

  // Owner restores A at rev 6 on desktop without updating the live document.
  durable1 = fakeSnapshot(6, bodyA);

  // User adds C on top of B -> save at rev 5 conflicts and MUST stay blocked.
  appendParagraph(client1, "Edit C");
  timers1.pop()!();
  await flush();
  assert.equal(attempts1.length, 1);
  assert.equal(attempts1[0]?.baseRevision, 5);
  assert.equal(flusher1.hasConflict(), true);
  assert.equal(flusher1.getRevision(), 5);
  assert.equal(durable1.contentRevision, 6);
  assert.deepEqual(durable1.body, bodyA);
  flusher1.destroy();
  client1.destroy();

  // Part 2: Once the restore of A actually reaches the live document and the user
  // adds C on top of it, retrying on conflict MUST adopt rev 6 and save A+C.
  const relay2 = new FakeRelay(false);
  relay2.doc.transact(() => {
    setFragmentParagraphs(relay2.doc.getXmlFragment(NOTE_FRAGMENT_NAME), [
      "Body A",
    ]);
  });
  const client2 = new SharedNoteLiveClient({
    connect: async () => ({
      status: "ready",
      socket: relay2.open("editor", { contentRevision: 5 }),
    }),
    seed: () => {},
  });
  await flush();

  let durable2 = fakeSnapshot(5, bodyA);
  const attempts2: SharedNoteWebEditInput[] = [];
  const timers2: Array<() => void> = [];
  const flusher2 = new SharedNoteFlushController({
    client: client2,
    shareId: durable2.shareId,
    fallbackTitle: durable2.title,
    attachmentIds: [],
    initialRevision: 5,
    initialSnapshot: durable2,
    readBody: readParagraphTexts,
    save: async (input) => {
      attempts2.push(input);
      if (input.baseRevision !== durable2.contentRevision) {
        return { status: "conflict" };
      }
      durable2 = fakeSnapshot(input.baseRevision + 1, input.body);
      return { status: "ready", snapshot: durable2 };
    },
    readCurrentSnapshot: async () => durable2,
    setTimeoutFn: ((fn: () => void) => {
      timers2.push(fn);
      return timers2.length;
    }) as unknown as typeof setTimeout,
    clearTimeoutFn: (() => {
      timers2.length = 0;
    }) as unknown as typeof clearTimeout,
  });

  // Peer changes live doc to B, then restore of A (rev 6) reaches the live document.
  broadcastRelayUpdate(relay2, () => {
    relay2.doc.transact(() => {
      setFragmentParagraphs(relay2.doc.getXmlFragment(NOTE_FRAGMENT_NAME), [
        "Body B",
      ]);
    });
  });
  assert.deepEqual(readParagraphTexts(client2.fragment), bodyB);

  durable2 = fakeSnapshot(6, bodyA);
  broadcastRelayUpdate(relay2, () => {
    relay2.doc.transact(() => {
      setFragmentParagraphs(relay2.doc.getXmlFragment(NOTE_FRAGMENT_NAME), [
        "Body A",
      ]);
    });
  });

  appendParagraph(client2, "Edit C");
  timers2.pop()!();
  await flush();
  assert.equal(attempts2.length, 2);
  assert.equal(attempts2[0]?.baseRevision, 5);
  assert.equal(attempts2[1]?.baseRevision, 6);
  assert.equal(flusher2.hasConflict(), false);
  assert.equal(flusher2.getRevision(), 7);
  assert.deepEqual(durable2.body, paragraphDoc(["Body A", "Edit C"]));

  flusher2.destroy();
  client2.destroy();
});

test("ignores save results from a document replaced by reset before advancing the CAS base", async () => {
  const relay = new FakeRelay(false, { asyncReplies: true });
  let flusher: SharedNoteFlushController | null = null;
  const client = new SharedNoteLiveClient({
    connect: async () => ({
      status: "ready",
      socket: relay.open("editor", { contentRevision: 5 }),
    }),
    seed: () => {},
    onReset: () => flusher?.handleReset(),
  });

  const timers: Array<() => void> = [];
  const calls: SharedNoteWebEditInput[] = [];
  const pendingResolvers: Array<(result: SharedNoteWebEditResult) => void> = [];
  let durableSnapshot = fakeSnapshot(5, paragraphDoc([]));

  flusher = new SharedNoteFlushController({
    client,
    shareId: durableSnapshot.shareId,
    fallbackTitle: durableSnapshot.title,
    attachmentIds: [],
    initialRevision: 5,
    readBody: readParagraphTexts,
    save: (input) => {
      calls.push(input);
      return new Promise<SharedNoteWebEditResult>((resolve) => {
        pendingResolvers.push(resolve);
      });
    },
    readCurrentSnapshot: async () => durableSnapshot,
    setTimeoutFn: ((fn: () => void) => {
      timers.push(fn);
      return timers.length;
    }) as unknown as typeof setTimeout,
    clearTimeoutFn: (() => {
      timers.length = 0;
    }) as unknown as typeof clearTimeout,
  });

  await flush();
  await flush();
  assert.ok(client.isSynced());

  // 1. Start a save on the pre-reset document at baseRevision 5.
  appendParagraph(client, "Stale seed draft");
  timers.pop()!();
  assert.equal(calls.length, 1);
  assert.equal(calls[0]?.baseRevision, 5);

  // 2. Relay rejects the seed, populates winning content, and sends reset (swapping client.doc).
  relay.doc.transact(() => {
    setFragmentParagraphs(relay.doc.getXmlFragment(NOTE_FRAGMENT_NAME), [
      "Winning peer doc",
    ]);
  });
  relay.sendReset(relay.sockets[0]!);
  assert.equal(client.isSynced(), false);

  // 3. The pre-reset save resolves with rev 6 AFTER reset replaced the doc.
  //    It must be ignored so the replacement doc does not inherit rev 6 as its CAS base.
  durableSnapshot = fakeSnapshot(6, calls[0]?.body);
  pendingResolvers.shift()!({
    status: "ready",
    snapshot: durableSnapshot,
  });
  await flush();
  assert.ok(client.isSynced());
  assert.equal(flusher.getRevision(), 5);
  assert.equal(flusher.getObservedRemoteRevision(), 5);

  // 4. Editing the replacement doc must send baseRevision 5 (not 6) and block on conflict
  //    instead of overwriting rev 6.
  appendParagraph(client, "Edit on replacement");
  timers.pop()!();
  assert.equal(calls.length, 2);
  assert.equal(calls[1]?.baseRevision, 5);
  pendingResolvers.shift()!({ status: "conflict" });
  await flush();
  assert.equal(calls.length, 2);
  assert.equal(flusher.hasConflict(), true);
  assert.equal(flusher.getRevision(), 5);

  flusher.destroy();
  client.destroy();
});

test("retains captured final draft and retries transient save errors during flushAndDestroy", async () => {
  const relay = new FakeRelay(false);
  const client = new SharedNoteLiveClient({
    connect: async () => ({
      status: "ready",
      socket: relay.open("editor", { contentRevision: 5 }),
    }),
    seed: () => {},
  });
  await flush();

  const timers: Array<() => void> = [];
  const calls: SharedNoteWebEditInput[] = [];
  const pendingResolvers: Array<(result: SharedNoteWebEditResult) => void> = [];

  const flusher = new SharedNoteFlushController({
    client,
    shareId: "11111111-1111-4111-8111-111111111111",
    fallbackTitle: "Shared Note",
    attachmentIds: [],
    initialRevision: 5,
    maxAutoRetries: 2,
    readBody: readParagraphTexts,
    save: (input) => {
      calls.push(input);
      return new Promise<SharedNoteWebEditResult>((resolve) => {
        pendingResolvers.push(resolve);
      });
    },
    readCurrentSnapshot: async () => null,
    setTimeoutFn: ((fn: () => void) => {
      timers.push(fn);
      return timers.length;
    }) as unknown as typeof setTimeout,
    clearTimeoutFn: (() => {
      timers.length = 0;
    }) as unknown as typeof clearTimeout,
  });

  // 1. D1 enters flight; D2 arrives before navigating away.
  appendParagraph(client, "D1");
  timers.pop()!();
  assert.equal(calls.length, 1);
  appendParagraph(client, "D2");

  const drain = flusher.flushAndDestroy();
  client.destroy();

  // 2. D1 fails transiently after teardown -> captured D1+D2 must still be submitted at rev 5.
  pendingResolvers.shift()!({ status: "error" });
  await flush();
  assert.equal(calls.length, 2);
  assert.equal(calls[1]?.baseRevision, 5);
  assert.deepEqual(calls[1]?.body, paragraphDoc(["D1", "D2"]));

  // 3. First retry also fails transiently -> bounded retry resubmits D1+D2 and succeeds.
  pendingResolvers.shift()!({ status: "error" });
  await flush();
  assert.equal(calls.length, 3);
  assert.equal(calls[2]?.baseRevision, 5);
  assert.deepEqual(calls[2]?.body, paragraphDoc(["D1", "D2"]));

  pendingResolvers.shift()!({
    status: "ready",
    snapshot: fakeSnapshot(6, calls[2]?.body),
  });
  await drain;
  assert.equal(flusher.getRevision(), 6);
  assert.equal(flusher.isDirty(), false);
});

test("clears offline conflict block and flushes once reconnect incorporates the conflicting revision", async () => {
  const relay = new FakeRelay(false);
  const rev5Body = paragraphDoc(["Initial"]);
  relay.doc.transact(() => {
    setFragmentParagraphs(relay.doc.getXmlFragment(NOTE_FRAGMENT_NAME), [
      "Initial",
    ]);
  });

  const reconnectTimers: Array<() => void> = [];
  const flushTimers: Array<() => void> = [];
  let durableSnapshot = fakeSnapshot(5, rev5Body);
  const attempts: SharedNoteWebEditInput[] = [];
  const pendingResolvers: Array<(result: SharedNoteWebEditResult) => void> = [];

  const client = new SharedNoteLiveClient({
    connect: async () => ({
      status: "ready",
      socket: relay.open("editor", {
        contentRevision: durableSnapshot.contentRevision,
      }),
    }),
    seed: () => {},
    setTimeoutFn: ((fn: () => void) => {
      reconnectTimers.push(fn);
      return reconnectTimers.length;
    }) as unknown as typeof setTimeout,
    clearTimeoutFn: (() => {
      reconnectTimers.length = 0;
    }) as unknown as typeof clearTimeout,
  });

  const flusher = new SharedNoteFlushController({
    client,
    shareId: durableSnapshot.shareId,
    fallbackTitle: durableSnapshot.title,
    attachmentIds: [],
    initialRevision: 5,
    initialSnapshot: durableSnapshot,
    readBody: readParagraphTexts,
    save: (input) => {
      attempts.push(input);
      if (pendingResolvers.length === 0 && attempts.length === 1) {
        return new Promise<SharedNoteWebEditResult>((resolve) => {
          pendingResolvers.push(resolve);
        });
      }
      if (input.baseRevision !== durableSnapshot.contentRevision) {
        return Promise.resolve({ status: "conflict" });
      }
      durableSnapshot = fakeSnapshot(input.baseRevision + 1, input.body);
      return Promise.resolve({ status: "ready", snapshot: durableSnapshot });
    },
    readCurrentSnapshot: async () => durableSnapshot,
    setTimeoutFn: ((fn: () => void) => {
      flushTimers.push(fn);
      return flushTimers.length;
    }) as unknown as typeof setTimeout,
    clearTimeoutFn: (() => {
      flushTimers.length = 0;
    }) as unknown as typeof clearTimeout,
  });

  await flush();
  assert.ok(client.isSynced());

  // 1. Local edit enters flight at baseRevision 5.
  appendParagraph(client, "Local edit");
  flushTimers.pop()!();
  assert.equal(attempts.length, 1);

  // 2. Socket drops offline; meanwhile Peer B publishes rev 6 into the relay doc.
  relay.sockets[0]?.disconnect();
  assert.equal(client.getStatus().kind, "offline");
  const rev6Body = paragraphDoc(["Initial", "Peer B edit"]);
  durableSnapshot = fakeSnapshot(6, rev6Body);
  relay.doc.transact(() => {
    const paragraph = new Y.XmlElement("paragraph");
    paragraph.insert(0, [new Y.XmlText("Peer B edit")]);
    relay.doc
      .getXmlFragment(NOTE_FRAGMENT_NAME)
      .insert(relay.doc.getXmlFragment(NOTE_FRAGMENT_NAME).length, [paragraph]);
  });
  recordLiveDocRevision(relay.doc, durableSnapshot);

  // 3. In-flight save conflicts while offline -> lookup cannot adopt offline, setting conflict block.
  pendingResolvers.shift()!({ status: "conflict" });
  await flush();
  assert.equal(flusher.hasConflict(), true);
  assert.equal(flusher.isDirty(), true);
  assert.equal(flusher.getRevision(), 5);
  flusher.flushNow();
  await flush();
  assert.equal(attempts.length, 1);

  // 4. Reconnect syncs rev 6 without a server reset -> conflict block clears and merged draft flushes.
  reconnectTimers.pop()!();
  await flush();
  await flush();
  assert.ok(client.isSynced());
  assert.equal(flusher.hasConflict(), false);
  assert.equal(flusher.isDirty(), false);
  assert.equal(flusher.getRevision(), 7);
  assert.equal(attempts.length, 2);
  assert.equal(attempts[1]?.baseRevision, 6);
  const savedTexts = (
    durableSnapshot.body.content as Array<{
      content: Array<{ text: string }>;
    }>
  ).map((node) => node.content[0]?.text);
  assert.ok(savedTexts.includes("Initial"));
  assert.ok(savedTexts.includes("Peer B edit"));
  assert.ok(savedTexts.includes("Local edit"));

  flusher.destroy();
  client.destroy();
});

function readRichBlocks(fragment: Y.XmlFragment): {
  type: "doc";
  content: Array<{
    type: "heading" | "paragraph";
    attrs?: { level: number };
    content: Array<{ type: "text"; text: string }>;
  }>;
} {
  const blocks: Array<{
    type: "heading" | "paragraph";
    attrs?: { level: number };
    content: Array<{ type: "text"; text: string }>;
  }> = [];
  for (let i = 0; i < fragment.length; i += 1) {
    const child = fragment.get(i);
    if (child instanceof Y.XmlElement) {
      const text = child.toString().replace(/<[^>]+>/g, "");
      if (child.nodeName === "heading") {
        const level = Number(child.getAttribute("level") ?? 2);
        blocks.push({
          type: "heading",
          attrs: { level },
          content: [{ type: "text", text }],
        });
      } else {
        blocks.push({
          type: "paragraph",
          content: [{ type: "text", text }],
        });
      }
    }
  }
  return { type: "doc", content: blocks };
}

function setFragmentBlocks(
  fragment: Y.XmlFragment,
  blocks: ReadonlyArray<
    | { type: "heading"; level?: number; text: string }
    | { type: "paragraph"; text: string }
  >,
): void {
  if (fragment.length > 0) {
    fragment.delete(0, fragment.length);
  }
  const elements = blocks.map((block) => {
    const element = new Y.XmlElement(block.type);
    if (block.type === "heading") {
      element.setAttribute("level", String(block.level ?? 2));
    }
    element.insert(0, [new Y.XmlText(block.text)]);
    return element;
  });
  if (elements.length > 0) {
    fragment.insert(0, elements);
  }
}

test("reconciles unstamped live docs with leading section headings while blocking stale bodies", async () => {
  const cases = [
    {
      name: "distinct leading section heading",
      title: "Weekly planning",
      storedBody: {
        type: "doc",
        content: [
          {
            type: "heading",
            attrs: { level: 2 },
            content: [{ type: "text", text: "Decisions" }],
          },
          {
            type: "paragraph",
            content: [{ type: "text", text: "Ship it" }],
          },
        ],
      },
      liveBlocks: [
        { type: "heading" as const, level: 2, text: "Decisions" },
        { type: "paragraph" as const, text: "Ship it" },
      ],
      expectReconciled: true,
    },
    {
      name: "duplicate title heading followed by section heading",
      title: "Meeting",
      storedBody: {
        type: "doc",
        content: [
          {
            type: "heading",
            attrs: { level: 1 },
            content: [{ type: "text", text: "Meeting" }],
          },
          {
            type: "heading",
            attrs: { level: 2 },
            content: [{ type: "text", text: "Agenda" }],
          },
          {
            type: "paragraph",
            content: [{ type: "text", text: "Items" }],
          },
        ],
      },
      liveBlocks: [
        { type: "heading" as const, level: 2, text: "Agenda" },
        { type: "paragraph" as const, text: "Items" },
      ],
      expectReconciled: true,
    },
    {
      name: "genuinely stale body under leading section heading stays blocked",
      title: "Weekly planning",
      storedBody: {
        type: "doc",
        content: [
          {
            type: "heading",
            attrs: { level: 2 },
            content: [{ type: "text", text: "Decisions" }],
          },
          {
            type: "paragraph",
            content: [{ type: "text", text: "Updated on desktop" }],
          },
        ],
      },
      liveBlocks: [
        { type: "heading" as const, level: 2, text: "Decisions" },
        { type: "paragraph" as const, text: "Stale relay copy" },
      ],
      expectReconciled: false,
    },
  ];

  for (const entry of cases) {
    const relay = new FakeRelay(false);
    relay.doc.transact(() => {
      setFragmentBlocks(
        relay.doc.getXmlFragment(NOTE_FRAGMENT_NAME),
        entry.liveBlocks,
      );
    });

    const client = new SharedNoteLiveClient({
      connect: async () => ({
        status: "ready",
        socket: relay.open("editor", { contentRevision: 5 }),
      }),
      seed: () => {},
    });

    let durableSnapshot: SharedNoteSnapshot = {
      ...fakeSnapshot(5, entry.storedBody),
      title: entry.title,
    };
    const timers: Array<() => void> = [];
    const attempts: SharedNoteWebEditInput[] = [];
    const flusher = new SharedNoteFlushController({
      client,
      shareId: durableSnapshot.shareId,
      fallbackTitle: durableSnapshot.title,
      attachmentIds: [],
      initialRevision: 5,
      initialSnapshot: durableSnapshot,
      readBody: readRichBlocks,
      save: async (input) => {
        attempts.push(input);
        durableSnapshot = {
          ...fakeSnapshot(input.baseRevision + 1, input.body),
          title: input.title,
        };
        return { status: "ready", snapshot: durableSnapshot };
      },
      readCurrentSnapshot: async () => durableSnapshot,
      setTimeoutFn: ((fn: () => void) => {
        timers.push(fn);
        return timers.length;
      }) as unknown as typeof setTimeout,
      clearTimeoutFn: (() => {
        timers.length = 0;
      }) as unknown as typeof clearTimeout,
    });

    await flush();
    assert.ok(client.isSynced(), entry.name);
    assert.equal(
      flusher.isLiveDocReconciled(),
      entry.expectReconciled,
      entry.name,
    );
    assert.equal(flusher.hasConflict(), !entry.expectReconciled, entry.name);
    assert.equal(
      flusher.getRevision(),
      entry.expectReconciled ? 5 : null,
      entry.name,
    );

    appendParagraph(client, "Follow-up");
    if (entry.expectReconciled) {
      assert.equal(timers.length, 1, entry.name);
      timers.pop()!();
      await flush();
      assert.equal(attempts.length, 1, entry.name);
      assert.equal(attempts[0]?.baseRevision, 5, entry.name);
      assert.equal(attempts[0]?.title, entry.title, entry.name);
      assert.equal(durableSnapshot.title, entry.title, entry.name);
      assert.equal(flusher.getRevision(), 6, entry.name);
      assert.equal(
        durableSnapshot.body.content?.[0]?.type,
        "heading",
        entry.name,
      );
      assert.equal(
        durableSnapshot.body.content?.[0]?.content?.[0]?.text,
        entry.liveBlocks[0]?.text,
        entry.name,
      );

      // Navigating away with another body edit below the section heading must also preserve the title.
      appendParagraph(client, "Closing notes");
      assert.equal(timers.length, 1, entry.name);
      const drain = flusher.flushAndDestroy();
      client.destroy();
      await drain;
      assert.equal(attempts.length, 2, entry.name);
      assert.equal(attempts[1]?.baseRevision, 6, entry.name);
      assert.equal(attempts[1]?.title, entry.title, entry.name);
      assert.equal(durableSnapshot.contentRevision, 7, entry.name);
      assert.equal(durableSnapshot.title, entry.title, entry.name);
      assert.equal(flusher.getRevision(), 7, entry.name);
      assert.equal(flusher.isDirty(), false, entry.name);
      const savedBlocks = (
        durableSnapshot.body.content as Array<{
          type: string;
          content: Array<{ text: string }>;
        }>
      ).map((node) => `${node.type}:${node.content[0]?.text}`);
      assert.deepEqual(
        savedBlocks,
        [
          `heading:${entry.liveBlocks[0]?.text}`,
          `paragraph:${entry.liveBlocks[1]?.text}`,
          "paragraph:Follow-up",
          "paragraph:Closing notes",
        ],
        entry.name,
      );
    } else {
      assert.equal(timers.length, 0, entry.name);
      flusher.flushNow();
      await flush();
      assert.equal(attempts.length, 0, entry.name);
      assert.equal(durableSnapshot.contentRevision, 5, entry.name);
      assert.equal(durableSnapshot.title, entry.title, entry.name);
    }

    flusher.destroy();
    client.destroy();
  }
});

test("reconciles blocked joining tab once another tab publishes and stamps the live body as a newer revision", async () => {
  const relay = new FakeRelay(false);
  const rev5Body = paragraphDoc(["Initial"]);
  const livePeerBody = paragraphDoc(["Initial", "Unsaved peer edit"]);
  // Unstamped legacy relay already holds Tab B's unsaved edit.
  relay.doc.transact(() => {
    setFragmentParagraphs(relay.doc.getXmlFragment(NOTE_FRAGMENT_NAME), [
      "Initial",
      "Unsaved peer edit",
    ]);
  });

  let durableSnapshot = fakeSnapshot(5, rev5Body);
  const tabASaves: SharedNoteWebEditInput[] = [];
  const tabATimers: Array<() => void> = [];

  const clientA = new SharedNoteLiveClient({
    connect: async () => ({
      status: "ready",
      socket: relay.open("editor", {
        contentRevision: durableSnapshot.contentRevision,
      }),
    }),
    seed: () => {},
  });
  const flusherA = new SharedNoteFlushController({
    client: clientA,
    shareId: durableSnapshot.shareId,
    fallbackTitle: durableSnapshot.title,
    attachmentIds: [],
    initialRevision: 5,
    initialSnapshot: durableSnapshot,
    readBody: readParagraphTexts,
    save: async (input) => {
      tabASaves.push(input);
      if (input.baseRevision !== durableSnapshot.contentRevision) {
        return { status: "conflict" };
      }
      durableSnapshot = fakeSnapshot(input.baseRevision + 1, input.body);
      return { status: "ready", snapshot: durableSnapshot };
    },
    readCurrentSnapshot: async () => durableSnapshot,
    setTimeoutFn: ((fn: () => void) => {
      tabATimers.push(fn);
      return tabATimers.length;
    }) as unknown as typeof setTimeout,
    clearTimeoutFn: (() => {
      tabATimers.length = 0;
    }) as unknown as typeof clearTimeout,
  });

  await flush();
  assert.ok(clientA.isSynced());
  assert.equal(flusherA.isLiveDocReconciled(), false);
  assert.equal(flusherA.hasConflict(), true);
  assert.equal(flusherA.getRevision(), null);

  // Tab B publishes the live body as rev 6 and stamps rev 6 into the live Y.Doc.
  const clientB = new SharedNoteLiveClient({
    connect: async () => ({
      status: "ready",
      socket: relay.open("editor", { contentRevision: 5 }),
    }),
    seed: () => {},
  });
  await flush();
  assert.ok(clientB.isSynced());
  durableSnapshot = fakeSnapshot(6, livePeerBody);
  recordLiveDocRevision(clientB.doc, durableSnapshot);

  await flush();
  assert.equal(flusherA.isLiveDocReconciled(), true);
  assert.equal(flusherA.hasConflict(), false);
  assert.equal(flusherA.getRevision(), 6);

  // Tab A can now edit and save against rev 6 without reloading.
  appendParagraph(clientA, "Tab A follow-up");
  assert.equal(tabATimers.length, 1);
  tabATimers.pop()!();
  await flush();
  assert.equal(tabASaves.length, 1);
  assert.equal(tabASaves[0]?.baseRevision, 6);
  assert.equal(flusherA.hasConflict(), false);
  assert.equal(flusherA.isDirty(), false);
  assert.equal(flusherA.getRevision(), 7);
  assert.deepEqual(
    durableSnapshot.body,
    paragraphDoc(["Initial", "Unsaved peer edit", "Tab A follow-up"]),
  );

  flusherA.destroy();
  clientA.destroy();
  clientB.destroy();
});

test("reconciles and retries when a conflict retry loses another CAS race to an incorporated revision", async () => {
  const relay = new FakeRelay(false);
  const rev6Body = paragraphDoc(["Initial", "Peer rev 6"]);
  relay.doc.transact(() => {
    setFragmentParagraphs(relay.doc.getXmlFragment(NOTE_FRAGMENT_NAME), [
      "Initial",
      "Peer rev 6",
    ]);
  });

  let durableSnapshot = fakeSnapshot(6, rev6Body);
  recordLiveDocRevision(relay.doc, durableSnapshot);

  const client = new SharedNoteLiveClient({
    connect: async () => ({
      status: "ready",
      socket: relay.open("editor", { contentRevision: 5 }),
    }),
    seed: () => {},
  });
  await flush();
  assert.ok(client.isSynced());

  const timers: Array<() => void> = [];
  const calls: SharedNoteWebEditInput[] = [];
  const pendingResolvers: Array<(result: SharedNoteWebEditResult) => void> = [];
  let holdSaveCalls = true;

  const flusher = new SharedNoteFlushController({
    client,
    shareId: durableSnapshot.shareId,
    fallbackTitle: durableSnapshot.title,
    attachmentIds: [],
    initialRevision: 5,
    readBody: readParagraphTexts,
    save: (input) => {
      calls.push(input);
      if (holdSaveCalls) {
        return new Promise<SharedNoteWebEditResult>((resolve) => {
          pendingResolvers.push(resolve);
        });
      }
      if (input.baseRevision !== durableSnapshot.contentRevision) {
        return Promise.resolve({ status: "conflict" });
      }
      durableSnapshot = fakeSnapshot(input.baseRevision + 1, input.body);
      return Promise.resolve({ status: "ready", snapshot: durableSnapshot });
    },
    readCurrentSnapshot: async () => durableSnapshot,
    setTimeoutFn: ((fn: () => void) => {
      timers.push(fn);
      return timers.length;
    }) as unknown as typeof setTimeout,
    clearTimeoutFn: (() => {
      timers.length = 0;
    }) as unknown as typeof clearTimeout,
  });

  // 1. Save at rev 5 enters flight and hits conflict against incorporated rev 6.
  appendParagraph(client, "Local edit");
  timers.pop()!();
  assert.equal(calls.length, 1);
  assert.equal(calls[0]?.baseRevision, 5);

  pendingResolvers.shift()!({ status: "conflict" });
  await flush();
  assert.equal(calls.length, 2);
  assert.equal(calls[1]?.baseRevision, 6);

  // 2. Before the retry at rev 6 gets its 409 response, a peer commits rev 7 and
  //    delivers both the Yjs update and the rev 7 stamp into the live doc.
  const rev7Body = paragraphDoc(["Initial", "Peer rev 6", "Peer rev 7"]);
  durableSnapshot = fakeSnapshot(7, rev7Body);
  broadcastRelayUpdate(relay, () => {
    relay.doc.transact(() => {
      const paragraph = new Y.XmlElement("paragraph");
      paragraph.insert(0, [new Y.XmlText("Peer rev 7")]);
      relay.doc
        .getXmlFragment(NOTE_FRAGMENT_NAME)
        .insert(relay.doc.getXmlFragment(NOTE_FRAGMENT_NAME).length, [
          paragraph,
        ]);
    });
    recordLiveDocRevision(relay.doc, durableSnapshot);
  });

  // 3. The retry at rev 6 now receives its 409 conflict. Instead of installing an
  //    unrecoverable null-target block, the controller verifies rev 7 and saves rev 8.
  holdSaveCalls = false;
  pendingResolvers.shift()!({ status: "conflict" });
  await flush();
  assert.equal(calls.length, 3);
  assert.equal(calls[2]?.baseRevision, 7);
  assert.equal(flusher.hasConflict(), false);
  assert.equal(flusher.isDirty(), false);
  assert.equal(flusher.getRevision(), 8);
  assert.equal(durableSnapshot.contentRevision, 8);
  const savedTexts = (
    durableSnapshot.body.content as Array<{
      content: Array<{ text: string }>;
    }>
  ).map((node) => node.content[0]?.text);
  assert.ok(savedTexts.includes("Initial"));
  assert.ok(savedTexts.includes("Peer rev 6"));
  assert.ok(savedTexts.includes("Peer rev 7"));
  assert.ok(savedTexts.includes("Local edit"));

  // 4. If a conflict retry instead loses a CAS race to an un-incorporated desktop
  //    publish (rev 10), it populates a concrete conflict target rather than null,
  //    preserves desktop rev 10, and reconciles automatically once rev 10 syncs.
  const peerRev9Body = paragraphDoc([
    "Initial",
    "Peer rev 6",
    "Peer rev 7",
    "Local edit",
    "Peer rev 9",
  ]);
  durableSnapshot = fakeSnapshot(9, peerRev9Body);
  broadcastRelayUpdate(relay, () => {
    relay.doc.transact(() => {
      const paragraph = new Y.XmlElement("paragraph");
      paragraph.insert(0, [new Y.XmlText("Peer rev 9")]);
      relay.doc
        .getXmlFragment(NOTE_FRAGMENT_NAME)
        .insert(relay.doc.getXmlFragment(NOTE_FRAGMENT_NAME).length, [
          paragraph,
        ]);
    });
    recordLiveDocRevision(relay.doc, durableSnapshot);
  });

  holdSaveCalls = true;
  appendParagraph(client, "After rev 8");
  timers.pop()!();
  assert.equal(calls.length, 4);
  assert.equal(calls[3]?.baseRevision, 8);

  // First conflict adopts incorporated rev 9 and starts the retry at baseRevision 9.
  pendingResolvers.shift()!({ status: "conflict" });
  await flush();
  assert.equal(calls.length, 5);
  assert.equal(calls[4]?.baseRevision, 9);

  // Desktop publishes rev 10 out-of-band before the retry at rev 9 receives 409.
  const desktopRev10Body = paragraphDoc(["Desktop rev 10"]);
  durableSnapshot = fakeSnapshot(10, desktopRev10Body);
  holdSaveCalls = false;
  pendingResolvers.shift()!({ status: "conflict" });
  await flush();
  assert.equal(calls.length, 5);
  assert.equal(flusher.hasConflict(), true);
  assert.equal(flusher.getRevision(), 9);
  assert.equal(durableSnapshot.contentRevision, 10);
  assert.deepEqual(durableSnapshot.body, desktopRev10Body);

  // Once rev 10 arrives into the live doc, the concrete conflict target reconciles
  // and flushes cleanly as rev 11.
  broadcastRelayUpdate(relay, () => {
    relay.doc.transact(() => {
      setFragmentParagraphs(relay.doc.getXmlFragment(NOTE_FRAGMENT_NAME), [
        "Desktop rev 10",
        "After rev 8",
      ]);
    });
    recordLiveDocRevision(relay.doc, durableSnapshot);
  });
  await flush();
  assert.equal(flusher.hasConflict(), false);
  assert.equal(flusher.isDirty(), false);
  assert.equal(flusher.getRevision(), 11);
  assert.equal(durableSnapshot.contentRevision, 11);
  assert.equal(calls.length, 6);
  assert.equal(calls[5]?.baseRevision, 10);

  flusher.destroy();
  client.destroy();
});

test("reconciles repeated CAS conflicts during flushAndDestroy using captured revision stamps and preserves title", async () => {
  const relay = new FakeRelay(false);
  const rev5Body = {
    type: "doc" as const,
    content: [
      {
        type: "heading" as const,
        attrs: { level: 2 },
        content: [{ type: "text" as const, text: "Decisions" }],
      },
      {
        type: "paragraph" as const,
        content: [{ type: "text" as const, text: "Initial" }],
      },
    ],
  };
  const rev5Snapshot: SharedNoteSnapshot = {
    ...fakeSnapshot(5, rev5Body),
    title: "Weekly planning",
  };
  relay.doc.transact(() => {
    setFragmentBlocks(relay.doc.getXmlFragment(NOTE_FRAGMENT_NAME), [
      { type: "heading", level: 2, text: "Decisions" },
      { type: "paragraph", text: "Initial" },
    ]);
  });
  recordLiveDocRevision(relay.doc, rev5Snapshot);

  const client = new SharedNoteLiveClient({
    connect: async () => ({
      status: "ready",
      socket: relay.open("editor", { contentRevision: 5 }),
    }),
    seed: () => {},
  });

  const timers: Array<() => void> = [];
  const calls: SharedNoteWebEditInput[] = [];
  let durableSnapshot: SharedNoteSnapshot = rev5Snapshot;

  const flusher = new SharedNoteFlushController({
    client,
    shareId: rev5Snapshot.shareId,
    fallbackTitle: rev5Snapshot.title,
    attachmentIds: [],
    initialRevision: 5,
    initialSnapshot: rev5Snapshot,
    readBody: readRichBlocks,
    save: async (input) => {
      calls.push(input);
      if (calls.length === 2) {
        durableSnapshot = rev7Snapshot;
      }
      if (input.baseRevision !== durableSnapshot.contentRevision) {
        return { status: "conflict" };
      }
      durableSnapshot = {
        ...fakeSnapshot(input.baseRevision + 1, input.body),
        title: input.title,
      };
      return { status: "ready", snapshot: durableSnapshot };
    },
    readCurrentSnapshot: async () => durableSnapshot,
    setTimeoutFn: ((fn: () => void) => {
      timers.push(fn);
      return timers.length;
    }) as unknown as typeof setTimeout,
    clearTimeoutFn: (() => {
      timers.length = 0;
    }) as unknown as typeof clearTimeout,
  });

  await flush();
  assert.ok(client.isSynced());
  assert.equal(flusher.isLiveDocReconciled(), true);
  assert.equal(flusher.getRevision(), 5);

  // Peers publish rev 6 and rev 7 into the live doc and stamp both before navigation away.
  const rev6Snapshot: SharedNoteSnapshot = {
    ...fakeSnapshot(6, {
      type: "doc",
      content: [
        ...rev5Body.content,
        { type: "paragraph", content: [{ type: "text", text: "Peer rev 6" }] },
      ],
    }),
    title: "Weekly planning",
  };
  broadcastRelayUpdate(relay, () => {
    relay.doc.transact(() => {
      const paragraph = new Y.XmlElement("paragraph");
      paragraph.insert(0, [new Y.XmlText("Peer rev 6")]);
      relay.doc
        .getXmlFragment(NOTE_FRAGMENT_NAME)
        .insert(relay.doc.getXmlFragment(NOTE_FRAGMENT_NAME).length, [
          paragraph,
        ]);
    });
    recordLiveDocRevision(relay.doc, rev6Snapshot);
  });

  const rev7Snapshot: SharedNoteSnapshot = {
    ...fakeSnapshot(7, {
      type: "doc",
      content: [
        ...rev6Snapshot.body.content!,
        { type: "paragraph", content: [{ type: "text", text: "Peer rev 7" }] },
      ],
    }),
    title: "Q3 planning",
  };
  broadcastRelayUpdate(relay, () => {
    relay.doc.transact(() => {
      const paragraph = new Y.XmlElement("paragraph");
      paragraph.insert(0, [new Y.XmlText("Peer rev 7")]);
      relay.doc
        .getXmlFragment(NOTE_FRAGMENT_NAME)
        .insert(relay.doc.getXmlFragment(NOTE_FRAGMENT_NAME).length, [
          paragraph,
        ]);
    });
    recordLiveDocRevision(relay.doc, rev7Snapshot);
  });

  // Server currently sits at rev 6 when the user types and navigates away before debounce fires.
  durableSnapshot = rev6Snapshot;
  appendParagraph(client, "Final unmount note");
  assert.equal(timers.length, 1);
  assert.equal(flusher.getRevision(), 5);

  // Teardown destroys the live Y.Doc immediately; saveCapturedDraft must reconcile both
  // rev 6 and rev 7 from the captured frozen revision stamps and preserve the reconciled title.
  const drain = flusher.flushAndDestroy();
  client.destroy();
  await drain;

  assert.equal(calls.length, 3);
  assert.equal(calls[0]?.baseRevision, 5);
  assert.equal(calls[0]?.title, "Weekly planning");
  assert.equal(calls[1]?.baseRevision, 6);
  assert.equal(calls[1]?.title, "Weekly planning");
  assert.equal(calls[2]?.baseRevision, 7);
  assert.equal(calls[2]?.title, "Q3 planning");

  assert.equal(flusher.hasConflict(), false);
  assert.equal(flusher.isDirty(), false);
  assert.equal(flusher.getRevision(), 8);
  assert.equal(durableSnapshot.contentRevision, 8);
  assert.equal(durableSnapshot.title, "Q3 planning");
  const savedBlocks = (
    durableSnapshot.body.content as Array<{
      type: string;
      content: Array<{ text: string }>;
    }>
  ).map((node) => `${node.type}:${node.content[0]?.text}`);
  assert.deepEqual(savedBlocks, [
    "heading:Decisions",
    "paragraph:Initial",
    "paragraph:Peer rev 6",
    "paragraph:Peer rev 7",
    "paragraph:Final unmount note",
  ]);
});

const liveEditorTestSchema = new Schema({
  nodes: {
    doc: { content: "block+" },
    paragraph: {
      content: "inline*",
      group: "block",
      toDOM: () => ["p", 0],
    },
    text: { group: "inline" },
    heading: {
      content: "inline*",
      group: "block",
      attrs: { level: { default: 1 } },
      toDOM: (node) => [`h${node.attrs.level}`, 0],
    },
    taskList: {
      content: "taskItem+",
      group: "block",
      toDOM: () => ["ul", { "data-type": "taskList" }, 0],
    },
    taskItem: {
      content: "paragraph block*",
      attrs: {
        status: { default: "todo" },
        checked: { default: false },
        taskId: { default: null },
        taskItemId: { default: null },
      },
      toDOM: () => ["li", { "data-type": "taskItem" }, 0],
    },
    table: {
      content: "tableRow+",
      group: "block",
      toDOM: () => ["table", ["tbody", 0]],
    },
    tableRow: {
      content: "tableCell*",
      toDOM: () => ["tr", 0],
    },
    tableCell: {
      content: "block+",
      attrs: {
        colspan: { default: 1 },
        rowspan: { default: 1 },
        colwidth: { default: null },
      },
      toDOM: () => ["td", 0],
    },
    image: {
      group: "block",
      attrs: {
        src: { default: null },
        alt: { default: null },
        title: { default: null },
        attachmentId: { default: null },
        sharedAttachmentId: { default: null },
        editorWidth: { default: 80 },
      },
      toDOM: () => ["img"],
    },
    fileAttachment: {
      group: "block",
      atom: true,
      attrs: {
        attachmentId: { default: null },
        sharedAttachmentId: { default: null },
        name: { default: "" },
        mimeType: { default: "" },
        src: { default: null },
        path: { default: null },
        size: { default: null },
      },
      toDOM: () => ["div"],
    },
  },
  marks: {
    bold: { toDOM: () => ["strong", 0] },
    link: {
      attrs: {
        href: {},
        target: { default: null },
      },
      inclusive: false,
      toDOM: (mark) => ["a", mark.attrs, 0],
    },
  },
});

function seedLiveEditorTestBody(
  body: SharedNoteDocument,
  fragment: Y.XmlFragment,
): void {
  if (fragment.length === 0) {
    prosemirrorJSONToYXmlFragment(liveEditorTestSchema, body, fragment);
  }
}

test("reconciles unstamped live doc when stored snapshot heading omits default attrs while blocking drift", async () => {
  const cases: Array<{
    name: string;
    title: string;
    storedBody: SharedNoteDocument;
    relayBody: SharedNoteDocument;
    expectReconciled: boolean;
  }> = [
    {
      name: "stored heading omitting attrs and bold mark match seeded relay body",
      title: "Meeting",
      storedBody: {
        type: "doc",
        content: [
          {
            type: "heading",
            content: [{ type: "text", text: "Agenda" }],
          },
          {
            type: "paragraph",
            content: [
              { type: "text", text: "Items", marks: [{ type: "bold" }] },
            ],
          },
        ],
      },
      relayBody: {
        type: "doc",
        content: [
          {
            type: "heading",
            content: [{ type: "text", text: "Agenda" }],
          },
          {
            type: "paragraph",
            content: [
              { type: "text", text: "Items", marks: [{ type: "bold" }] },
            ],
          },
        ],
      },
      expectReconciled: true,
    },
    {
      name: "different heading level in unstamped relay remains blocked",
      title: "Meeting",
      storedBody: {
        type: "doc",
        content: [
          {
            type: "heading",
            content: [{ type: "text", text: "Agenda" }],
          },
          {
            type: "paragraph",
            content: [{ type: "text", text: "Items" }],
          },
        ],
      },
      relayBody: {
        type: "doc",
        content: [
          {
            type: "heading",
            attrs: { level: 2 },
            content: [{ type: "text", text: "Agenda" }],
          },
          {
            type: "paragraph",
            content: [{ type: "text", text: "Items" }],
          },
        ],
      },
      expectReconciled: false,
    },
  ];

  for (const entry of cases) {
    const relay = new FakeRelay(false);
    // Populate an unstamped relay through the production ProseMirror -> Yjs seed path.
    seedLiveEditorTestBody(
      withoutDuplicateLeadingTitle(entry.relayBody, entry.title),
      relay.doc.getXmlFragment(NOTE_FRAGMENT_NAME),
    );

    let durableSnapshot: SharedNoteSnapshot = {
      ...fakeSnapshot(5, entry.storedBody),
      title: entry.title,
    };
    const client = new SharedNoteLiveClient({
      connect: async () => ({
        status: "ready",
        socket: relay.open("editor", { contentRevision: 5 }),
      }),
      seed: (fragment) => {
        seedLiveEditorTestBody(
          withoutDuplicateLeadingTitle(
            durableSnapshot.body,
            durableSnapshot.title,
          ),
          fragment,
        );
        recordLiveDocRevision(fragment.doc, durableSnapshot);
      },
    });

    const timers: Array<() => void> = [];
    const flusher = new SharedNoteFlushController({
      client,
      shareId: durableSnapshot.shareId,
      fallbackTitle: durableSnapshot.title,
      attachmentIds: [],
      initialRevision: 5,
      initialSnapshot: durableSnapshot,
      seedBody: seedLiveEditorTestBody,
      readBody: (fragment) => yXmlFragmentToProsemirrorJSON(fragment),
      save: async (input) => {
        durableSnapshot = {
          ...fakeSnapshot(input.baseRevision + 1, input.body),
          title: input.title,
        };
        return { status: "ready", snapshot: durableSnapshot };
      },
      readCurrentSnapshot: async () => durableSnapshot,
      setTimeoutFn: ((fn: () => void) => {
        timers.push(fn);
        return timers.length;
      }) as unknown as typeof setTimeout,
      clearTimeoutFn: (() => {
        timers.length = 0;
      }) as unknown as typeof clearTimeout,
    });

    await flush();
    assert.ok(client.isSynced(), entry.name);
    assert.equal(
      flusher.isLiveDocReconciled(),
      entry.expectReconciled,
      entry.name,
    );
    assert.equal(flusher.hasConflict(), !entry.expectReconciled, entry.name);
    assert.equal(
      flusher.getRevision(),
      entry.expectReconciled ? 5 : null,
      entry.name,
    );

    appendParagraph(client, "Follow-up");
    if (entry.expectReconciled) {
      assert.equal(timers.length, 1, entry.name);
      timers.pop()!();
      await flush();
      assert.equal(flusher.getRevision(), 6, entry.name);
      assert.equal(durableSnapshot.contentRevision, 6, entry.name);
      assert.equal(durableSnapshot.title, entry.title, entry.name);
      assert.deepEqual(durableSnapshot.body.content?.[0]?.attrs, { level: 1 });
      assert.equal(
        durableSnapshot.body.content?.[2]?.content?.[0]?.text,
        "Follow-up",
        entry.name,
      );
    } else {
      assert.equal(timers.length, 0, entry.name);
      flusher.flushNow();
      await flush();
      assert.equal(durableSnapshot.contentRevision, 5, entry.name);
    }

    flusher.destroy();
    client.destroy();
  }
});

test("dispatches queued newer conflict recheck after an earlier in-flight read fails", async () => {
  for (const failureMode of ["null", "reject"] as const) {
    const relay = new FakeRelay(false);
    const rev5Body = paragraphDoc(["Initial"]);
    const rev6Body = paragraphDoc(["Initial", "Peer rev 6"]);
    const rev7Body = paragraphDoc(["Initial", "Peer rev 6", "Peer rev 7"]);

    relay.doc.transact(() => {
      setFragmentParagraphs(relay.doc.getXmlFragment(NOTE_FRAGMENT_NAME), [
        "Initial",
        "Peer rev 6",
      ]);
    });

    let durableSnapshot = fakeSnapshot(5, rev5Body);
    const timers: Array<() => void> = [];
    const pendingReads: Array<{
      resolve: (snapshot: SharedNoteSnapshot | null) => void;
      reject: (error: Error) => void;
    }> = [];

    const client = new SharedNoteLiveClient({
      connect: async () => ({
        status: "ready",
        socket: relay.open("editor", { contentRevision: 5 }),
      }),
      seed: () => {},
    });

    const flusher = new SharedNoteFlushController({
      client,
      shareId: durableSnapshot.shareId,
      fallbackTitle: durableSnapshot.title,
      attachmentIds: [],
      initialRevision: 5,
      initialSnapshot: durableSnapshot,
      readBody: readParagraphTexts,
      save: async (input) => {
        if (input.baseRevision !== durableSnapshot.contentRevision) {
          return { status: "conflict" };
        }
        durableSnapshot = {
          ...fakeSnapshot(input.baseRevision + 1, input.body),
          title: input.title,
        };
        return { status: "ready", snapshot: durableSnapshot };
      },
      readCurrentSnapshot: () =>
        new Promise<SharedNoteSnapshot | null>((resolve, reject) => {
          pendingReads.push({ resolve, reject });
        }),
      setTimeoutFn: ((fn: () => void) => {
        timers.push(fn);
        return timers.length;
      }) as unknown as typeof setTimeout,
      clearTimeoutFn: (() => {
        timers.length = 0;
      }) as unknown as typeof clearTimeout,
    });

    await flush();
    assert.ok(client.isSynced(), failureMode);
    assert.equal(flusher.isLiveDocReconciled(), false, failureMode);
    assert.equal(flusher.hasConflict(), true, failureMode);
    assert.equal(pendingReads.length, 0, failureMode);

    // Signal 6 triggers the first authoritative snapshot read, held in flight.
    durableSnapshot = fakeSnapshot(6, rev6Body);
    broadcastRelayUpdate(relay, () => {
      recordLiveDocRevision(relay.doc, durableSnapshot);
    });
    assert.equal(pendingReads.length, 1, failureMode);

    // While signal 6's read is in flight, signal 7 arrives and queues behind it.
    durableSnapshot = fakeSnapshot(7, rev7Body);
    broadcastRelayUpdate(relay, () => {
      relay.doc.transact(() => {
        const paragraph = new Y.XmlElement("paragraph");
        paragraph.insert(0, [new Y.XmlText("Peer rev 7")]);
        relay.doc
          .getXmlFragment(NOTE_FRAGMENT_NAME)
          .insert(relay.doc.getXmlFragment(NOTE_FRAGMENT_NAME).length, [
            paragraph,
          ]);
      });
      recordLiveDocRevision(relay.doc, durableSnapshot);
    });
    assert.equal(pendingReads.length, 1, failureMode);

    // Fail the first read (for signal 6): signal 7 must still dispatch one follow-up read.
    const firstRead = pendingReads[0]!;
    if (failureMode === "null") {
      firstRead.resolve(null);
    } else {
      firstRead.reject(new Error("transient read failure"));
    }
    await flush();
    assert.equal(pendingReads.length, 2, failureMode);
    assert.equal(flusher.hasConflict(), true, failureMode);

    // Resolving the follow-up read for signal 7 reconciles cleanly without further reads.
    pendingReads[1]!.resolve(durableSnapshot);
    await flush();
    assert.equal(pendingReads.length, 2, failureMode);
    assert.equal(flusher.isLiveDocReconciled(), true, failureMode);
    assert.equal(flusher.hasConflict(), false, failureMode);
    assert.equal(flusher.getRevision(), 7, failureMode);

    // Subsequent edits save cleanly against rev 7.
    appendParagraph(client, "Local after rev 7");
    assert.equal(timers.length, 1, failureMode);
    timers.pop()!();
    await flush();
    assert.equal(flusher.getRevision(), 8, failureMode);
    assert.equal(durableSnapshot.contentRevision, 8, failureMode);
    assert.deepEqual(
      durableSnapshot.body,
      paragraphDoc([
        "Initial",
        "Peer rev 6",
        "Peer rev 7",
        "Local after rev 7",
      ]),
    );

    flusher.destroy();
    client.destroy();
  }
});

test("canonicalizes editor-defaulted link and node attrs before live and teardown web-edit saves", async () => {
  const imageAttachmentId = "22222222-2222-4222-8222-222222222222";
  const fileAttachmentId = "33333333-3333-4333-8333-333333333333";
  const initialCanonicalContent = [
    {
      type: "paragraph",
      content: [
        {
          type: "text",
          text: "Spec",
          marks: [
            { type: "bold" },
            { type: "link", attrs: { href: "https://example.com/" } },
          ],
        },
      ],
    },
    {
      type: "taskList",
      content: [
        {
          type: "taskItem",
          attrs: { status: "in_progress", checked: false },
          content: [
            {
              type: "paragraph",
              content: [{ type: "text", text: "Ship fix" }],
            },
          ],
        },
      ],
    },
    {
      type: "table",
      content: [
        {
          type: "tableRow",
          content: [
            {
              type: "tableCell",
              attrs: { colspan: 1, rowspan: 1 },
              content: [
                { type: "paragraph", content: [{ type: "text", text: "Row" }] },
              ],
            },
          ],
        },
      ],
    },
    {
      type: "image",
      attrs: { sharedAttachmentId: imageAttachmentId },
    },
    {
      type: "fileAttachment",
      attrs: { sharedAttachmentId: fileAttachmentId },
    },
  ];
  const storedBody: SharedNoteDocument = {
    type: "doc",
    content: initialCanonicalContent,
  };

  const relay = new FakeRelay(false);
  seedLiveEditorTestBody(
    storedBody,
    relay.doc.getXmlFragment(NOTE_FRAGMENT_NAME),
  );

  let durableSnapshot: SharedNoteSnapshot = {
    ...fakeSnapshot(5, storedBody),
    title: "Linked note",
  };
  const savedBodies: unknown[] = [];
  const timers: Array<() => void> = [];

  const client = new SharedNoteLiveClient({
    connect: async () => ({
      status: "ready",
      socket: relay.open("editor", { contentRevision: 5 }),
    }),
    seed: (fragment) => {
      seedLiveEditorTestBody(durableSnapshot.body, fragment);
      recordLiveDocRevision(fragment.doc, durableSnapshot);
    },
  });

  const flusher = new SharedNoteFlushController({
    client,
    shareId: durableSnapshot.shareId,
    fallbackTitle: durableSnapshot.title,
    attachmentIds: [imageAttachmentId, fileAttachmentId],
    initialRevision: 5,
    initialSnapshot: durableSnapshot,
    seedBody: seedLiveEditorTestBody,
    readBody: (fragment) => yXmlFragmentToProsemirrorJSON(fragment),
    save: async (input) => {
      savedBodies.push(input.body);
      durableSnapshot = {
        ...fakeSnapshot(input.baseRevision + 1, input.body),
        title: input.title,
      };
      return { status: "ready", snapshot: durableSnapshot };
    },
    readCurrentSnapshot: async () => durableSnapshot,
    setTimeoutFn: ((fn: () => void) => {
      timers.push(fn);
      return timers.length;
    }) as unknown as typeof setTimeout,
    clearTimeoutFn: (() => {
      timers.length = 0;
    }) as unknown as typeof clearTimeout,
  });

  await flush();
  assert.ok(client.isSynced());
  assert.equal(flusher.isLiveDocReconciled(), true);
  assert.equal(flusher.hasConflict(), false);
  assert.equal(flusher.getRevision(), 5);

  // Confirm the raw y-prosemirror read retains editor-only defaults that api-sync rejects.
  const rawRead = yXmlFragmentToProsemirrorJSON(client.fragment) as {
    content: Array<{
      attrs?: Record<string, unknown>;
      content?: Array<{ marks?: Array<{ type: string; attrs?: unknown }> }>;
    }>;
  };
  const rawMarks = rawRead.content[0]?.content?.[0]?.marks ?? [];
  assert.deepEqual(rawMarks.find((mark) => mark.type === "link")?.attrs, {
    href: "https://example.com/",
    target: null,
  });
  assert.deepEqual(rawMarks.find((mark) => mark.type === "bold")?.attrs, {});
  assert.equal(rawRead.content[3]?.attrs?.editorWidth, 80);
  assert.equal(rawRead.content[4]?.attrs?.name, "");

  // 1. Live save canonicalizes editor-only attrs to match crates/api-sync/src/snapshot.rs.
  appendParagraph(client, "Live edit");
  assert.equal(timers.length, 1);
  timers.pop()!();
  await flush();

  assert.equal(savedBodies.length, 1);
  assert.deepEqual(savedBodies[0], {
    type: "doc",
    content: [
      ...initialCanonicalContent,
      { type: "paragraph", content: [{ type: "text", text: "Live edit" }] },
    ],
  });
  assert.equal(flusher.getRevision(), 6);
  assert.equal(
    client.doc.getMap<string>(NOTE_REVISION_MAP_NAME).get("6"),
    snapshotSignatureHash(durableSnapshot.title, durableSnapshot.body),
  );

  // 2. Unmount/teardown save also canonicalizes the captured draft body.
  appendParagraph(client, "Teardown edit");
  const drain = flusher.flushAndDestroy();
  client.destroy();
  await drain;

  assert.equal(savedBodies.length, 2);
  assert.deepEqual(savedBodies[1], {
    type: "doc",
    content: [
      ...initialCanonicalContent,
      { type: "paragraph", content: [{ type: "text", text: "Live edit" }] },
      { type: "paragraph", content: [{ type: "text", text: "Teardown edit" }] },
    ],
  });
  assert.equal(flusher.getRevision(), 7);
});

test("dispatches queued same-revision reconnect recheck after an earlier in-flight read fails", async () => {
  const relay = new FakeRelay(false);
  const rev5Body = paragraphDoc(["Initial"]);
  const rev6Body = paragraphDoc(["Initial", "Peer rev 6"]);

  relay.doc.transact(() => {
    setFragmentParagraphs(relay.doc.getXmlFragment(NOTE_FRAGMENT_NAME), [
      "Initial",
      "Peer rev 6",
    ]);
  });

  let durableSnapshot = fakeSnapshot(5, rev5Body);
  const reconnectTimers: Array<() => void> = [];
  const flushTimers: Array<() => void> = [];
  const pendingReads: Array<(snapshot: SharedNoteSnapshot | null) => void> = [];

  const client = new SharedNoteLiveClient({
    connect: async () => ({
      status: "ready",
      socket: relay.open("editor", {
        contentRevision: durableSnapshot.contentRevision,
      }),
    }),
    seed: () => {},
    setTimeoutFn: ((fn: () => void) => {
      reconnectTimers.push(fn);
      return reconnectTimers.length;
    }) as unknown as typeof setTimeout,
    clearTimeoutFn: (() => {
      reconnectTimers.length = 0;
    }) as unknown as typeof clearTimeout,
  });

  const flusher = new SharedNoteFlushController({
    client,
    shareId: durableSnapshot.shareId,
    fallbackTitle: durableSnapshot.title,
    attachmentIds: [],
    initialRevision: 5,
    initialSnapshot: durableSnapshot,
    readBody: readParagraphTexts,
    save: async (input) => {
      if (input.baseRevision !== durableSnapshot.contentRevision) {
        return { status: "conflict" };
      }
      durableSnapshot = {
        ...fakeSnapshot(input.baseRevision + 1, input.body),
        title: input.title,
      };
      return { status: "ready", snapshot: durableSnapshot };
    },
    readCurrentSnapshot: () =>
      new Promise<SharedNoteSnapshot | null>((resolve) => {
        pendingReads.push(resolve);
      }),
    setTimeoutFn: ((fn: () => void) => {
      flushTimers.push(fn);
      return flushTimers.length;
    }) as unknown as typeof setTimeout,
    clearTimeoutFn: (() => {
      flushTimers.length = 0;
    }) as unknown as typeof clearTimeout,
  });

  await flush();
  assert.ok(client.isSynced());
  assert.equal(flusher.hasConflict(), true);
  assert.equal(pendingReads.length, 0);

  // Signal 6 triggers the first authoritative read, held in flight.
  durableSnapshot = fakeSnapshot(6, rev6Body);
  broadcastRelayUpdate(relay, () => {
    recordLiveDocRevision(relay.doc, durableSnapshot);
  });
  assert.equal(pendingReads.length, 1);

  // While signal 6's read is still in flight, the socket disconnects and reconnects,
  // queuing a same-revision (6) recheck.
  relay.sockets[0]!.disconnect();
  assert.equal(reconnectTimers.length, 1);
  reconnectTimers.pop()!();
  await flush();
  assert.ok(client.isSynced());
  assert.equal(pendingReads.length, 1);

  // The pre-reconnect read fails with null; the queued reconnect recheck for rev 6 must run.
  pendingReads[0]!(null);
  await flush();
  assert.equal(pendingReads.length, 2);
  assert.equal(flusher.hasConflict(), true);

  pendingReads[1]!(durableSnapshot);
  await flush();
  assert.equal(flusher.isLiveDocReconciled(), true);
  assert.equal(flusher.hasConflict(), false);
  assert.equal(flusher.getRevision(), 6);

  appendParagraph(client, "Local after reconnect");
  assert.equal(flushTimers.length, 1);
  flushTimers.pop()!();
  await flush();
  assert.equal(flusher.getRevision(), 7);
  assert.equal(durableSnapshot.contentRevision, 7);

  flusher.destroy();
  client.destroy();
});
