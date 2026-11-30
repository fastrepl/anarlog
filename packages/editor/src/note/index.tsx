import "prosemirror-view/style/prosemirror.css";
import "prosemirror-gapcursor/style/gapcursor.css";
import "../styles/prosemirror.css";

import {
  ProseMirror,
  ProseMirrorDoc,
  reactKeys,
  useEditorEffect,
} from "@handlewithcare/react-prosemirror";
import { dropCursor } from "prosemirror-dropcursor";
import { gapCursor } from "prosemirror-gapcursor";
import { closeHistory, history } from "prosemirror-history";
import { Node as PMNode } from "prosemirror-model";
import {
  EditorState,
  Plugin,
  PluginKey,
  Selection,
  TextSelection,
} from "prosemirror-state";
import type { EditorView } from "prosemirror-view";
import {
  type ComponentProps,
  forwardRef,
  useCallback,
  useEffect,
  useImperativeHandle,
  useMemo,
  useRef,
} from "react";
import { useDebounceCallback } from "usehooks-ts";

import { cn } from "@anlg/utils";

import { EditorErrorBoundary } from "../editor-error-boundary";
import {
  type AttachmentOpener,
  type AttachmentResolver,
  AttachmentEditingContext,
  AttachmentOpenerContext,
  AttachmentResolverContext,
  FileAttachmentView,
  getNodeViewFallbackTag,
  MentionNodeView,
  ResizableImageView,
  TaskItemView,
  withNodeViewErrorBoundary,
} from "../node-views";
import {
  autolinkPlugin,
  type FileHandlerConfig,
  type PlaceholderFunction,
  SearchQuery,
  clearMarksOnEnterPlugin,
  clipboardPlugin,
  clipPastePlugin,
  type CommentAnchorsEvent,
  commentAnchorsPlugin,
  docChangeListenerPlugin,
  ensureImageTrailingParagraphs,
  fileHandlerPlugin,
  getSearchState,
  hashtagPlugin,
  imageTrailingParagraphPlugin,
  type LinkOpenHandler,
  linkBoundaryGuardPlugin,
  linkOpenPlugin,
  placeholderPlugin,
  type PersistentPlaceholderFunction,
  searchPlugin,
  searchReplaceAll,
  searchReplaceCurrent,
  setSearchState,
  taskIdentityPlugin,
} from "../plugins";
import { useTaskStorageOptional } from "../task-storage";
import {
  extractTasksFromContent,
  hydrateTaskContent,
  normalizeTaskContent,
  type TaskSource,
} from "../tasks";
import {
  FormatToolbar,
  type MentionConfig,
  MentionSuggestion,
  SlashCommandMenu,
  mentionSkipPlugin,
} from "../widgets";
import {
  collaborationDoc,
  collaborationPlugins,
  type NoteCollaboration,
} from "./collaboration";
import { buildInputRules, buildKeymap } from "./keymap";
import {
  LinkedItemOpenBehaviorContext,
  type LinkedItemOpenBehavior,
  useLinkedItemOpenBehavior,
} from "./linked-item-open-behavior";
import { schema } from "./schema";
import { normalizeTitleHeadingDoc, titleHeadingPlugin } from "./title-layout";
import {
  focusTrailingEmptyLine,
  trailingEmptyLineClickPlugin,
} from "./trailing-empty-line-click";

export type {
  MentionConfig,
  FileHandlerConfig,
  PlaceholderFunction,
  PersistentPlaceholderFunction,
};
export { normalizePortableAttachmentUrls } from "./portable-attachments";
export { schema };
export {
  type CommentAnchorInput,
  type CommentAnchorsEvent,
  commentAnchorsPluginKey,
  getCommentAnchorRanges,
  getCommentAnchorScreenPositions,
  getSelectionScreenRect,
  setActiveCommentAnchor,
  setCommentAnchors,
} from "../plugins/comment-anchors";
export { useLinkedItemOpenBehavior };
export {
  isFragmentEmpty,
  NOTE_FRAGMENT_NAME,
  type NoteCollaboration,
  seedFragment,
} from "./collaboration";

