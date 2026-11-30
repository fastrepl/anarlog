// @vitest-environment jsdom

import {
  act,
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import { redo, undo } from "prosemirror-history";
import { Node as PMNode } from "prosemirror-model";
import { EditorState, TextSelection } from "prosemirror-state";
import type { EditorView } from "prosemirror-view";
import { createElement, createRef } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { JSONContent, NoteEditorRef } from "./index";
import {
  createReadOnlyPlugin,
  getEditorCompositionWaitMs,
  NoteEditor,
  shouldReplaceEditorContent,
} from "./index";
import { schema } from "./schema";

const baseDoc: JSONContent = {
  type: "doc",
  content: [{ type: "paragraph", content: [{ type: "text", text: "old" }] }],
};

const nextDoc: JSONContent = {
  type: "doc",
  content: [{ type: "paragraph", content: [{ type: "text", text: "new" }] }],
};

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.useRealTimers();
});

describe("shouldReplaceEditorContent", () => {
  it("does not replace content while IME composition is active", () => {
    expect(
      shouldReplaceEditorContent({
        currentContent: baseDoc,
        nextContent: nextDoc,
        hasFocus: true,
        isComposing: true,
        syncContentWhenFocused: true,
      }),
    ).toBe(false);
  });

  it("allows focused content sync after composition ends when enabled", () => {
    expect(
      shouldReplaceEditorContent({
        currentContent: baseDoc,
        nextContent: nextDoc,
        hasFocus: true,
        isComposing: false,
        syncContentWhenFocused: true,
      }),
    ).toBe(true);
  });
});

describe("getEditorCompositionWaitMs", () => {
  it("waits through active IME composition", () => {
    expect(
      getEditorCompositionWaitMs(
        { composing: false },
        { active: true, endedAt: 0 },
      ),
    ).toBe(500);
  });

  it("returns the remaining post-composition grace window", () => {
    vi.useFakeTimers();
    vi.setSystemTime(1000);

    expect(
      getEditorCompositionWaitMs(
        { composing: false },
        { active: false, endedAt: 600 },
      ),
    ).toBe(100);
  });

  it("returns zero after the post-composition grace window", () => {
    vi.useFakeTimers();
    vi.setSystemTime(1000);

    expect(
      getEditorCompositionWaitMs(
        { composing: false },
        { active: false, endedAt: 499 },
      ),
    ).toBe(0);
  });

  it("returns zero for a reset inactive composition state", () => {
    expect(
      getEditorCompositionWaitMs(
        { composing: false },
        { active: false, endedAt: 0 },
      ),
    ).toBe(0);
  });
});

