import { Node as PMNode } from "prosemirror-model";
import { describe, expect, test } from "vitest";

import type { JSONContent } from "./index";
import { schema } from "./schema";

describe("note schema", () => {
  // Saved notes fall back to an empty document when deserialization throws,
  // so every node and mark the editor writes must keep loading.
  const fixture: JSONContent = {
    type: "doc",
    content: [
      {
        type: "heading",
        attrs: { level: 1 },
        content: [{ type: "text", text: "Title" }],
      },
      {
        type: "paragraph",
        content: [
          { type: "text", text: "bold", marks: [{ type: "bold" }] },
          { type: "text", text: " italic", marks: [{ type: "italic" }] },
          { type: "text", text: " underline", marks: [{ type: "underline" }] },
          { type: "text", text: " strike", marks: [{ type: "strike" }] },
          { type: "text", text: " code", marks: [{ type: "code" }] },
          { type: "text", text: " mark", marks: [{ type: "highlight" }] },
          {
            type: "text",
            text: " link",
            marks: [{ type: "link", attrs: { href: "https://example.com" } }],
          },
          { type: "hardBreak" },
          { type: "text", text: "after break" },
        ],
      },
      {
        type: "blockquote",
        content: [
          { type: "paragraph", content: [{ type: "text", text: "quote" }] },
        ],
      },
      { type: "codeBlock", content: [{ type: "text", text: "const x = 1;" }] },
      { type: "horizontalRule" },
      {
        type: "bulletList",
        content: [
          {
            type: "listItem",
            content: [
              { type: "paragraph", content: [{ type: "text", text: "one" }] },
            ],
          },
        ],
      },
      {
        type: "orderedList",
        content: [
          {
            type: "listItem",
            content: [
              { type: "paragraph", content: [{ type: "text", text: "two" }] },
            ],
          },
        ],
      },
      {
        type: "taskList",
        content: [
          {
            type: "taskItem",
            attrs: { checked: true },
            content: [
              { type: "paragraph", content: [{ type: "text", text: "done" }] },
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
                type: "tableHeader",
                content: [
                  { type: "paragraph", content: [{ type: "text", text: "h" }] },
                ],
              },
            ],
          },
          {
            type: "tableRow",
            content: [
              {
                type: "tableCell",
                content: [
                  { type: "paragraph", content: [{ type: "text", text: "c" }] },
                ],
              },
            ],
          },
        ],
      },
      {
        type: "paragraph",
        content: [
          {
            type: "image",
            attrs: { src: "https://example.com/a.png", alt: "alt" },
          },
        ],
      },
      {
        type: "fileAttachment",
        attrs: { name: "doc.pdf", src: "asset://localhost/doc.pdf" },
      },
    ],
  };

  test("loads a document using every node and mark", () => {
    expect(() => PMNode.fromJSON(schema, fixture)).not.toThrow();
  });
});
