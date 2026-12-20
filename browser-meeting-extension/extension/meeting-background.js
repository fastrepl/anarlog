(function installAnarlogMeetingBackground(global) {
  "use strict";

  const MENU = { stop: "anarlog-meeting-stop" };
  const CONNECT_TIMEOUT_MS = 10_000;
  const SETUP = "Open Anarlog and turn on the browser extension in Settings.";

  function meetingUrl(value) {
    try {
      const url = new URL(value);
      const call = /^\/(?:meet\/)?([a-z]{3}-[a-z]{4}-[a-z]{3})$/.exec(
        url.pathname,
      );
      return url.origin === "https://meet.google.com" && call
        ? `${url.origin}/${call[1]}`
        : null;
    } catch {
      return null;
    }
  }

  function createController(api, host) {
    let link = null;

    function transition(next, title, held = link) {
      const kept = next === "error" || next === "done" ? null : held;
      if (link && link !== kept) {
        quietTab(link.tabId);
        clearTimeout(link.timer);
      }
      link = kept;
      if (link) link.state = next;
      if (api.contextMenus?.update)
        void Promise.resolve(
          api.contextMenus.update(MENU.stop, { enabled: link !== null }),
        ).catch(() => {});
      const text =
        {
          starting: "…",
          pausing: "…",
          resuming: "…",
          stopping: "…",
          leaving: "…",
          error: "!",
        }[next] || "";
      void api.action.setBadgeText({ text });
      if (typeof OffscreenCanvas !== "undefined") {
        const canvas = new OffscreenCanvas(32, 32);
        const ctx = canvas.getContext("2d");
        if (next === "recording") {
          ctx.fillStyle = "#dc2626";
          ctx.beginPath();
          ctx.arc(16, 16, 11, 0, 2 * Math.PI);
          ctx.fill();
        } else if (next === "paused") {
          ctx.fillStyle = "#d97706";
          ctx.fillRect(7, 5, 6, 22);
          ctx.fillRect(19, 5, 6, 22);
        }
        void api.action.setIcon(
          next === "recording" || next === "paused"
            ? { imageData: ctx.getImageData(0, 0, 32, 32) }
            : { path: { 32: "icons/icon-32.png", 128: "icons/icon-128.png" } },
        );
      }
      const titles = {
        starting: "Starting a recording in Anarlog…",
        recording: link?.pausable
          ? "Anarlog is recording this call. Click on this Meet tab to pause."
          : "Anarlog is recording this call. Stop it from this button's menu or in Anarlog.",
        paused: "Recording paused. Click on this Meet tab to resume.",
        stopping: "Stopping the recording…",
        leaving: "Letting go of this tab…",
      };
      void api.action.setTitle({ title: title || titles[next] || "Anarlog" });
    }

    function cancelNotice(id) {
      if (!api.scripting || !Number.isInteger(id)) return;
      void api.scripting
        .executeScript({
          target: { tabId: id },
          func: () => {
            globalThis.anarlogMeetingChat?.cancel();
            globalThis.anarlogMeetingCamera?.cancel();
          },
        })
        .catch(() => {});
    }

    function quietTab(id) {
      if (!api.scripting || !Number.isInteger(id)) return;
      void api.scripting
        .executeScript({
          target: { tabId: id },
          func: () => {
            globalThis.anarlogMeetingChat?.cancel();
            globalThis.anarlogMeetingCamera?.cancel();
            globalThis.anarlogMeetingSpeakers?.stop?.();
            globalThis.anarlogMeetingMonitor?.stop?.();
          },
        })
        .catch(() => {});
    }

    function stop() {
      if (!link || link.state === "stopping") return;
      cancelNotice(link.tabId);
      transition("stopping");
      link.port.postMessage({ type: "meeting_stop" });
    }

    function leave() {
      if (!link || link.state === "stopping" || link.state === "leaving")
        return;
      cancelNotice(link.tabId);
      transition("leaving");
      link.port.postMessage({ type: "meeting_detach" });
    }

    function postNotice(id, notice, held) {
      if (!api.scripting) return;
      void api.scripting
        .executeScript({ target: { tabId: id }, files: ["meeting-chat.js"] })
        .then(() =>
          api.scripting.executeScript({
            target: { tabId: id },
            func: (text) => globalThis.anarlogMeetingChat.post(text),
            args: [notice],
          }),
        )
        .then((results) => {
          const outcome = results && results[0] && results[0].result;
          if (link === held && typeof outcome === "string")
            held.port.postMessage({ type: "meeting_chat", outcome });
        })
        .catch(() => {});
    }

    function switchCamera(id, camera, held) {
      if (!api.scripting) return Promise.resolve();
      return api.scripting
        .executeScript({ target: { tabId: id }, files: ["meeting-camera.js"] })
        .then(() =>
          api.scripting.executeScript({
            target: { tabId: id },
            func: (name) => globalThis.anarlogMeetingCamera.select(name),
            args: [camera],
          }),
        )
        .then((results) => {
          const outcome = results && results[0] && results[0].result;
          if (link === held && typeof outcome === "string")
            held.port.postMessage({ type: "meeting_camera", outcome });
        })
        .catch(() => {});
    }

    function disconnect(next, title) {
      const { port } = link;
      transition(next, title);
      port.disconnect();
    }

    function start(tab) {
      if (link) return;
      const target = meetingUrl(tab && tab.url);
      if (!target || !Number.isInteger(tab.id)) {
        transition(
          "error",
          "Open a Google Meet call, then click Anarlog to record it.",
        );
        return;
      }
      let connection;
      try {
        connection = api.runtime.connectNative(host);
      } catch {
        transition("error", SETUP);
        return;
      }
      const held = { port: connection, tabId: tab.id, url: target };
      transition("starting", undefined, held);
      held.timer = setTimeout(() => {
        if (link === held)
          disconnect("error", "Update Anarlog and the extension together.");
      }, CONNECT_TIMEOUT_MS);
      connection.onMessage.addListener((message) => {
        if (link !== held || !message || typeof message !== "object") return;
        clearTimeout(held.timer);
        if (message.event === "connected") return;
        if (message.event === "refused") {
          const settled = {
            pausing: "recording",
            resuming: "paused",
            stopping: "recording",
          };
          transition(
            settled[held.state] || held.state,
            typeof message.message === "string" ? message.message : undefined,
          );
          return;
        }
        const wanted =
          held.state === "stopping" || held.state === "leaving"
            ? null
            : message.event;
        if (wanted === "started") held.pausable = message.pausable === true;
        if (wanted === "started" || wanted === "resumed")
          transition("recording");
        if (wanted === "paused") transition("paused");
        const notice =
          wanted === "started" &&
          typeof message.notice === "string" &&
          message.notice
            ? message.notice
            : null;
        if (
          wanted === "started" &&
          typeof message.camera === "string" &&
          message.camera
        )
          void switchCamera(tab.id, message.camera, held).then(() => {
            if (notice && link === held) postNotice(tab.id, notice, held);
          });
        else if (notice) postNotice(tab.id, notice, held);
        if (message.event === "ended" || message.event === "detached")
          disconnect(
            "done",
            message.event === "ended"
              ? "Recording saved in Anarlog."
              : "Anarlog is still recording in the app.",
          );
        else if (message.event === "error")
          disconnect(
            "error",
            typeof message.message === "string" && message.message
              ? message.message
              : "Anarlog couldn't record this meeting.",
          );
      });
      connection.onDisconnect.addListener(() => {
        const error = api.runtime.lastError;
        if (link !== held) return;
        transition(
          "error",
          error
            ? SETUP
            : "Anarlog stopped answering. Check the recording in Anarlog.",
        );
      });
      connection.postMessage({ type: "meeting_start", url: target });
      if (api.scripting)
        void api.scripting
          .executeScript({
            target: { tabId: tab.id },
            files: ["meeting-content.js", "meeting-speakers.js"],
          })
          .catch(() => {
            if (link === held) leave();
          });
    }

    function updated(id, change) {
      if (
        link &&
        id === link.tabId &&
        (change.status === "loading" ||
          (typeof change.url === "string" &&
            meetingUrl(change.url) !== link.url))
      )
        leave();
    }

    return {
      click: (info) => {
        if (info.menuItemId === MENU.stop) stop();
      },
      updated,
      toolbar: (tab) => {
        if (!link) {
          start(tab);
          return;
        }
        if (tab?.id !== link.tabId) return;
        if (!link.pausable) {
          transition(link.state);
          return;
        }
        if (link.state === "recording") {
          transition("pausing");
          link.port.postMessage({ type: "meeting_pause" });
        } else if (link.state === "paused") {
          transition("resuming");
          link.port.postMessage({ type: "meeting_resume" });
        }
      },
      ended: (sender) => {
        if (
          link &&
          sender?.tab?.id === link.tabId &&
          meetingUrl(sender.url) === link.url
        )
          leave();
      },
      speakers: (sender, events) => {
        if (!link || link.state === "stopping" || !Array.isArray(events))
          return;
        if (
          sender?.tab?.id === link.tabId &&
          meetingUrl(sender.url) === link.url
        )
          link.port.postMessage({ type: "meeting_cues", events });
      },
      active: () => link !== null,
      removed: (id) => {
        if (id === link?.tabId) leave();
      },
    };
  }

  global.AnarlogMeetingBackground = {
    MENU,
    CONNECT_TIMEOUT_MS,
    meetingUrl,
    createController,
  };
  const api = global.chrome;
  if (!api || !api.contextMenus || !global.AnarlogMeetingConfig) return;
  const controller = createController(
    api,
    global.AnarlogMeetingConfig.nativeHost,
  );
  global.AnarlogMeetingController = controller;
  api.contextMenus.onClicked.addListener(controller.click);
  api.tabs.onUpdated.addListener(controller.updated);
  api.tabs.onRemoved.addListener(controller.removed);
  api.runtime.onMessage.addListener((message, sender) => {
    if (message?.type === "anarlog_meeting_ended") controller.ended(sender);
    if (message?.type === "anarlog_meeting_speakers")
      controller.speakers(sender, message.events);
  });
})(globalThis);
