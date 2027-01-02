import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const analyzer = fileURLToPath(new URL("analyze.ps1", import.meta.url));
const user = "C:\\Users\\tester\\AppData\\Local\\Anarlog";
const machine = "C:\\Program Files\\Anarlog";
const app = `${user}\\anarlog.exe`;
const cli = `${user}\\anarlog-cli.exe`;
const engine = `${machine}\\engine\\llama-server.exe`;
const installer = "C:\\AnarlogKit\\anarlog-setup.exe";
const explorer = "C:\\Windows\\explorer.exe";
const svchost = "C:\\Windows\\System32\\svchost.exe";
const shell = "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe";
const epoch = Date.UTC(2026, 0, 5, 9);
const at = (seconds) => new Date(epoch + seconds * 1000).toISOString();
const device = (path) =>
  path.replace(/^C:/, "\\device\\harddiskvolume3").toLowerCase();

const phaseSeconds = [
  ["baseline", 600],
  ["install", 60],
  ["first-launch", 130],
  ["meeting", 300],
  ["idle", 2100],
  ["exit", 130],
  ["restart", 310],
  ["missing-model", 200],
];

function syntheticRun() {
  const events = { security: [], dns: [] };
  const started = {};
  const add = (log, id, time, data, pid = 4) =>
    events[log].push({ id, time, data, pid });
  const run = {
    started,
    start(pid, path, parent, time) {
      add("security", 4688, time, {
        NewProcessId: `0x${pid.toString(16)}`,
        NewProcessName: path,
        ProcessId: `0x${parent.toString(16)}`,
      });
    },
    stop(pid, time) {
      add("security", 4689, time, { ProcessId: `0x${pid.toString(16)}` });
    },
    flow(pid, path, time, remote, options = {}) {
      const { protocol = 6, id = 5156, direction = "%%14593" } = options;
      const { local = "10.77.0.2:50000" } = options;
      const split = (value) => [
        value.slice(0, value.lastIndexOf(":")),
        value.slice(value.lastIndexOf(":") + 1),
      ];
      const [SourceAddress, SourcePort] = split(local);
      const [DestAddress, DestPort] = split(remote);
      add("security", id, time, {
        ProcessID: pid,
        Application: device(path),
        Direction: direction,
        SourceAddress,
        SourcePort,
        DestAddress,
        DestPort,
        Protocol: protocol,
      });
    },
    listen(pid, path, time, address, port) {
      add("security", 5154, time, {
        ProcessId: pid,
        Application: device(path),
        SourceAddress: address,
        SourcePort: port,
        Protocol: 6,
      });
    },
    loopback(client, server, time, port, localPort) {
      run.flow(...client, time, `127.0.0.1:${port}`, {
        local: `127.0.0.1:${localPort}`,
      });
      run.flow(...server, time + 0.01, `127.0.0.1:${localPort}`, {
        local: `127.0.0.1:${port}`,
        direction: "%%14592",
      });
    },
    lookup(pid, time, QueryName, id = 3006) {
      add("dns", id, time, { QueryName, QueryType: 1 }, pid);
    },
    log(id, time) {
      add("security", id, time, {});
    },
    events,
  };

  const phases = [];
  const controls = [];
  let clock = 0;
  const control = (name) => {
    const pid = 9000 + controls.length;
    const port = 61000 + controls.length;
    const dns = `probe${controls.length}.anarlog-control.invalid`;
    const start = clock + 1;
    run.start(pid, shell, 900, start);
    run.listen(pid, shell, start + 0.5, "127.0.0.1", port);
    run.loopback([pid, shell], [pid, shell], start + 0.6, port, port + 500);
    run.flow(pid, shell, start + 1, "192.0.2.1:443");
    run.flow(pid, shell, start + 2, "2001:db8::1:443", {
      local: "fd77::2:50001",
    });
    run.flow(pid, shell, start + 3, "192.0.2.1:9", { protocol: 17 });
    run.lookup(pid, start + 4, dns);
    run.stop(pid, start + 8);
    controls.push({
      name,
      pid,
      start: at(start),
      end: at(start + 9),
      dns,
      tcp4: "192.0.2.1",
      tcp6: "2001:db8::1",
      udp4: "192.0.2.1",
      loopbackPort: port,
      reached: false,
    });
    clock += 15;
  };
  control("start");
  for (const [name, seconds] of phaseSeconds) {
    started[name] = clock;
    phases.push({
      name,
      start: at(clock),
      end: at(clock + seconds),
      seconds,
    });
    clock += seconds;
    control(`after-${name}`);
  }

  run.lookup(800, started.baseline + 30, "wpad");
  run.flow(800, svchost, started.baseline + 31, "10.77.0.1:53", {
    protocol: 17,
  });
  run.start(2000, installer, 700, started.install + 5);
  run.stop(2000, started.install + 20);
  run.start(2010, cli, 900, started.install + 50);
  run.stop(2010, started.install + 51);
  run.start(3000, app, 700, started["first-launch"] + 5);
  run.start(3010, engine, 3000, started.meeting + 100);
  run.flow(3000, app, started.meeting + 101, "127.0.0.1:49500", {
    local: "127.0.0.1:52000",
  });
  run.listen(3010, engine, started.meeting + 103, "127.0.0.1", 49500);
  run.loopback(
    [3000, app],
    [3010, engine],
    started.meeting + 105,
    49500,
    52001,
  );
  run.lookup(800, started.idle + 60, "settings-win.data.microsoft.com");
  run.lookup(800, started.idle + 90, "wpad");
  run.lookup(600, started.install + 6, "wdcp.microsoft.com");
  run.flow(4, "System", started.idle + 95, "10.77.0.255:138", { protocol: 17 });
  run.stop(3010, started.exit + 10);
  run.stop(3000, started.exit + 11);
  run.start(4000, app, 700, started.restart + 5);
  run.stop(4000, started["missing-model"] + 5);
  run.start(5000, app, 700, started["missing-model"] + 15);
  run.stop(5000, clock);

  run.network = [];
  for (let time = 1; time < clock + 5; time += 5) {
    run.network.push({ time, routed: 1, isolated: 1 });
  }

  const windowFacts = (elevated) => {
    const source = (...items) => ({ error: null, items });
    const folder = (name, value) => ({ name, value, link: null });
    const sources = {
      drives: source({ name: "C:", value: "\\Device\\HarddiskVolume3" }),
      remembered: source(),
      connected: source(),
      oneDrive: source({ name: "OneDrive", value: "C:\\Users\\t\\OneDrive" }),
      roaming: source(),
      folders: source(
        folder("application data", "C:\\Users\\t\\AppData\\Roaming"),
        folder("user folder Personal", "C:\\Users\\t\\Documents"),
      ),
    };
    if (elevated) {
      sources.paths = source(folder("-Out", "C:\\AnarlogEvidence\\run-1"));
      sources.shares = source();
    }
    return { account: "S-1-5-21-1", session: 1, elevated, sources };
  };
  const checks = ["start", ...phases.map(({ name }) => `after-${name}`), "end"];
  const storage = checks.map((name) => ({
    name,
    administrator: windowFacts(true),
    ordinary: name === "start" || name === "end" ? windowFacts(false) : null,
  }));
  run.storage = (name) => storage.find((check) => check.name === name);

  run.document = {
    schema: 1,
    storage,
    id: "synthetic",
    os: "Synthetic fixture, not Windows",
    installer: { path: installer, sha256: "synthetic", signature: "NotSigned" },
    mainExe: app,
    roots: [user, machine, "C:\\AnarlogKit"],
    policy: {
      path: `${machine}\\managed_settings.json`,
      sha256: "synthetic",
      verified: at(started.install + 55),
      deviceOnly: true,
      unchanged: true,
    },
    helpers: [cli, engine],
    prerequisites: [],
    runtimeBefore: null,
    runtimeAfter: null,
    scripts: { run: "synthetic", analyze: "synthetic" },
    conditions: Object.fromEntries(
      [
        "administrator",
        "clean",
        "isolated",
        "routed",
        "hostsClean",
        "outboundUnblocked",
        "commandLinesOff",
        "auditing",
        "dnsLogging",
        "supported",
      ].map((name) => [name, true]),
    ),
    phases,
    controls,
    steps: Object.fromEntries(
      [
        "recorded",
        "transcribed",
        "summarized",
        "searched",
        "exported",
        "pdf-readable",
        "exited",
        "reopened",
        "recording-kept",
        "setup-guidance",
      ].map((name) => [name, "pass"]),
    ),
    snapshot: [
      { pid: 4, path: "System", protected: true },
      { pid: 600, path: "MsMpEng.exe", protected: true },
      { pid: 700, path: explorer, protected: false },
      { pid: 800, path: svchost, protected: false },
      { pid: 900, path: shell, protected: false },
    ],
    start: at(0),
    end: at(clock + 5),
  };
  return run;
}

