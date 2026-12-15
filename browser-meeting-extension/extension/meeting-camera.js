(function installAnarlogMeetingCamera(global) {
  "use strict";
  if (global.anarlogMeetingCamera) return;

  const MEET = {
    leave: 'button[aria-label="Leave call"]',
    moreOptions: 'button[aria-label="More options"]',
    menuItem: '[role="menuitem"]',
    dialog: '[role="dialog"]',
    tab: '[role="tab"]',
    picker:
      '[role="combobox"][aria-label^="Camera" i], [aria-haspopup="listbox"][aria-label^="Camera" i], [role="button"][aria-label^="Camera" i]',
    option: '[role="option"], [role="menuitemradio"]',
    close: 'button[aria-label="Close dialog"], button[aria-label="Close"]',
  };

  const JOIN_LIMIT_MS = 10 * 60_000;
  const SETTLE_MS = 2_000;
  const STEP_MS = 5_000;
  const triedKey = () => `anarlog-meeting-camera:${global.location.pathname}`;

  const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
  async function waitFor(find, limit, every = 200) {
    const until = Date.now() + limit;
    for (;;) {
      const found = find();
      if (found) return found;
      if (Date.now() >= until) return null;
      await sleep(every);
    }
  }
  const visible = (element) =>
    element && !element.closest("[aria-hidden='true'],[hidden]");
  const textOf = (element) =>
    (element.textContent || "").replace(/\s+/g, " ").trim();
  const named = (selector, name, root = document) =>
    [...root.querySelectorAll(selector)].find(
      (element) =>
        visible(element) &&
        (textOf(element) === name ||
          (element.getAttribute("aria-label") || "").trim() === name),
    ) || null;
  const dialog = () =>
    [...document.querySelectorAll(MEET.dialog)].find(visible) || null;
  const picker = () => {
    const open = dialog();
    const found = open && open.querySelector(MEET.picker);
    return visible(found) ? found : null;
  };
  const shownCamera = (element) =>
    (element.getAttribute("aria-label") || "")
      .replace(/^camera\s*:?\s*/i, "")
      .trim() || textOf(element);
  const isChosen = (option) =>
    option.getAttribute("aria-selected") === "true" ||
    option.getAttribute("aria-checked") === "true";

  async function openSettings() {
    const more = document.querySelector(MEET.moreOptions);
    if (!visible(more)) return false;
    more.click();
    const item = await waitFor(() => named(MEET.menuItem, "Settings"), STEP_MS);
    if (!item) return false;
    item.click();
    if (!(await waitFor(dialog, STEP_MS))) return false;
    const video = await waitFor(
      () => named(MEET.tab, "Video", dialog() || document),
      STEP_MS,
    );
    if (video) video.click();
    return true;
  }

  function closeSettings() {
    const open = dialog();
    const close = open && open.querySelector(MEET.close);
    if (close) close.click();
    else
      document.dispatchEvent(
        new KeyboardEvent("keydown", {
          key: "Escape",
          code: "Escape",
          keyCode: 27,
          bubbles: true,
        }),
      );
  }

  async function choose(name, live) {
    const control = await waitFor(picker, STEP_MS);
    if (!control) return "picker_unavailable";
    if (shownCamera(control) === name) return "already_using";
    control.click();
    const option = await waitFor(() => named(MEET.option, name), STEP_MS);
    if (!option) {
      control.click();
      return "camera_missing";
    }
    if (isChosen(option)) return "already_using";
    if (!live()) {
      control.click();
      return "cancelled";
    }
    option.click();
    const took = await waitFor(() => {
      const now = picker();
      return now && shownCamera(now) === name ? true : null;
    }, STEP_MS);
    return took ? "switched" : "unconfirmed";
  }

  let current = 0;
  function cancel() {
    current += 1;
  }

  async function select(name) {
    if (typeof name !== "string" || !name.trim()) return "unconfirmed";
    const run = ++current;
    const live = () => run === current;
    if (global.sessionStorage.getItem(triedKey())) {
      if (document.querySelector(MEET.leave)) return "already_tried";
      global.sessionStorage.removeItem(triedKey());
    }
    if (
      !(await waitFor(
        () => !live() || document.querySelector(MEET.leave),
        JOIN_LIMIT_MS,
        1_000,
      ))
    )
      return "not_in_call";
    await sleep(SETTLE_MS);
    if (!live()) return "cancelled";
    global.sessionStorage.setItem(triedKey(), String(Date.now()));
    if (!(await openSettings())) {
      if (dialog()) closeSettings();
      return "picker_unavailable";
    }
    try {
      return await choose(name.trim(), live);
    } finally {
      closeSettings();
    }
  }

  global.anarlogMeetingCamera = {
    MEET,
    select,
    cancel,
    timing: { SETTLE_MS, STEP_MS },
  };
})(globalThis);
