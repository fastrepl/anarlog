import { createElement as h } from "react";

export const SHARED_NOTE_FOOTER_CTA_URL =
  "https://anarlog.so/download/?utm_source=shared_note&utm_medium=referral&utm_campaign=shared_note_cta";

export function SharedNoteFooter({
  buttonClassName,
}: {
  buttonClassName: string;
}) {
  return h(
    "footer",
    {
      className:
        "surface border-color-subtle mt-8 flex flex-col items-start gap-4 rounded-2xl border px-4 py-4 sm:flex-row sm:items-center sm:justify-between sm:gap-5 sm:px-5",
    },
    h(
      "p",
      { className: "text-color text-sm" },
      "Made with Anarlog, free and open source.",
    ),
    h(
      "a",
      { className: buttonClassName, href: SHARED_NOTE_FOOTER_CTA_URL },
      "Get Anarlog",
    ),
  );
}