function xml(events) {
  const rows = [...events]
    .sort((a, b) => a.time - b.time)
    .map(({ id, time, data, pid }, index) => {
      const fields = Object.entries(data)
        .map(([name, value]) => `<Data Name='${name}'>${value}</Data>`)
        .join("");
      return `<Event xmlns='http://schemas.microsoft.com/win/2004/08/events/event'><System><EventID>${id}</EventID><TimeCreated SystemTime='${at(time)}'/><EventRecordID>${index + 1}</EventRecordID><Execution ProcessID='${pid}' ThreadID='1'/></System><EventData>${fields}</EventData></Event>`;
    });
  return `<Events>\n${rows.join("\n")}\n</Events>\n`;
}

function analyze(t, change = () => {}, corrupt = () => {}) {
  const run = syntheticRun();
  change(run);
  const directory = mkdtempSync(join(tmpdir(), "anarlog-offline-"));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  run.document.exported = {
    security: run.events.security.length,
    dns: run.events.dns.length,
  };
  writeFileSync(join(directory, "run.json"), JSON.stringify(run.document));
  writeFileSync(join(directory, "security.xml"), xml(run.events.security));
  writeFileSync(join(directory, "dns.xml"), xml(run.events.dns));
  const samples = run.network.map(
    ({ time, routed, isolated }) => `${at(time)},${routed},${isolated}`,
  );
  writeFileSync(
    join(directory, "network.csv"),
    ["time,routed,isolated", ...samples].join("\n"),
  );
  corrupt(directory);
  const result = spawnSync(
    "pwsh",
    ["-NoProfile", "-File", analyzer, "-Evidence", directory],
    { encoding: "utf8" },
  );
  assert.equal(result.error, undefined);
  const read = (name) =>
    readFileSync(join(directory, name), "utf8").replace(/^\uFEFF/, "");
  const report = JSON.parse(read("report.json"));
  const codes = { PASS: 0, FAIL: 1, INCONCLUSIVE: 2 };
  assert.equal(result.status, codes[report.verdict], result.stdout);
  assert.match(read("report.md"), new RegExp(`^# ${report.verdict}`));
  return report;
}