describe("createReadOnlyPlugin", () => {
  it("rejects document changes while allowing selection changes", () => {
    const plugin = createReadOnlyPlugin();
    const state = EditorState.create({
      schema,
      doc: schema.node("doc", null, [
        schema.node("paragraph", null, [schema.text("shared")]),
      ]),
      plugins: [plugin],
    });

    expect(
      state.applyTransaction(state.tr.insertText("blocked")).transactions,
    ).toHaveLength(0);

    const selection = TextSelection.create(state.doc, 2);
    expect(
      state.applyTransaction(state.tr.setSelection(selection)).transactions,
    ).toHaveLength(1);
  });

  it("wires the editor surface to reject document changes", async () => {
    let view: EditorView | null = null;
    const handleChange = vi.fn();
    const rendered = render(
      createElement(NoteEditor, {
        initialContent: {
          type: "doc",
          content: [
            {
              type: "paragraph",
              content: [{ type: "text", text: "shared" }],
            },
          ],
        },
        handleChange,
        onViewReady: (nextView) => {
          view = nextView;
        },
        readOnly: true,
      }),
    );

    await waitFor(() => expect(view).not.toBeNull());
    const surface = rendered.getByRole("document");
    expect(surface.getAttribute("contenteditable")).toBe("false");
    expect(surface.getAttribute("aria-readonly")).toBe("true");

    act(() => {
      view?.dispatch(view.state.tr.insertText("blocked", 2));
    });

    expect(view?.state.doc.textContent).toBe("shared");
    expect(handleChange).not.toHaveBeenCalled();
  });

  it("shows a comment-only selection toolbar in read-only documents", async () => {
    let view: EditorView | null = null;
    const onCommentSelection = vi.fn();
    render(
      createElement(NoteEditor, {
        initialContent: {
          type: "doc",
          content: [
            {
              type: "paragraph",
              content: [{ type: "text", text: "shared" }],
            },
          ],
        },
        onCommentSelection,
        onViewReady: (nextView) => {
          view = nextView;
        },
        readOnly: true,
      }),
    );

    await waitFor(() => expect(view).not.toBeNull());
    vi.spyOn(view!, "coordsAtPos").mockReturnValue({
      bottom: 20,
      left: 0,
      right: 40,
      top: 0,
    });
    act(() => {
      view?.dispatch(
        view.state.tr.setSelection(TextSelection.create(view.state.doc, 1, 4)),
      );
    });

    const commentButton = await screen.findByRole("button", {
      name: "Comment",
    });
    expect(screen.getByRole("toolbar").querySelectorAll("button")).toHaveLength(
      1,
    );
    fireEvent.click(commentButton);

    expect(onCommentSelection).toHaveBeenCalledOnce();
  });

  it("hides the format toolbar during IME composition", async () => {
    let view: EditorView | null = null;
    render(
      createElement(NoteEditor, {
        initialContent: {
          type: "doc",
          content: [
            {
              type: "heading",
              attrs: { level: 1 },
              content: [{ type: "text", text: "t" }],
            },
            {
              type: "paragraph",
              content: [{ type: "text", text: "compose" }],
            },
          ],
        },
        onViewReady: (nextView) => {
          view = nextView;
        },
      }),
    );

    await waitFor(() => expect(view).not.toBeNull());
    vi.spyOn(view!, "coordsAtPos").mockReturnValue({
      bottom: 20,
      left: 0,
      right: 40,
      top: 0,
    });

    // An IME makes the DOM selection cover the composing text; the state
    // selection follows it, but that range is not a user selection.
    fireEvent.compositionStart(view!.dom);
    act(() => {
      view?.dispatch(
        view.state.tr.setSelection(TextSelection.create(view.state.doc, 5, 9)),
      );
    });
    expect(screen.queryByRole("toolbar")).toBeNull();

    // The composition ends and an unrelated transaction arrives before
    // ProseMirror applies the final caret; keeping the provisional range
    // means it must not release the gate.
    fireEvent.compositionEnd(view!.dom);
    act(() => {
      view?.dispatch(view.state.tr.setMeta("meta-only", true));
    });
    expect(screen.queryByRole("toolbar")).toBeNull();

    // The settle update collapses the selection to a caret, so the gate
    // releases but the toolbar still has no real selection to show for.
    act(() => {
      view?.dispatch(
        view.state.tr.setSelection(TextSelection.create(view.state.doc, 6)),
      );
    });
    expect(screen.queryByRole("toolbar")).toBeNull();

    // A real selection after composition still opens the toolbar.
    act(() => {
      view?.dispatch(
        view.state.tr.setSelection(TextSelection.create(view.state.doc, 5, 9)),
      );
    });
    await screen.findByRole("toolbar");

    // If the settle leaves the provisional range in place and no selection
    // change ever arrives, the gate still must not hold forever: after
    // ProseMirror's settle window the same range counts as a real
    // selection. Return to a caret first so the stale jsdom DOM selection
    // cannot reconcile the previous range into a deletion.
    act(() => {
      view?.dispatch(
        view.state.tr.setSelection(TextSelection.create(view.state.doc, 6)),
      );
    });
    fireEvent.compositionStart(view!.dom);
    act(() => {
      view?.dispatch(
        view.state.tr.setSelection(TextSelection.create(view.state.doc, 5, 9)),
      );
    });
    fireEvent.compositionEnd(view!.dom);
    expect(screen.queryByRole("toolbar")).toBeNull();
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 100));
    });
    await screen.findByRole("toolbar");

    // A composition that starts inside the settle window must not be
    // released by the previous composition's pending timer.
    act(() => {
      view?.dispatch(
        view.state.tr.setSelection(TextSelection.create(view.state.doc, 6)),
      );
    });
    fireEvent.compositionStart(view!.dom);
    fireEvent.compositionEnd(view!.dom);
    fireEvent.compositionStart(view!.dom);
    act(() => {
      view?.dispatch(
        view.state.tr.setSelection(TextSelection.create(view.state.doc, 5, 9)),
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 100));
    });
    expect(screen.queryByRole("toolbar")).toBeNull();

    fireEvent.compositionEnd(view!.dom);
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 100));
    });
    await screen.findByRole("toolbar");
  });

  it("hides attachment mutation controls in read-only documents", async () => {
    const rendered = render(
      createElement(NoteEditor, {
        initialContent: {
          type: "doc",
          content: [
            {
              type: "image",
              attrs: { src: "https://example.com/image.png" },
            },
            {
              type: "fileAttachment",
              attrs: {
                name: "notes.pdf",
                mimeType: "application/pdf",
                src: "https://example.com/notes.pdf",
                path: "https://example.com/notes.pdf",
              },
            },
          ],
        },
        readOnly: true,
      }),
    );

    await waitFor(() => expect(rendered.getByText("notes.pdf")).not.toBeNull());
    expect(
      rendered.queryByRole("button", { name: "Resize image from left" }),
    ).toBeNull();
    expect(
      rendered.queryByRole("button", { name: "Resize image from right" }),
    ).toBeNull();
    expect(
      rendered.queryByRole("button", { name: "Remove attachment" }),
    ).toBeNull();
  });
});