export interface JSONContent {
  type?: string;
  attrs?: Record<string, any>;
  content?: JSONContent[];
  marks?: { type: string; attrs?: Record<string, any> }[];
  text?: string;
}

export interface SearchReplaceParams {
  query: string;
  replacement: string;
  caseSensitive: boolean;
  wholeWord: boolean;
  all: boolean;
  matchIndex: number;
}

export interface EditorCommands {
  focus: () => void;
  focusAtStart: () => void;
  focusAtTrailingEmptyLine: () => void;
  focusAtPixelWidth: (pixelWidth: number) => void;
  insertAtStartAndFocus: (content: string) => void;
  replaceContent: (content: JSONContent) => void;
  setSearch: (query: string, caseSensitive: boolean) => void;
  replace: (params: SearchReplaceParams) => void;
}

export interface NoteEditorRef {
  view: EditorView | null;
  commands: EditorCommands;
  flushPendingChanges: () => void;
  /** Writes a local edit still waiting in the save debounce, and nothing otherwise. */
  flushQueuedChange: () => void;
}

export type SessionMentionDropData = {
  id: string;
  label: string;
};

export type SessionMentionDropConfig = {
  has?: (
    dataTransfer: Pick<DataTransfer, "types"> | null | undefined,
  ) => boolean;
  read: (
    dataTransfer: Pick<DataTransfer, "getData" | "types"> | null | undefined,
  ) => SessionMentionDropData | null;
};

type NodeViewComponents = NonNullable<
  ComponentProps<typeof ProseMirror>["nodeViewComponents"]
>;

export interface NoteEditorProps {
  className?: string;
  handleChange?: (content: JSONContent) => void;
  onDocumentChange?: (content: JSONContent) => void;
  initialContent?: JSONContent;
  resolveAttachment?: AttachmentResolver;
  onOpenAttachment?: AttachmentOpener;
  mentionConfig?: MentionConfig;
  placeholderComponent?: PlaceholderFunction;
  persistentPlaceholderComponent?: PersistentPlaceholderFunction;
  fileHandlerConfig?: FileHandlerConfig;
  onNavigateToTitle?: (pixelWidth?: number) => void;
  onLinkOpen?: LinkOpenHandler;
  linkedItemOpenBehavior?: LinkedItemOpenBehavior;
  taskSource?: TaskSource;
  extraNodeViews?: NodeViewComponents;
  sessionMentionDropConfig?: SessionMentionDropConfig;
  showFormatToolbar?: boolean;
  showSlashCommand?: boolean;
  readOnly?: boolean;
  scrollBottomInset?: number;
  onViewReady?: (view: EditorView) => void;
  onViewDisposed?: (view: EditorView) => void;
  syncContentWhenFocused?: boolean;
  enforceTitleHeading?: boolean;
  /** Fixed at mount: plugins are not reconfigurable afterwards. */
  commentAnchorsEnabled?: boolean;
  onCommentAnchorsEvent?: (event: CommentAnchorsEvent) => void;
  onCommentSelection?: () => void;
  /**
   * Fixed at mount. When set, the shared fragment owns the document and
   * `initialContent` is not synced into the editor.
   */
  collaboration?: NoteCollaboration;
}

const baseNodeViews = {
  fileAttachment: withNodeViewErrorBoundary<HTMLDivElement>(
    FileAttachmentView,
    { name: "fileAttachment" },
  ),
  image: withNodeViewErrorBoundary<HTMLDivElement>(ResizableImageView, {
    name: "image",
  }),
  "mention-@": withNodeViewErrorBoundary<HTMLElement>(MentionNodeView, {
    name: "mention-@",
  }),
  taskItem: withNodeViewErrorBoundary<HTMLLIElement>(TaskItemView, {
    name: "taskItem",
  }),
};