test("a fully observed quiet run passes and lists engine traffic as on-device IPC", (t) => {
  const report = analyze(t);
  assert.deepEqual(report.gaps, []);
  assert.deepEqual(report.attempts, []);
  assert.equal(report.verdict, "PASS");
  assert.equal(
    report.loopback[`${device(app)} to ${device(engine)}, port 49500`],
    1,
  );
  assert.deepEqual(report.newWindowsNames, [
    "settings-win.data.microsoft.com",
    "wdcp.microsoft.com",
  ]);
});

const attempts = {
  "a DNS lookup by a helper's child process": [
    (run) => {
      run.start(
        3100,
        "C:\\Windows\\System32\\curl.exe",
        3010,
        run.started.idle + 5,
      );
      run.lookup(3100, run.started.idle + 6, "example.org");
    },
    { phase: "idle", kind: "DNS lookup", target: "example.org" },
  ],
  "a connection Windows blocked": [
    (run) =>
      run.flow(3000, app, run.started.idle + 5, "203.0.113.9:443", {
        id: 5157,
      }),
    { phase: "idle", kind: "connection", outcome: "blocked by Windows" },
  ],
  "a UDP route check that sends nothing": [
    (run) =>
      run.flow(3000, app, run.started.meeting + 50, "1.1.1.1:53", {
        protocol: 17,
      }),
    { phase: "meeting", target: "UDP 1.1.1.1 port 53 (internet)" },
  ],
  "a LAN connection by the installer": [
    (run) =>
      run.flow(2000, installer, run.started.install + 9, "192.168.1.5:445"),
    { phase: "install", target: "TCP 192.168.1.5 port 445 (lan)" },
  ],
  "a listener open to the LAN": [
    (run) =>
      run.listen(3010, engine, run.started.meeting + 110, "0.0.0.0", 49600),
    { kind: "listener" },
  ],
  "a loopback connection to a program that could relay": [
    (run) =>
      run.loopback(
        [3000, app],
        [800, "C:\\Program Files\\Ollama\\ollama.exe"],
        run.started.meeting + 120,
        11434,
        52100,
      ),
    { kind: "local program" },
  ],
  "traffic by an Anarlog child whose process ID a control reuses": [
    (run) => {
      const next = (Date.parse(run.document.controls[5].start) - epoch) / 1000;
      const curl = "C:\\Windows\\System32\\curl.exe";
      run.start(9005, curl, 3000, next - 10);
      run.flow(9005, curl, next - 9, "203.0.113.9:443");
      run.stop(9005, next - 5);
    },
    { phase: "idle", target: "TCP 203.0.113.9 port 443 (internet)" },
  ],
  "a Windows service looking up an Anarlog service": [
    (run) => run.lookup(800, run.started.idle + 5, "api.anarlog.so"),
    { target: "api.anarlog.so" },
  ],
};
for (const [name, [change, expected]] of Object.entries(attempts)) {
  test(`${name} fails the run`, (t) => {
    const report = analyze(t, change);
    assert.equal(report.verdict, "FAIL");
    assert.equal(report.attempts.length, 1);
    for (const [key, value] of Object.entries(expected)) {
      assert.equal(report.attempts[0][key], value);
    }
  });
}

