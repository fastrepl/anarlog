(function installAnarlogMeetingChat(global) {
  "use strict";
  if (global.anarlogMeetingChat) return;

  const MEET = {
    leave: 'button[aria-label="Leave call"]',
    input:
      'textarea[aria-label^="Send a message" i], textarea[placeholder^="Send a message" i]',
    openChat:
      'button[aria-label^="Chat with everyone" i], button[aria-label="Chat" i]',
    send: 'button[aria-label="Send a message" i], button[aria-label="Send" i]',
  };

  const JOIN_LIMIT_MS = 10 * 60_000;
  const SETTLE_MS = 3_000;
  const STEP_MS = 5_000;
  const ATTEMPTS = 3;
  const sentKey = () => `anarlog-meeting-chat:${global.location.pathname}`;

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
  const input = () => {
    const found = document.querySelector(MEET.input);
    return visible(found) ? found : null;
  };

  function fill(textarea, text) {
    textarea.focus();
    Reflect.set(global.HTMLTextAreaElement.prototype, "value", text, textarea);
    textarea.dispatchEvent(
      new InputEvent("input", { bubbles: true, data: text }),
    );
  }

  const enabledSend = () => {
    const button = document.querySelector(MEET.send);
    return button && !button.disabled ? button : null;
  };

  async function fillAndSend(field, text, live) {
    fill(field, text);
    if (field.value !== text) {
      fill(field, "");
      return "not_sent";
    }
    const send = await waitFor(enabledSend, STEP_MS);
    if (field.value !== text)
      return field.value.trim() ? "draft_in_progress" : "not_sent";
    if (!live()) return "cancelled";
    global.sessionStorage.setItem(sentKey(), "pending");
    if (send) send.click();
    else
      field.dispatchEvent(
        new KeyboardEvent("keydown", {
          key: "Enter",
          code: "Enter",
          keyCode: 13,
          bubbles: true,
        }),
      );
    const cleared = await waitFor(
      () => (field.value.trim() ? null : true),
      STEP_MS,
    );
    if (!cleared) return "unconfirmed";
    global.sessionStorage.setItem(sentKey(), "sent");
    return "sent";
  }

  async function attempt(text, live) {
    const focused = document.activeElement;
    let field = input();
    let opened = null;
    if (!field) {
      opened = document.querySelector(MEET.openChat);
      if (!opened) return "chat_unavailable";
      opened.click();
      field = await waitFor(input, STEP_MS);
      if (!field) return "chat_unavailable";
    }
    if (field.disabled || field.readOnly) return "chat_unavailable";
    if (field.value.trim()) return "draft_in_progress";
    if (!live()) return "cancelled";
    const outcome = await fillAndSend(field, text, live);
    if (outcome !== "sent" && field.value === text) fill(field, "");
    if (
      outcome !== "draft_in_progress" &&
      document.activeElement === field &&
      focused &&
      focused !== field &&
      focused !== document.body &&
      focused.isConnected &&
      typeof focused.focus === "function"
    )
      focused.focus();
    if (outcome === "sent" && opened) opened.click();
    return outcome;
  }

  let current = 0;
  function cancel() {
    current += 1;
  }

  async function post(text) {
    if (typeof text !== "string" || !text.trim()) return "not_sent";
    const run = ++current;
    const live = () => run === current;
    const mark = global.sessionStorage.getItem(sentKey());
    if (mark) {
      if (document.querySelector(MEET.leave))
        return mark === "pending" ? "already_attempted" : "already_sent";
      global.sessionStorage.removeItem(sentKey());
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
    let outcome = "not_sent";
    for (let tries = 0; tries < ATTEMPTS; tries += 1) {
      if (!live()) return "cancelled";
      outcome = await attempt(text, live);
      if (outcome !== "chat_unavailable" && outcome !== "not_sent")
        return outcome;
      await sleep(STEP_MS);
    }
    return outcome;
  }

  global.anarlogMeetingChat = {
    MEET,
    post,
    cancel,
    timing: { SETTLE_MS, STEP_MS },
  };
})(globalThis);