const COMPOSITION_SYNC_GRACE_MS = 500;

// Stretching this delay does not reduce upload volume -- CloudSync stages a
// row's current value, not one entry per write, so a sync tick ships the note
// once however often it was written (crates/db-core/tests/write_coalescing.rs).
// maxWait is the part that matters: trailing-only never fires while keystrokes
// keep arriving under the delay, so a fluent burst could persist nothing for as
// long as it lasted, losing all of it on an unclean exit and going stale for
// readers that query session_documents instead of calling flushPendingChanges().
// Must stay module-level -- useDebounceCallback memoizes on the options
// identity, and a fresh object each render would drop the pending timer.
const CHANGE_FLUSH_DEBOUNCE_MS = 500;
const CHANGE_FLUSH_OPTIONS = { maxWait: 10_000, trailing: true } as const;

type PendingDocumentChange = {
  doc: PMNode;
  content?: JSONContent;
};

export type CompositionState = {
  active: boolean;
  endedAt: number;
};

function isSameContent(
  left: JSONContent | undefined,
  right: JSONContent | undefined,
) {
  return JSON.stringify(left) === JSON.stringify(right);
}

export function shouldReplaceEditorContent({
  currentContent,
  nextContent,
  hasFocus,
  isComposing,
  syncContentWhenFocused,
}: {
  currentContent: JSONContent;
  nextContent: JSONContent;
  hasFocus: boolean;
  isComposing: boolean;
  syncContentWhenFocused: boolean;
}) {
  if (isSameContent(currentContent, nextContent)) {
    return false;
  }

  if (isComposing) {
    return false;
  }

  if (hasFocus && !syncContentWhenFocused) {
    return false;
  }

  return true;
}

function wrapNodeViewComponents(nodeViews?: NodeViewComponents) {
  if (!nodeViews) {
    return {};
  }

  return Object.fromEntries(
    Object.entries(nodeViews).map(([name, Component]) => [
      name,
      withNodeViewErrorBoundary(Component, {
        fallbackTag: getNodeViewFallbackTag(name),
        name,
      }),
    ]),
  ) as NodeViewComponents;
}

export function getEditorCompositionWaitMs(
  view: Pick<EditorView, "composing">,
  compositionState: CompositionState,
) {
  if (view.composing || compositionState.active) {
    return COMPOSITION_SYNC_GRACE_MS;
  }

  return Math.max(
    COMPOSITION_SYNC_GRACE_MS - (Date.now() - compositionState.endedAt),
    0,
  );
}

function createCompositionStatePlugin(
  setCompositionActive: (active: boolean) => void,
) {
  return new Plugin({
    key: new PluginKey("imeCompositionState"),
    props: {
      handleDOMEvents: {
        compositionstart() {
          setCompositionActive(true);
          return false;
        },
        compositionupdate() {
          setCompositionActive(true);
          return false;
        },
        compositionend() {
          setCompositionActive(false);
          return false;
        },
      },
    },
  });
}

export function createReadOnlyPlugin() {
  return new Plugin({
    filterTransaction: (transaction) => !transaction.docChanged,
  });
}

