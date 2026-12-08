import assert from "node:assert/strict";
import test from "node:test";
import { createElement as h } from "react";
import { renderToStaticMarkup } from "react-dom/server";

import { SharedNoteFooter } from "./shared-note-footer.ts";

test("shared-note footer links to the download page with shared-note attribution", () => {
  const html = renderToStaticMarkup(
    h(SharedNoteFooter, { buttonClassName: "button" }),
  );

  assert.match(
    html,
    /<footer[^>]*>.*Made with Anarlog, free and open source\./,
  );
  assert.match(
    html,
    /<a class="button" href="https:\/\/anarlog\.so\/download\/\?utm_source=shared_note&amp;utm_medium=referral&amp;utm_campaign=shared_note_cta">Get Anarlog<\/a>/,
  );
});