describe("browser-safe editor controls", () => {
  it("keeps newly typed lines above a floating composer", async () => {
    const ref = createRef<NoteEditorRef>();
    const scroller = document.createElement("div");
    scroller.style.position = "fixed";
    document.body.appendChild(scroller);
    const rendered = render(
      createElement(NoteEditor, {
        ref,
        initialContent: baseDoc,
        enforceTitleHeading: false,
        scrollBottomInset: 80,
      }),
      { container: scroller },
    );
    await waitFor(() => expect(ref.current?.view).not.toBeNull());
    const view = ref.current!.view!;

    vi.spyOn(HTMLElement.prototype, "clientHeight", "get").mockImplementation(
      function () {
        return this === scroller ? 600 : 1200;
      },
    );
    vi.spyOn(HTMLElement.prototype, "offsetHeight", "get").mockImplementation(
      function () {
        return this === scroller ? 600 : 1200;
      },
    );
    vi.spyOn(HTMLElement.prototype, "clientWidth", "get").mockReturnValue(800);
    vi.spyOn(HTMLElement.prototype, "offsetWidth", "get").mockReturnValue(800);
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(
      function () {
        return new DOMRect(0, 0, 800, this === scroller ? 600 : 1200);
      },
    );
    vi.spyOn(view, "coordsAtPos").mockImplementation(() => {
      const bottom =
        540 + (view.state.doc.childCount - 1) * 28 - scroller.scrollTop;
      return { top: bottom - 20, bottom, left: 12, right: 12 };
    });
    act(() => {
      view.focus();
      view.dispatch(
        view.state.tr.setSelection(TextSelection.atEnd(view.state.doc)),
      );
    });

    for (let line = 0; line < 5; line++) {
      act(() => {
        view.dispatch(
          view.state.tr
            .split(view.state.selection.head)
            .insertText("new line")
            .scrollIntoView(),
        );
      });
      expect(
        view.coordsAtPos(view.state.selection.head).bottom,
      ).toBeLessThanOrEqual(520);
    }
    rendered.unmount();
    scroller.remove();
  });

  it("reports document changes before debounced persistence", async () => {
    const ref = createRef<NoteEditorRef>();
    const handleChange = vi.fn();
    const onDocumentChange = vi.fn();
    render(
      createElement(NoteEditor, {
        ref,
        initialContent: baseDoc,
        handleChange,
        onDocumentChange,
        enforceTitleHeading: false,
      }),
    );

    await waitFor(() => expect(ref.current?.view).not.toBeNull());

    act(() => {
      const view = ref.current?.view;
      view?.dispatch(view.state.tr.insertText("!", 4));
    });

    expect(onDocumentChange).toHaveBeenCalledOnce();
    expect(onDocumentChange.mock.calls[0]?.[0]).toMatchObject({
      type: "doc",
      content: [
        {
          type: "paragraph",
          content: [{ type: "text", text: "old!" }],
        },
      ],
    });
    expect(handleChange).not.toHaveBeenCalled();
  });

  it("defers serialization when no immediate listener is registered", async () => {
    const ref = createRef<NoteEditorRef>();
    const handleChange = vi.fn();
    render(
      createElement(NoteEditor, {
        ref,
        initialContent: baseDoc,
        handleChange,
        enforceTitleHeading: false,
      }),
    );
    await waitFor(() => expect(ref.current?.view).not.toBeNull());
    vi.useFakeTimers();
    const toJSON = vi.spyOn(PMNode.prototype, "toJSON");

    act(() => {
      const view = ref.current?.view;
      view?.dispatch(view.state.tr.insertText("!", 4));
    });

    expect(toJSON).not.toHaveBeenCalled();
    await act(() => vi.advanceTimersByTimeAsync(500));
    expect(
      toJSON.mock.instances.filter((node) => node.type.name === "doc"),
    ).toHaveLength(1);
    expect(handleChange).toHaveBeenCalledOnce();
    toJSON.mockRestore();
  });

  it("defers external content until focus leaves the editor", async () => {
    const ref = createRef<NoteEditorRef>();
    const props = {
      ref,
      handleChange: vi.fn(),
      enforceTitleHeading: false,
    };
    const rendered = render(
      createElement(NoteEditor, {
        ...props,
        initialContent: baseDoc,
      }),
    );
    await waitFor(() => expect(ref.current?.view).not.toBeNull());
    act(() => ref.current?.view?.focus());
    expect(ref.current?.view?.hasFocus()).toBe(true);
    const toJSON = vi.spyOn(PMNode.prototype, "toJSON");

    rendered.rerender(
      createElement(NoteEditor, {
        ...props,
        initialContent: nextDoc,
      }),
    );

    expect(ref.current?.view?.state.doc.textContent).toBe("old");
    expect(toJSON).not.toHaveBeenCalled();

    act(() => ref.current?.view?.dom.blur());

    expect(ref.current?.view?.state.doc.textContent).toBe("new");
    toJSON.mockRestore();
  });

  it("preserves undo history across external edits without persisting the sync", async () => {
    vi.useFakeTimers();
    const ref = createRef<NoteEditorRef>();
    const handleChange = vi.fn();
    const props = { ref, handleChange, enforceTitleHeading: false };
    const rendered = render(
      createElement(NoteEditor, { ...props, initialContent: baseDoc }),
    );
    const view = ref.current!.view!;
    act(() => view.dispatch(view.state.tr.insertText("!", 4)));
    await act(() => vi.advanceTimersByTimeAsync(500));
    handleChange.mockClear();

    rendered.rerender(
      createElement(NoteEditor, { ...props, initialContent: nextDoc }),
    );
    expect(view.state.doc.textContent).toBe("new");
    await act(() => vi.advanceTimersByTimeAsync(500));
    expect(handleChange).not.toHaveBeenCalled();

    act(() => view.dispatch(view.state.tr.insertText("?", 4)));
    act(() => {
      expect(undo(view.state, view.dispatch)).toBe(true);
    });
    expect(view.state.doc.textContent).toBe("new");
    act(() => {
      expect(undo(view.state, view.dispatch)).toBe(true);
    });
    expect(view.state.doc.textContent).toBe("old!");
    await act(() => vi.advanceTimersByTimeAsync(500));
    expect(handleChange).toHaveBeenLastCalledWith(view.state.doc.toJSON());
    act(() => {
      expect(undo(view.state, view.dispatch)).toBe(true);
    });
    expect(view.state.doc.textContent).toBe("old");
    act(() => {
      expect(redo(view.state, view.dispatch)).toBe(true);
    });
    act(() => {
      expect(redo(view.state, view.dispatch)).toBe(true);
    });
    expect(view.state.doc.textContent).toBe("new");
  });

  it("reports the normalized synced document without persisting appended transactions", async () => {
    vi.useFakeTimers();
    const ref = createRef<NoteEditorRef>();
    const handleChange = vi.fn();
    const onDocumentChange = vi.fn();
    const props = {
      ref,
      handleChange,
      onDocumentChange,
      enforceTitleHeading: false,
    };
    const rendered = render(
      createElement(NoteEditor, { ...props, initialContent: baseDoc }),
    );
    const view = ref.current!.view!;

    const incoming: JSONContent = {
      type: "doc",
      content: [
        {
          type: "paragraph",
          content: [{ type: "text", text: "https://example.com" }],
        },
      ],
    };
    rendered.rerender(
      createElement(NoteEditor, {
        ...props,
        initialContent: incoming,
      }),
    );

    expect(view.state.doc.firstChild?.firstChild?.marks).toEqual([
      expect.objectContaining({ type: schema.marks.link }),
    ]);
    expect(onDocumentChange).toHaveBeenCalledExactlyOnceWith(
      view.state.doc.toJSON(),
    );
    await act(() => vi.advanceTimersByTimeAsync(500));
    expect(handleChange).not.toHaveBeenCalled();

    rendered.rerender(
      createElement(NoteEditor, {
        ...props,
        initialContent: structuredClone(incoming),
      }),
    );
    expect(onDocumentChange).toHaveBeenCalledOnce();

    act(() => view.dispatch(view.state.tr.insertText(" more", 20)));
    await act(() => vi.advanceTimersByTimeAsync(500));
    expect(handleChange).toHaveBeenLastCalledWith(view.state.doc.toJSON());
    act(() => {
      expect(undo(view.state, view.dispatch)).toBe(true);
    });
    expect(view.state.doc.textContent).toBe("https://example.com");
    expect(view.state.doc.firstChild?.firstChild?.marks).toHaveLength(1);
    act(() => {
      expect(undo(view.state, view.dispatch)).toBe(true);
    });
    expect(view.state.doc.textContent).toBe("old");
  });

  it("keeps external content deferred while focus is in editor popups", async () => {
    const ref = createRef<NoteEditorRef>();
    const props = {
      ref,
      handleChange: vi.fn(),
      enforceTitleHeading: false,
    };
    const rendered = render(
      createElement(NoteEditor, {
        ...props,
        initialContent: baseDoc,
      }),
    );
    await waitFor(() => expect(ref.current?.view).not.toBeNull());
    act(() => ref.current?.view?.focus());

    rendered.rerender(
      createElement(NoteEditor, {
        ...props,
        initialContent: nextDoc,
      }),
    );

    const popup = document.createElement("div");
    popup.dataset.editorEscapeConsumer = "";
    const popupButton = document.createElement("button");
    popup.append(popupButton);
    document.body.append(popup);

    act(() => popupButton.focus());
    expect(ref.current?.view?.state.doc.textContent).toBe("old");

    act(() => popupButton.blur());
    expect(ref.current?.view?.state.doc.textContent).toBe("new");
    popup.remove();
  });

  it("flushes the current document through the change handler immediately", async () => {
    const ref = createRef<NoteEditorRef>();
    const handleChange = vi.fn();
    render(
      createElement(NoteEditor, {
        ref,
        initialContent: baseDoc,
        handleChange,
        enforceTitleHeading: false,
      }),
    );

    await waitFor(() => expect(ref.current?.view).not.toBeNull());

    act(() => ref.current?.flushPendingChanges());

    expect(handleChange).toHaveBeenCalledOnce();
    expect(handleChange).toHaveBeenCalledWith(baseDoc);
  });

  it("flushes only a queued local edit, never a focused editor's deferred older view", async () => {
    const ref = createRef<NoteEditorRef>();
    const handleChange = vi.fn();
    const props = { ref, handleChange, enforceTitleHeading: false };
    const rendered = render(
      createElement(NoteEditor, { ...props, initialContent: baseDoc }),
    );
    await waitFor(() => expect(ref.current?.view).not.toBeNull());
    act(() => ref.current?.view?.focus());
    // Newer stored content waits for blur, and nothing local is queued.
    rendered.rerender(
      createElement(NoteEditor, { ...props, initialContent: nextDoc }),
    );

    act(() => ref.current?.flushQueuedChange());
    expect(handleChange).not.toHaveBeenCalled();

    act(() => {
      const view = ref.current?.view;
      view?.dispatch(view.state.tr.insertText("!", 4));
    });
    act(() => ref.current?.flushQueuedChange());
    expect(handleChange).toHaveBeenCalledOnce();
    expect(handleChange).toHaveBeenCalledWith({
      type: "doc",
      content: [
        { type: "paragraph", content: [{ type: "text", text: "old!" }] },
      ],
    });
  });

  it("persists during uninterrupted typing instead of waiting for a pause", async () => {
    const ref = createRef<NoteEditorRef>();
    const handleChange = vi.fn();
    render(
      createElement(NoteEditor, {
        ref,
        initialContent: baseDoc,
        handleChange,
        enforceTitleHeading: false,
      }),
    );
    await waitFor(() => expect(ref.current?.view).not.toBeNull());
    vi.useFakeTimers();

    // Keystrokes arrive faster than the debounce delay for 25s, so the
    // trailing edge never fires and only maxWait can force a write.
    for (let keystroke = 0; keystroke < 100; keystroke++) {
      act(() => {
        const view = ref.current?.view;
        view?.dispatch(view.state.tr.insertText("a", 4));
      });
      await act(() => vi.advanceTimersByTimeAsync(250));
    }

    expect(handleChange).toHaveBeenCalled();
  });

  it("cancels the original debounce after callback-changing rerenders", async () => {
    const ref = createRef<NoteEditorRef>();
    const handleChange = vi.fn();
    const props = {
      ref,
      initialContent: baseDoc,
      handleChange,
      enforceTitleHeading: false,
    };
    const rendered = render(
      createElement(NoteEditor, {
        ...props,
        taskSource: { type: "session_raw_note", id: "session-1" },
      }),
    );
    await waitFor(() => expect(ref.current?.view).not.toBeNull());
    vi.useFakeTimers();

    act(() => {
      const view = ref.current?.view;
      view?.dispatch(view.state.tr.insertText(" first", 4));
    });
    rendered.rerender(
      createElement(NoteEditor, {
        ...props,
        taskSource: { type: "session_raw_note", id: "session-1" },
      }),
    );
    act(() => {
      const view = ref.current?.view;
      view?.dispatch(view.state.tr.insertText(" second", 4));
    });
    const currentBody = ref.current?.view?.state.doc.toJSON();

    act(() => ref.current?.flushPendingChanges());
    await act(() => vi.advanceTimersByTimeAsync(500));

    expect(handleChange).toHaveBeenCalledOnce();
    expect(handleChange).toHaveBeenCalledWith(currentBody);
  });

  it("flushes a pending change before disposing the editor", async () => {
    const ref = createRef<NoteEditorRef>();
    const events: string[] = [];
    const handleChange = vi.fn(() => events.push("persist"));
    const onViewDisposed = vi.fn(() => events.push("dispose"));
    const rendered = render(
      createElement(NoteEditor, {
        ref,
        initialContent: baseDoc,
        handleChange,
        onViewDisposed,
        enforceTitleHeading: false,
      }),
    );
    await waitFor(() => expect(ref.current?.view).not.toBeNull());
    vi.useFakeTimers();

    act(() => {
      const view = ref.current?.view;
      view?.dispatch(view.state.tr.insertText(" pending", 4));
    });
    const pendingBody = ref.current?.view?.state.doc.toJSON();

    act(() => rendered.unmount());

    expect(handleChange).toHaveBeenCalledOnce();
    expect(handleChange).toHaveBeenCalledWith(pendingBody);
    expect(onViewDisposed).toHaveBeenCalledOnce();
    expect(events).toEqual(["persist", "dispose"]);

    await act(() => vi.advanceTimersByTimeAsync(500));
    expect(handleChange).toHaveBeenCalledOnce();
  });

  it("does not persist an unchanged document when disposing the editor", async () => {
    const ref = createRef<NoteEditorRef>();
    const handleChange = vi.fn();
    const rendered = render(
      createElement(NoteEditor, {
        ref,
        initialContent: baseDoc,
        handleChange,
        enforceTitleHeading: false,
      }),
    );
    await waitFor(() => expect(ref.current?.view).not.toBeNull());

    act(() => rendered.unmount());

    expect(handleChange).not.toHaveBeenCalled();
  });

  it("does not mount the slash command surface when disabled", async () => {
    let view: EditorView | null = null;
    const rendered = render(
      createElement(NoteEditor, {
        initialContent: {
          type: "doc",
          content: [
            {
              type: "heading",
              attrs: { level: 1 },
              content: [{ type: "text", text: "Title" }],
            },
            {
              type: "paragraph",
              content: [{ type: "text", text: "/" }],
            },
          ],
        },
        onViewReady: (nextView) => {
          view = nextView;
        },
        showSlashCommand: false,
      }),
    );

    await waitFor(() => expect(view).not.toBeNull());
    act(() => {
      if (!view) return;
      view.dispatch(
        view.state.tr.setSelection(TextSelection.create(view.state.doc, 9)),
      );
    });

    expect(rendered.queryByText("Commands")).toBeNull();
  });
});