test("an attempt still fails when observation was incomplete", (t) => {
  const report = analyze(t, (run) => {
    run.lookup(3000, run.started.idle + 5, "example.org");
    run.log(1101, run.started.idle + 6);
  });
  assert.equal(report.verdict, "FAIL");
  assert.equal(report.gaps.length, 1);
});

const gaps = {
  "a control the logs missed": [
    (run) => {
      run.events.security = run.events.security.filter(
        (event) => event.data.ProcessID !== 9005 || event.id !== 5156,
      );
    },
    /'after-idle' control made .*IPv4 TCP connection/,
  ],
  "a network unplugged while Anarlog was idle": [
    (run) => {
      for (const sample of run.network) {
        const since = sample.time - run.started.idle;
        if (since > 100 && since < 130) sample.routed = 0;
      }
    },
    /disconnected or lost its route during 'idle'/,
  ],
  "a prerequisite that never ran": [
    (run) =>
      run.document.prerequisites.push({
        path: "C:\\AnarlogKit\\vc_redist.x64.exe",
        preinstalled: false,
      }),
    /vc_redist\.x64\.exe is part of the deployment but never ran/,
  ],
  "a runtime installed from outside the deployment files": [
    (run) => (run.document.runtimeAfter = "14.52.37025"),
    /runtime 14\.52\.37025 was installed during the run by something outside/,
  ],
  "a control that got an answer": [
    (run) => (run.document.controls[0].reached = true),
    /not isolated/,
  ],
  "cleared logs": [(run) => run.log(1102, 5000), /security log was cleared/],
  "a short idle phase": [
    (run) => {
      const idle = run.document.phases.find(({ name }) => name === "idle");
      idle.seconds = 60;
      idle.end = at(run.started.idle + 60);
    },
    /'idle' phase lasted 60 seconds/,
  ],
  "a skipped workflow step": [
    (run) => delete run.document.steps.summarized,
    /Not checked: The meeting was summarized/,
  ],
  "a helper that never ran": [
    (run) => run.document.helpers.push(`${machine}\\engine\\other.exe`),
    /other\.exe never ran/,
  ],
  "a process with no known origin": [
    (run) => run.lookup(7777, run.started.idle + 5, "example.org"),
    /process 7777 .* could not be attributed/,
  ],
  "a new name from a Windows service": [
    (run) => run.lookup(800, run.started.idle + 5, "example.org"),
    /looked up example\.org during 'idle'/,
  ],
  "a file share Windows opened on an address it already used for DNS": [
    (run) => run.flow(4, "System", run.started.meeting + 5, "10.77.0.1:445"),
    /System contacted TCP 10\.77\.0\.1 port 445/i,
  ],
  "a drive mapped only in the window Anarlog runs from": [
    (run) =>
      run.storage("start").ordinary.sources.drives.items.push({
        name: "Z:",
        value: "\\Device\\LanmanRedirector\\;Z:000000000003e7\\server\\share",
      }),
    /not local only: Z: is a network drive .*ordinary window/,
  ],
  "a drive letter that leads somewhere unfamiliar": [
    (run) =>
      run.storage("start").ordinary.sources.drives.items.push({
        name: "Y:",
        value: "\\??\\C:\\Data",
      }),
    /could not be confirmed as local: Y: leads to/,
  ],
  "a mapped drive that is not connected": [
    (run) =>
      run.storage("start").administrator.sources.remembered.items.push({
        name: "Z:",
        value: "\\\\server\\share",
      }),
    /Z: is mapped to \\\\server\\share at sign-in/,
  ],
  "a file share opened while Anarlog was idle": [
    (run) =>
      run.storage("after-idle").administrator.sources.shares.items.push({
        name: "tester",
        value: "\\\\server\\share",
      }),
    /Windows has \\\\server\\share open.*Checks: after-idle/,
  ],
  "application data redirected to a file server": [
    (run) =>
      (run.storage("start").ordinary.sources.folders.items[0].value =
        "\\\\server\\profiles\\t\\AppData"),
    /application data is on a file share/,
  ],
  "documents kept in OneDrive": [
    (run) =>
      (run.storage("start").ordinary.sources.folders.items[1].value =
        "C:\\Users\\t\\OneDrive\\Documents"),
    /Personal is inside OneDrive/,
  ],
  "an output folder behind a link": [
    (run) =>
      (run.storage("start").administrator.sources.paths.items[0].link =
        "C:\\AnarlogEvidence"),
    /could not be confirmed as local: -Out passes through a link/,
  ],
  "a roaming profile": [
    (run) =>
      run.storage("start").administrator.sources.roaming.items.push({
        name: "profile",
        value: "\\\\server\\profiles\\t",
      }),
    /roaming profile at/,
  ],
  "a profile type Windows would not reveal": [
    (run) =>
      (run.storage("start").ordinary.sources.roaming = {
        error: "Access is denied.",
        items: [],
      }),
    /could not be confirmed as local: the profile type could not be read: Access is denied/,
  ],
  "a storage source that was not recorded": [
    (run) => delete run.storage("end").administrator.sources.shares,
    /no record of open file share connections.*Checks: end/,
  ],
  "an ordinary window that was never checked": [
    (run) => (run.storage("end").ordinary = null),
    /storage was not checked \(ordinary window\)/,
  ],
  "an ordinary window opened as administrator": [
    (run) => (run.storage("start").ordinary.elevated = true),
    /ran with the wrong rights/,
  ],
  "an ordinary window of another account": [
    (run) => (run.storage("start").ordinary.account = "S-1-5-21-2"),
    /different accounts or sign-ins/,
  ],
  "a short break in network sampling": [
    (run) => {
      run.network = run.network.filter(
        ({ time }) =>
          time < run.started.idle + 100 || time > run.started.idle + 120,
      );
    },
    /paused for 2\d seconds during 'idle'/,
  ],
  "a loopback port Anarlog never opened": [
    (run) =>
      run.flow(3000, app, run.started.meeting + 120, "127.0.0.1:1234", {
        local: "127.0.0.1:52100",
      }),
    /port 1234 .* nothing answered/,
  ],
  "a rented cloud host looked up by Windows": [
    (run) =>
      run.lookup(800, run.started.idle + 5, "tenant.blob.core.windows.net"),
    /tenant\.blob\.core\.windows\.net/,
  ],
  "an unfamiliar program on the LAN": [
    (run) => {
      const path = "C:\\Tools\\relay.exe";
      run.start(3200, path, 700, run.started.idle + 5);
      run.flow(3200, path, run.started.idle + 6, "192.168.1.5:443");
    },
    /relay\.exe contacted TCP 192\.168\.1\.5/,
  ],
  "a launch before the policy was confirmed": [
    (run) => (run.document.policy.verified = at(run.started.meeting)),
    /started before the admin policy/,
  ],
  "a build without device-only support": [
    (run) => (run.document.conditions.supported = false),
    /reported that it enforces device-only/,
  ],
};
for (const [name, [change, expected]] of Object.entries(gaps)) {
  test(`${name} makes the run inconclusive`, (t) => {
    const report = analyze(t, change);
    assert.equal(report.verdict, "INCONCLUSIVE");
    assert.equal(report.gaps.length, 1, report.gaps.join("\n"));
    assert.match(report.gaps[0], expected);
  });
}

