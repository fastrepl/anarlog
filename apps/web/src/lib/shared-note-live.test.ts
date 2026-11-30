import * as decoding from "lib0/decoding";
import * as encoding from "lib0/encoding";
import assert from "node:assert/strict";
import test from "node:test";
import * as syncProtocol from "y-protocols/sync";
import * as Y from "yjs";

import {
  buildSharedNoteLiveSocketUrl,
  LIVE_SOCKET_CLOSED,
  LIVE_SOCKET_CONNECTING,
  LIVE_SOCKET_OPEN,
  type LiveSocket,
  NOTE_FRAGMENT_NAME,
  parseSharedNoteLiveControlMessage,
  parseSharedNoteLiveTicket,
  SharedNoteFlushController,
  SharedNoteLiveClient,
  type SharedNoteWebEditInput,
  type SharedNoteWebEditResult,
  titleFromDocument,
} from "./shared-note-live.ts";
import type { SharedNoteSnapshot } from "./shared-notes.ts";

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

test("titleFromDocument reads the leading heading", () => {
  assert.equal(
    titleFromDocument(
      {
        type: "doc",
        content: [
          { type: "heading", content: [{ type: "text", text: " Hi " }] },
        ],
      },
      "fallback",
    ),
    "Hi",
  );
  assert.equal(
    titleFromDocument({ type: "doc", content: [{ type: "paragraph" }] }, "fb"),
    "fb",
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