it("keeps a pasted YouTube Shorts URL visible and editable instead of replacing it with a blank clip", async () => {
  let view: EditorView | null = null;
  const url = "https://www.youtube.com/shorts/515J0QD9p6w";
  render(
    createElement(NoteEditor, {
      initialContent: { type: "doc", content: [{ type: "paragraph" }] },
      onViewReady: (nextView) => {
        view = nextView;
      },
    }),
  );
  await waitFor(() => expect(view).not.toBeNull());
  act(() => {
    const event = new Event("paste") as ClipboardEvent;
    Object.defineProperty(event, "clipboardData", {
      value: {
        getData: (type: string) => (type === "text/plain" ? url : ""),
      },
    });
    view!.pasteText(url, event);
  });
  expect(view!.state.doc.textContent).toBe(url);
  expect(screen.getByRole("link", { name: url }).getAttribute("href")).toBe(
    url,
  );
});

it("shows a link when reopening an existing YouTube clip", async () => {
  const src = "https://www.youtube.com/embed/515J0QD9p6w";
  render(
    createElement(NoteEditor, {
      initialContent: {
        type: "doc",
        content: [{ type: "clip", attrs: { src } }],
      },
    }),
  );
  const link = await screen.findByRole("link", { name: src });
  expect(link.getAttribute("href")).toBe(src);
});