test("a file share Windows already used during the baseline is not background noise", (t) => {
  const report = analyze(t, (run) => {
    for (const phase of ["baseline", "meeting"]) {
      run.flow(4, "System", run.started[phase] + 5, "10.77.0.1:445");
    }
  });
  assert.equal(report.verdict, "INCONCLUSIVE");
  assert.equal(report.gaps.length, 2);
});

test("a server name Windows already looked up during the baseline is not background noise", (t) => {
  const report = analyze(t, (run) => {
    for (const phase of ["baseline", "meeting"]) {
      run.lookup(800, run.started[phase] + 5, "files.contoso.example");
    }
  });
  assert.equal(report.verdict, "INCONCLUSIVE");
  assert.equal(report.gaps.length, 1);
});

test("evidence without storage checks is inconclusive", (t) => {
  const report = analyze(t, (run) => delete run.document.storage);
  assert.equal(report.verdict, "INCONCLUSIVE");
  assert.equal(report.storage.start, "unknown");
});

test("a failed workflow step fails the run", (t) => {
  const report = analyze(t, (run) => (run.document.steps.exported = "fail"));
  assert.equal(report.verdict, "FAIL");
  assert.equal(report.network, "no attempts recorded");
});

test("a disconnected machine is inconclusive even when its DNS and loopback controls are logged", (t) => {
  const report = analyze(t, (run) => {
    run.events.security = run.events.security.filter(
      ({ id, data }) =>
        id !== 5156 ||
        [data.SourceAddress, data.DestAddress].includes("127.0.0.1"),
    );
    for (const sample of run.network) sample.routed = 0;
  });
  assert.equal(report.verdict, "INCONCLUSIVE");
  assert.deepEqual(report.attempts, []);
  assert.equal(
    report.gaps.filter((gap) => /control made an IPv4 TCP/.test(gap)).length,
    phaseSeconds.length + 1,
  );
});

test("a prerequisite set up before the run is reported beside a pass", (t) => {
  const report = analyze(t, (run) => {
    run.document.runtimeBefore = "14.52.37025";
    run.document.runtimeAfter = "14.52.37025";
    run.document.prerequisites.push({
      path: "C:\\AnarlogKit\\vc_redist.x64.exe",
      preinstalled: true,
    });
  });
  assert.equal(report.verdict, "PASS");
  assert.equal(report.notCovered.length, 2);
});

test("unreadable evidence is inconclusive", (t) => {
  const report = analyze(t, undefined, (directory) =>
    writeFileSync(join(directory, "dns.xml"), "<Events><Event>"),
  );
  assert.equal(report.verdict, "INCONCLUSIVE");
});

test("traffic after an Anarlog process ID is reused is not blamed on Anarlog", (t) => {
  const report = analyze(t, (run) => {
    run.start(
      3000,
      "C:\\Windows\\System32\\sihclient.exe",
      800,
      run.started.restart + 50,
    );
    run.lookup(3000, run.started.restart + 51, "sls.update.microsoft.com");
  });
  assert.equal(report.verdict, "PASS");
});
