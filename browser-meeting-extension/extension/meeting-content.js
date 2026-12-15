(function () {
  if (typeof globalThis.anarlogMeetingMonitor?.restart === "function") {
    globalThis.anarlogMeetingMonitor.restart();
    return;
  }
  const ended = () => {
    void chrome.runtime
      .sendMessage({ type: "anarlog_meeting_ended" })
      .catch(() => {});
  };
  const leaveClicked = (event) => {
    const label = event.target.closest?.("button")?.getAttribute("aria-label");
    if (
      ["Leave call", "Leave the call", "통화 종료", "통화에서 나가기"].includes(
        label,
      )
    )
      ended();
  };
  let timer;
  const check = () => {
    const titles = [...document.querySelectorAll('h1,h2,[role="heading"]')];
    if (
      titles.some((node) =>
        /^(you('ve| have)? left the (meeting|call)|you left the (meeting|call)|the meeting has ended|회의에서 나왔습니다|통화가 종료되었습니다)[.!]?$/i.test(
          node.textContent.trim(),
        ),
      )
    )
      ended();
  };
  const observer = new MutationObserver(() => {
    if (timer) return;
    timer = setTimeout(() => {
      timer = undefined;
      check();
    }, 150);
  });
  const stop = () => {
    observer.disconnect();
    clearTimeout(timer);
    timer = undefined;
    document.removeEventListener("click", leaveClicked, true);
  };
  const restart = () => {
    stop();
    document.addEventListener("click", leaveClicked, true);
    observer.observe(document.documentElement, {
      childList: true,
      subtree: true,
      characterData: true,
    });
    check();
  };
  globalThis.anarlogMeetingMonitor = { stop, restart };
  restart();
})();
