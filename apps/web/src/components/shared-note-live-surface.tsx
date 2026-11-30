import { useMutation } from "@tanstack/react-query";
import { useCallback, useRef, useState, useSyncExternalStore } from "react";
import { yXmlFragmentToProsemirrorJSON } from "y-prosemirror";
import type * as Y from "yjs";

import { schema, seedFragment } from "@anlg/editor/note";

import type { SharedAttachmentResolver } from "@/components/shared-note-document";
import { SharedNoteReadSurface } from "@/components/shared-note-read-surface";
import { env } from "@/env";
import {
  createSharedNoteLiveTicket,
  saveSharedNoteWebEdit,
} from "@/functions/shared-note-live";
import { readAuthenticatedSharedNote } from "@/functions/shared-notes";
import { useMountEffect } from "@/hooks/useMountEffect";
import {
  buildSharedNoteLiveSocketUrl,
  recordLiveDocRevision,
  SharedNoteFlushController,
  type SharedNoteLiveConnection,
  SharedNoteLiveClient,
  type SharedNoteWebEditInput,
} from "@/lib/shared-note-live";
import {
  type SharedNoteDocument,
  type SharedNoteSnapshot,
  withoutDuplicateLeadingTitle,
} from "@/lib/shared-notes";

function seedLiveBody(body: SharedNoteDocument, fragment: Y.XmlFragment): void {
  seedFragment(schema, body, fragment);
}

function readLiveBody(fragment: Y.XmlFragment): unknown {
  return yXmlFragmentToProsemirrorJSON(fragment);
}

interface LiveSession {
  client: SharedNoteLiveClient;
  flusher: SharedNoteFlushController;
}

/**
 * Editable shared-note surface bound to the api-sync live document. The CRDT
 * is the source of truth while connected; local edits are additionally
 * flushed into the durable snapshot through the existing web-edit CAS route
 * so desktop clients, previews, and viewers without a live connection keep
 * receiving content.
 */