function createSessionMentionDropPlugin(config: SessionMentionDropConfig) {
  const hasSession = (dataTransfer: DataTransfer | null) =>
    config.has ? config.has(dataTransfer) : Boolean(config.read(dataTransfer));
  const readSession = (dataTransfer: DataTransfer | null) =>
    config.read(dataTransfer);

  return new Plugin({
    key: new PluginKey("sessionMentionDrop"),
    props: {
      handleDOMEvents: {
        dragover(_view, event) {
          const dataTransfer = (event as DragEvent).dataTransfer;
          if (!hasSession(dataTransfer)) {
            return false;
          }

          event.preventDefault();
          if (dataTransfer) {
            dataTransfer.dropEffect = "copy";
          }
          return true;
        },
      },
      handleDrop(view, event) {
        const session = readSession(event.dataTransfer);
        const mentionType = view.state.schema.nodes["mention-@"];
        if (!session || !mentionType) {
          return false;
        }

        event.preventDefault();
        event.stopPropagation();

        const mentionNode = mentionType.create({
          id: session.id,
          type: "session",
          label: session.label,
        });
        const space = view.state.schema.text(" ");
        const pos =
          view.posAtCoords({
            left: event.clientX,
            top: event.clientY,
          })?.pos ?? view.state.selection.from;

        try {
          const tr = view.state.tr.insert(pos, [mentionNode, space]);
          tr.setSelection(
            TextSelection.create(
              tr.doc,
              pos + mentionNode.nodeSize + space.nodeSize,
            ),
          );
          view.dispatch(tr.scrollIntoView());
        } catch {
          const tr = view.state.tr
            .replaceSelectionWith(mentionNode)
            .insertText(" ");
          view.dispatch(tr.scrollIntoView());
        }

        view.focus();
        return true;
      },
    },
  });
}

function ViewCapture({
  viewRef,
  onViewReady,
  onViewDisposed,
}: {
  viewRef: React.RefObject<EditorView | null>;
  onViewReady: (view: EditorView) => void;
  onViewDisposed?: (view: EditorView) => void;
}) {
  const callbacksRef = useRef({ onViewReady, onViewDisposed });
  callbacksRef.current = { onViewReady, onViewDisposed };

  useEditorEffect(
    (view) => {
      if (view && viewRef.current !== view) {
        viewRef.current = view;
        callbacksRef.current.onViewReady(view);
      }

      return () => {
        if (viewRef.current === view) {
          viewRef.current = null;
          callbacksRef.current.onViewDisposed?.(view);
        }
      };
    },
    [viewRef],
  );
  return null;
}

const noopCommands: EditorCommands = {
  focus: () => {},
  focusAtStart: () => {},
  focusAtTrailingEmptyLine: () => {},
  focusAtPixelWidth: () => {},
  insertAtStartAndFocus: () => {},
  replaceContent: () => {},
  setSearch: () => {},
  replace: () => {},
};