it("opens file attachments via onOpenAttachment or falls back to window.open for https URLs", async () => {
  const openSpy = vi.spyOn(window, "open").mockImplementation(() => null);
  const onOpenAttachment = vi.fn();
  const originalElementFromPoint = document.elementFromPoint;
  document.elementFromPoint = () => null;

  const fileDoc = (path: string, src = path): JSONContent => ({
    type: "doc",
    content: [
      {
        type: "fileAttachment",
        attrs: {
          name: "report.pdf",
          mimeType: "application/pdf",
          src,
          path,
        },
      },
    ],
  });

  try {
    const withOpener = render(
      createElement(NoteEditor, {
        initialContent: fileDoc("/tmp/report.pdf", "asset://report.pdf"),
        onOpenAttachment,
      }),
    );
    const customOpenButton = await withOpener.findByTitle("Open file");
    fireEvent.mouseDown(customOpenButton);
    expect(onOpenAttachment).toHaveBeenCalledExactlyOnceWith("/tmp/report.pdf");
    expect(openSpy).not.toHaveBeenCalled();
    withOpener.unmount();

    const httpsFallback = render(
      createElement(NoteEditor, {
        initialContent: fileDoc("https://example.com/report.pdf"),
      }),
    );
    const httpsOpenButton = await httpsFallback.findByTitle("Open file");
    fireEvent.mouseDown(httpsOpenButton);
    expect(openSpy).toHaveBeenCalledExactlyOnceWith(
      "https://example.com/report.pdf",
      "_blank",
      "noopener,noreferrer",
    );
    httpsFallback.unmount();

    openSpy.mockClear();
    const localWithoutOpener = render(
      createElement(NoteEditor, {
        initialContent: fileDoc("/tmp/report.pdf", "asset://report.pdf"),
      }),
    );
    const localOpenButton = await localWithoutOpener.findByTitle("Open file");
    fireEvent.mouseDown(localOpenButton);
    expect(openSpy).not.toHaveBeenCalled();
  } finally {
    document.elementFromPoint = originalElementFromPoint;
  }
});