export function SharedNoteLiveSurface({
  canCompose,
  excludedAttachmentIds,
  manageAccess,
  resolveAttachment,
  shareId,
  snapshot,
}: {
  canCompose: boolean;
  excludedAttachmentIds?: readonly string[];
  manageAccess: boolean;
  resolveAttachment?: SharedAttachmentResolver;
  shareId: string;
  snapshot: SharedNoteSnapshot;
}) {
  const [generation, setGeneration] = useState(0);

  const saveMutation = useMutation({
    mutationFn: (input: SharedNoteWebEditInput) =>
      saveSharedNoteWebEdit({ data: input }),
    retry: false,
  });
  const { mutateAsync: saveAsync, data: saveResult } = saveMutation;

  const mountedRef = useRef(true);
  const sessionRef = useRef<LiveSession | null>(null);
  const createSession = useCallback((): LiveSession => {
    let observedRevision = snapshot.contentRevision;
    let flusher: SharedNoteFlushController | null = null;

    const observeRevision = (contentRevision: number) => {
      observedRevision = Math.max(observedRevision, contentRevision);
      flusher?.observeRemoteRevision(contentRevision);
    };

    const connect = async (): Promise<SharedNoteLiveConnection> => {
      const result = await createSharedNoteLiveTicket({ data: shareId });
      if (result.status !== "ready") return result;
      observeRevision(result.ticket.contentRevision);
      return {
        status: "ready",
        socket: new WebSocket(
          buildSharedNoteLiveSocketUrl(
            env.VITE_API_URL,
            shareId,
            result.ticket.ticket,
          ),
        ),
      };
    };

    const client = new SharedNoteLiveClient({
      connect,
      seed: (fragment) => {
        seedLiveBody(
          withoutDuplicateLeadingTitle(snapshot.body, snapshot.title),
          fragment,
        );
        recordLiveDocRevision(fragment.doc, snapshot);
      },
      onReset: () => {
        flusher?.handleReset();
        if (mountedRef.current) {
          setGeneration((value) => value + 1);
        }
      },
      onRemoteRevision: observeRevision,
    });

    flusher = new SharedNoteFlushController({
      client,
      shareId,
      fallbackTitle: snapshot.title,
      attachmentIds: snapshot.attachments.map((attachment) => attachment.id),
      initialRevision: snapshot.contentRevision,
      initialSnapshot: snapshot,
      seedBody: seedLiveBody,
      readBody: readLiveBody,
      save: (input) =>
        mountedRef.current
          ? saveAsync(input)
          : saveSharedNoteWebEdit({ data: input }),
      readCurrentSnapshot: async () => {
        const current = await readAuthenticatedSharedNote({ data: shareId });
        return current.status === "ready" ? current.note.snapshot : null;
      },
    });
    if (observedRevision > snapshot.contentRevision) {
      flusher.observeRemoteRevision(observedRevision);
    }

    return { client, flusher };
  }, [saveAsync, shareId, snapshot]);

  // The session lives for exactly one effect lifetime, so a StrictMode
  // mount/unmount/mount cycle gets a fresh connection instead of a destroyed one.
  if (sessionRef.current === null) sessionRef.current = createSession();
  const { client, flusher } = sessionRef.current;

  useMountEffect(() => {
    mountedRef.current = true;
    if (sessionRef.current === null) {
      sessionRef.current = createSession();
      setGeneration((value) => value + 1);
    }
    const active = sessionRef.current;
    const handlePageHide = () => active.flusher.flushNow();
    window.addEventListener("pagehide", handlePageHide);
    return () => {
      mountedRef.current = false;
      window.removeEventListener("pagehide", handlePageHide);
      void active.flusher.flushAndDestroy();
      active.client.destroy();
      sessionRef.current = null;
    };
  });

  const subscribe = useCallback(
    (listener: () => void) => client.subscribe(listener),
    [client],
  );
  const subscribeFlusher = useCallback(
    (listener: () => void) => flusher.subscribe(listener),
    [flusher],
  );
  const status = useSyncExternalStore(
    subscribe,
    () => client.getStatus(),
    () => client.getStatus(),
  );
  const synced = useSyncExternalStore(
    subscribe,
    () => client.isSynced(),
    () => false,
  );
  const hasConflict = useSyncExternalStore(
    subscribeFlusher,
    () => flusher.hasConflict(),
    () => false,
  );
  const liveDocReconciled = useSyncExternalStore(
    subscribeFlusher,
    () => flusher.isLiveDocReconciled(),
    () => false,
  );

  const editable = status.kind === "live" && status.capability === "editor";
  const surfaceProps = {
    canCompose,
    excludedAttachmentIds,
    manageAccess,
    resolveAttachment,
    shareId,
    signedIn: true,
    snapshot,
  };

  if (!editable || !synced || !liveDocReconciled) {
    return (
      <>
        <SharedNoteReadSurface
          key={`read:${snapshot.contentRevision}`}
          {...surfaceProps}
        />
        {editable && synced && !liveDocReconciled && hasConflict && (
          <p className="text-color-muted mt-4 text-sm" role="status">
            A newer version of this shared note was published elsewhere. Live
            editing is paused until the collaborative document catches up to the
            latest published copy.
          </p>
        )}
      </>
    );
  }

  return (
    <>
      <SharedNoteReadSurface
        key={`live:${generation}`}
        {...surfaceProps}
        collaboration={{ fragment: client.fragment }}
      />
      {saveResult?.status === "forbidden" && (
        <p className="text-color-muted mt-4 text-sm" role="status">
          Your edits are live for collaborators but could not be saved to the
          shared note.
        </p>
      )}
      {hasConflict && (
        <p className="text-color-muted mt-4 text-sm" role="status">
          A newer version of this shared note was published elsewhere. Reload to
          see the latest copy before saving changes.
        </p>
      )}
    </>
  );
}