function EditorCommandsBridge({
  commandsRef,
}: {
  commandsRef: React.RefObject<EditorCommands>;
}) {
  useEditorEffect(
    (view) => {
      if (!view) {
        commandsRef.current = noopCommands;
        return;
      }

      commandsRef.current = {
        focus: () => {
          view.focus();
        },
        focusAtStart: () => {
          view.dispatch(
            view.state.tr.setSelection(Selection.atStart(view.state.doc)),
          );
          view.focus();
        },
        focusAtTrailingEmptyLine: () => {
          focusTrailingEmptyLine(view);
        },
        focusAtPixelWidth: (pixelWidth: number) => {
          const blockStart = Selection.atStart(view.state.doc).from;
          const firstTextNode = view.dom.querySelector(".ProseMirror > *");
          if (firstTextNode) {
            const editorStyle = window.getComputedStyle(firstTextNode);
            const canvas = document.createElement("canvas");
            const ctx = canvas.getContext("2d");
            if (ctx) {
              ctx.font = `${editorStyle.fontWeight} ${editorStyle.fontSize} ${editorStyle.fontFamily}`;
              const firstBlock = view.state.doc.firstChild;
              if (firstBlock && firstBlock.textContent) {
                const text = firstBlock.textContent;
                let charPos = 0;
                for (let i = 0; i <= text.length; i++) {
                  const currentWidth = ctx.measureText(text.slice(0, i)).width;
                  if (currentWidth >= pixelWidth) {
                    charPos = i;
                    break;
                  }
                  charPos = i;
                }
                const targetPos = Math.min(
                  blockStart + charPos,
                  view.state.doc.content.size - 1,
                );
                view.dispatch(
                  view.state.tr.setSelection(
                    TextSelection.create(view.state.doc, targetPos),
                  ),
                );
                view.focus();
                return;
              }
            }
          }

          view.dispatch(
            view.state.tr.setSelection(Selection.atStart(view.state.doc)),
          );
          view.focus();
        },
        insertAtStartAndFocus: (content: string) => {
          if (!content) return;
          const pos = Selection.atStart(view.state.doc).from;
          const tr = view.state.tr.insertText(content, pos);
          tr.setSelection(TextSelection.create(tr.doc, pos));
          view.dispatch(tr);
          view.focus();
        },
        replaceContent: (content: JSONContent) => {
          if (content.type !== "doc") return;

          try {
            const nextDoc = PMNode.fromJSON(schema, content);
            if (nextDoc.eq(view.state.doc)) {
              return;
            }

            view.dispatch(
              view.state.tr.replaceWith(
                0,
                view.state.doc.content.size,
                nextDoc.content,
              ),
            );
          } catch {
            // invalid content
          }
        },
        setSearch: (query: string, caseSensitive: boolean) => {
          const q = new SearchQuery({ search: query, caseSensitive });
          const current = getSearchState(view.state);
          if (current && current.query.eq(q)) return;
          view.dispatch(setSearchState(view.state.tr, q));
        },
        replace: (params: SearchReplaceParams) => {
          const query = new SearchQuery({
            search: params.query,
            replace: params.replacement,
            caseSensitive: params.caseSensitive,
            wholeWord: params.wholeWord,
          });

          view.dispatch(setSearchState(view.state.tr, query));

          if (params.all) {
            searchReplaceAll(view.state, (tr) => view.dispatch(tr));
          } else {
            let result = query.findNext(view.state);
            let idx = 0;
            while (result && idx < params.matchIndex) {
              result = query.findNext(view.state, result.to);
              idx++;
            }
            if (!result) return;
            view.dispatch(
              view.state.tr.setSelection(
                TextSelection.create(view.state.doc, result.from, result.to),
              ),
            );
            searchReplaceCurrent(view.state, (tr) => view.dispatch(tr));
          }
        },
      };

      return () => {
        commandsRef.current = noopCommands;
      };
    },
    [commandsRef],
  );

  return null;
}

export const NoteEditor = forwardRef<NoteEditorRef, NoteEditorProps>(
  function NoteEditor(props, ref) {
    const {
      handleChange,
      onDocumentChange,
      className,
      initialContent,
      resolveAttachment,
      onOpenAttachment,
      mentionConfig,
      placeholderComponent,
      persistentPlaceholderComponent,
      fileHandlerConfig,
      onNavigateToTitle,
      onLinkOpen,
      linkedItemOpenBehavior = "current",
      taskSource,
      extraNodeViews,
      sessionMentionDropConfig,
      showFormatToolbar = true,
      showSlashCommand = true,
      readOnly = false,
      scrollBottomInset = 0,
      onViewReady: onViewReadyProp,
      onViewDisposed,
      syncContentWhenFocused = false,
      enforceTitleHeading = true,
      commentAnchorsEnabled = false,
      onCommentAnchorsEvent,
      onCommentSelection,
      collaboration,
    } = props;

    const commentAnchorsEventRef = useRef(onCommentAnchorsEvent);
    commentAnchorsEventRef.current = onCommentAnchorsEvent;
    const onDocumentChangeRef = useRef(onDocumentChange);
    onDocumentChangeRef.current = onDocumentChange;

    const taskStorage = useTaskStorageOptional();
    const normalizedInitialContent = useMemo(
      () => normalizeTaskContent(initialContent),
      [initialContent],
    );
    const reconciledInitialContent = useMemo(() => {
      if (!normalizedInitialContent) {
        return normalizedInitialContent;
      }

      const hydrated =
        taskSource && taskStorage
          ? (() => {
              const sourceTasks = taskStorage.getTasksForSource(taskSource);
              if (sourceTasks.length === 0) return normalizedInitialContent;
              return hydrateTaskContent({
                content: normalizedInitialContent,
                sourceTasks,
                getTask: taskStorage.getTask,
              });
            })()
          : normalizedInitialContent;

      return ensureImageTrailingParagraphs(hydrated);
    }, [normalizedInitialContent, taskSource, taskStorage]);
    const previousContentRef = useRef<JSONContent | undefined>(
      reconciledInitialContent,
    );
    const viewRef = useRef<EditorView | null>(null);
    const commandsRef = useRef<EditorCommands>(noopCommands);
    const compositionStateRef = useRef<CompositionState>({
      active: false,
      endedAt: 0,
    });

    const syncTasks = useCallback(
      (content: JSONContent) => {
        if (readOnly || !taskSource || !taskStorage) {
          return;
        }

        const previousTasks = new Map(
          taskStorage
            .getTasksForSource(taskSource)
            .map((task) => [task.taskId, task]),
        );
        taskStorage.upsertTasksForSource(
          taskSource,
          extractTasksFromContent(content, taskSource, previousTasks),
        );
      },
      [readOnly, taskSource, taskStorage],
    );

    const flushChange = useCallback(
      ({ doc, content: serializedContent }: PendingDocumentChange) => {
        const content = serializedContent ?? (doc.toJSON() as JSONContent);
        syncTasks(content);
        if (!handleChange) {
          return;
        }

        handleChange(content);
      },
      [handleChange, syncTasks],
    );

    const flushChangeRef = useRef(flushChange);
    flushChangeRef.current = flushChange;
    const flushLatestChange = useCallback(
      (change: PendingDocumentChange) => flushChangeRef.current(change),
      [],
    );
    const onUpdate = useDebounceCallback(
      flushLatestChange,
      CHANGE_FLUSH_DEBOUNCE_MS,
      CHANGE_FLUSH_OPTIONS,
    );
    const onUpdateRef = useRef(onUpdate);
    onUpdateRef.current = onUpdate;
    const notifyDocumentChange = useCallback((doc: PMNode) => {
      const callback = onDocumentChangeRef.current;
      if (!callback) {
        return undefined;
      }

      const content = doc.toJSON() as JSONContent;
      callback(content);
      return content;
    }, []);

    useImperativeHandle(
      ref,
      () => ({
        get view() {
          return viewRef.current;
        },
        get commands() {
          return commandsRef.current;
        },
        flushPendingChanges: () => {
          const view = viewRef.current;
          onUpdate.cancel();
          if (view) flushChangeRef.current({ doc: view.state.doc });
        },
        // A focused editor defers newer stored content until it blurs, so
        // writing its view when nothing is queued could overwrite that content.
        flushQueuedChange: () => {
          onUpdate.flush();
        },
      }),
      [onUpdate],
    );

    const setCompositionActive = useCallback((active: boolean) => {
      compositionStateRef.current = {
        active,
        endedAt: active ? 0 : Date.now(),
      };
    }, []);

    const plugins = useMemo(
      () => [
        reactKeys(),
        createCompositionStatePlugin(setCompositionActive),
        ...(readOnly ? [createReadOnlyPlugin()] : []),
        docChangeListenerPlugin((doc) => {
          const content = notifyDocumentChange(doc);
          onUpdateRef.current({
            doc,
            ...(content ? { content } : {}),
          });
        }, notifyDocumentChange),
        buildInputRules(),
        ...(enforceTitleHeading ? [titleHeadingPlugin()] : []),
        taskIdentityPlugin(),
        ...(collaboration ? collaborationPlugins(collaboration) : []),
        buildKeymap(onNavigateToTitle),
        trailingEmptyLineClickPlugin(),
        ...(collaboration ? [] : [history()]),
        dropCursor(),
        gapCursor(),
        clipboardPlugin(),
        hashtagPlugin(),
        ...(commentAnchorsEnabled
          ? [
              commentAnchorsPlugin({
                onEvent: (event) => commentAnchorsEventRef.current?.(event),
              }),
            ]
          : []),
        imageTrailingParagraphPlugin(),
        searchPlugin(),
        placeholderPlugin(placeholderComponent, persistentPlaceholderComponent),
        clearMarksOnEnterPlugin(),
        clipPastePlugin(),
        autolinkPlugin(),
        linkBoundaryGuardPlugin(),
        ...(onLinkOpen ? [linkOpenPlugin(onLinkOpen)] : []),
        ...(mentionConfig ? [mentionSkipPlugin()] : []),
        ...(sessionMentionDropConfig
          ? [createSessionMentionDropPlugin(sessionMentionDropConfig)]
          : []),
        ...(fileHandlerConfig ? [fileHandlerPlugin(fileHandlerConfig)] : []),
      ],
      [
        placeholderComponent,
        persistentPlaceholderComponent,
        fileHandlerConfig,
        mentionConfig,
        sessionMentionDropConfig,
        onNavigateToTitle,
        onLinkOpen,
        enforceTitleHeading,
        readOnly,
        setCompositionActive,
        commentAnchorsEnabled,
        notifyDocumentChange,
        collaboration,
      ],
    );
    const nodeViews = useMemo(
      () => ({ ...baseNodeViews, ...wrapNodeViewComponents(extraNodeViews) }),
      [extraNodeViews],
    );

    const defaultState = useMemo(() => {
      let doc: PMNode;
      try {
        doc = collaboration
          ? collaborationDoc(collaboration, schema)
          : reconciledInitialContent && reconciledInitialContent.type === "doc"
            ? PMNode.fromJSON(schema, reconciledInitialContent)
            : schema.node("doc", null, [schema.node("paragraph")]);
        if (enforceTitleHeading && !collaboration) {
          doc = normalizeTitleHeadingDoc(doc);
        }
      } catch {
        doc = schema.node("doc", null, [
          enforceTitleHeading
            ? schema.node("heading", { level: 1 })
            : schema.node("paragraph"),
        ]);
      }
      return EditorState.create({ doc, plugins });
    }, [reconciledInitialContent, plugins, enforceTitleHeading, collaboration]);

    useEffect(() => {
      if (collaboration) return;
      let retryTimeout: ReturnType<typeof setTimeout> | undefined;
      let deferredPopup: HTMLElement | undefined;
      let deferredView: EditorView | undefined;

      const syncContent = (event?: FocusEvent) => {
        const popup =
          event?.relatedTarget instanceof Element
            ? event.relatedTarget.closest<HTMLElement>(
                "[data-editor-escape-consumer]",
              )
            : null;
        if (popup) {
          deferredPopup = popup;
          popup.addEventListener("focusout", syncContent, { once: true });
          return;
        }

        const view = viewRef.current;
        if (!view) return;
        if (previousContentRef.current === reconciledInitialContent) return;
        if (
          isSameContent(previousContentRef.current, reconciledInitialContent)
        ) {
          previousContentRef.current = reconciledInitialContent;
          return;
        }

        if (
          !reconciledInitialContent ||
          reconciledInitialContent.type !== "doc"
        ) {
          return;
        }

        if (view.hasFocus() && !syncContentWhenFocused) {
          deferredView = view;
          view.dom.addEventListener("blur", syncContent, { once: true });
          return;
        }

        const currentContent = view.state.doc.toJSON() as JSONContent;
        if (isSameContent(currentContent, reconciledInitialContent)) {
          previousContentRef.current = reconciledInitialContent;
          return;
        }

        const compositionWaitMs = getEditorCompositionWaitMs(
          view,
          compositionStateRef.current,
        );
        if (compositionWaitMs > 0) {
          retryTimeout = setTimeout(syncContent, compositionWaitMs);
          return;
        }

        if (
          !shouldReplaceEditorContent({
            currentContent,
            nextContent: reconciledInitialContent,
            hasFocus: view.hasFocus(),
            isComposing: false,
            syncContentWhenFocused,
          })
        ) {
          return;
        }

        try {
          let doc = PMNode.fromJSON(schema, reconciledInitialContent);
          if (enforceTitleHeading) {
            doc = normalizeTitleHeadingDoc(doc);
          }
          onUpdate.cancel();
          if (readOnly) {
            view.updateState(
              EditorState.create({ doc, plugins: view.state.plugins }),
            );
          } else {
            view.dispatch(
              closeHistory(
                view.state.tr
                  .replaceWith(0, view.state.doc.content.size, doc.content)
                  .setMeta("externalContentSync", true),
              ),
            );
          }
          previousContentRef.current = reconciledInitialContent;
        } catch {
          // invalid content
        }
      };

      syncContent();

      return () => {
        if (retryTimeout) {
          clearTimeout(retryTimeout);
        }
        deferredPopup?.removeEventListener("focusout", syncContent);
        deferredView?.dom.removeEventListener("blur", syncContent);
      };
    }, [
      reconciledInitialContent,
      syncContentWhenFocused,
      enforceTitleHeading,
      readOnly,
      onUpdate,
      collaboration,
    ]);

    const onViewReady = useCallback(
      (view: EditorView) => {
        onViewReadyProp?.(view);
        if (!readOnly && taskSource && taskStorage) {
          syncTasks(view.state.doc.toJSON() as JSONContent);
        }
      },
      [onViewReadyProp, readOnly, syncTasks, taskSource, taskStorage],
    );

    const handleViewDisposed = useCallback(
      (view: EditorView) => {
        onUpdate.flush();
        onUpdate.cancel();
        compositionStateRef.current = {
          active: false,
          endedAt: 0,
        };
        onViewDisposed?.(view);
      },
      [onUpdate, onViewDisposed],
    );

    return (
      <AttachmentEditingContext.Provider value={!readOnly}>
        <AttachmentResolverContext.Provider value={resolveAttachment ?? null}>
          <AttachmentOpenerContext.Provider value={onOpenAttachment ?? null}>
            <LinkedItemOpenBehaviorContext.Provider
              value={linkedItemOpenBehavior}
            >
              <EditorErrorBoundary
                resetKey={
                  taskSource ? `${taskSource.type}:${taskSource.id}` : "note"
                }
              >
                <ProseMirror
                  defaultState={defaultState}
                  nodeViewComponents={nodeViews}
                  editable={() => !readOnly}
                  scrollThreshold={{
                    top: 0,
                    right: 0,
                    bottom: scrollBottomInset,
                    left: 0,
                  }}
                  scrollMargin={{
                    top: 5,
                    right: 5,
                    bottom: scrollBottomInset + 5,
                    left: 5,
                  }}
                  attributes={{
                    spellCheck: "false",
                    autoComplete: "off",
                    autoCorrect: "off",
                    autoCapitalize: "off",
                    role: readOnly ? "document" : "textbox",
                    "aria-readonly": readOnly ? "true" : "false",
                    class: cn([
                      "prosemirror-editor",
                      "note-typography",
                      enforceTitleHeading && "note-title-editor",
                      className,
                    ]),
                  }}
                >
                  <ProseMirrorDoc />
                  <ViewCapture
                    viewRef={viewRef}
                    onViewReady={onViewReady}
                    onViewDisposed={handleViewDisposed}
                  />
                  <EditorCommandsBridge commandsRef={commandsRef} />
                  {((showFormatToolbar && !readOnly) || onCommentSelection) && (
                    <FormatToolbar
                      onComment={onCommentSelection}
                      showFormatting={showFormatToolbar && !readOnly}
                    />
                  )}
                  {showSlashCommand && !readOnly && <SlashCommandMenu />}
                  {mentionConfig && !readOnly && (
                    <MentionSuggestion config={mentionConfig} />
                  )}
                </ProseMirror>
              </EditorErrorBoundary>
            </LinkedItemOpenBehaviorContext.Provider>
          </AttachmentOpenerContext.Provider>
        </AttachmentResolverContext.Provider>
      </AttachmentEditingContext.Provider>
    );
  },
);
