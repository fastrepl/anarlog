# Windows device-only acceptance test

Checks one Anarlog build on one clean Windows machine: does the installer, the app or a bundled helper try to reach anything beyond the device, and does the meeting workflow still work? It covers installation, first launch, a synthetic meeting, idle, exit, restart and missing models.

It uses only what ships with Windows: Windows PowerShell 5.1, Security log auditing (events 4688, 4689, 5154 to 5157) and the DNS Client log (events 3006 and 3008). Windows records a connection when a program asks for it, so an attempt shows up whether Windows allows it, a firewall blocks it or nobody answers.

## Verdicts

| Verdict      | Exit code | Meaning                                                                                                                                                                  |
| ------------ | --------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| PASS         | 0         | Every phase was observed, no attempt was recorded and every workflow step worked                                                                                         |
| FAIL         | 1         | Anarlog looked up a name, contacted anything beyond the device, listened beyond loopback, connected to another local program that could relay traffic, or failed a workflow step |
| INCONCLUSIVE | 2         | Something was not observed, not attributed or not checked. Treat it as no result                                                                                         |

A blocked call is a FAIL, not a zero. Traffic between Anarlog and the engine it starts on `127.0.0.1` is listed separately and is not an attempt. Windows' own traffic is listed separately too.

## 1. Prepare the machine

Use a disposable virtual machine or a spare test computer. Never use a real meeting, a real account or a machine someone works on.

1. Install Windows 10 or 11 x64. Give it speakers and a microphone; a Hyper-V machine gets them through an enhanced session with audio playback and recording turned on. Turn off sleep and hibernation.
2. Copy this folder and, in a separate folder of its own, the Anarlog installer with the rest of the deployment files. If the deployment needs a root certificate or verifies its files first, do that now. Do not install anything yet.
3. Move the machine to a network with nothing else on it. On a Hyper-V host:

   ```powershell
   New-VMSwitch -Name AnarlogOffline -SwitchType Private
   Connect-VMNetworkAdapter -VMName <vm> -SwitchName AnarlogOffline
   ```

4. In the machine, give the adapter addresses, gateways and a DNS server that do not exist:

   ```powershell
   New-NetIPAddress -InterfaceAlias Ethernet -IPAddress 10.77.0.2 -PrefixLength 24 -DefaultGateway 10.77.0.1
   New-NetIPAddress -InterfaceAlias Ethernet -IPAddress fd77::2 -PrefixLength 64 -DefaultGateway fd77::1
   Set-DnsClientServerAddress -InterfaceAlias Ethernet -ServerAddresses 10.77.0.1, fd77::1
   ```

   Use this isolated network wherever the IT guide says to disconnect. An unplugged machine still logs DNS lookups, but Windows refuses connections to numeric addresses before it logs them, and the app can tell that it is offline.

5. Remove outbound firewall blocks, hosts file entries and third-party security software. They can hide or change what Anarlog tries.
6. Take a snapshot. Every run starts from it.

## 2. Run the test

Sign in as the account that will use Anarlog. On this test machine it must be an administrator with User Account Control on, so that steps meant for a normal user run in an ordinary window. Open Windows PowerShell with **Run as administrator** and go to this folder first:

```powershell
cd C:\AnarlogTest
powershell -ExecutionPolicy Bypass -File .\run.ps1 -Installer C:\AnarlogKit\anarlog-windows-x86_64-setup.exe -Out C:\AnarlogEvidence\run-1
```

If the installer sits deeper inside the deployment files, add `-KitRoot` with their top folder, so that everything in it is observed as part of the deployment.

The script checks the machine first and changes nothing if it is not ready. It then tells you what to do in each phase. Allow about an hour of observation plus the steps you do by hand.

| Phase         | What happens                                                                                               | Observed after the last step |
| ------------- | ---------------------------------------------------------------------------------------------------------- | ---------------------------- |
| baseline      | Nothing. Records what Windows does on its own                                                              | 10 minutes                   |
| install       | You deploy the machine files, policy and app                                                               |                              |
| first-launch  | You open Anarlog, only after the policy and the build's device-only support are confirmed                  | 2 minutes                    |
| meeting       | A synthetic voice plays; you record, transcribe, summarize, search and export, and run the bundled command | 2 minutes                    |
| idle          | Anarlog stays open, long enough for one of its 30-minute background checks                                 | 35 minutes                   |
| exit          | You quit Anarlog                                                                                           | 2 minutes                    |
| restart       | You reopen it and check the meeting                                                                        | 5 minutes                    |
| missing-model | The script sets the models aside; you record again                                                         | 2 minutes                    |

Before the first phase and after every phase, a control process makes one DNS lookup, one IPv4 and one IPv6 connection, one UDP send and one loopback connection, using reserved test addresses and a reserved name. If the logs miss any of them, the run is INCONCLUSIVE.

While it runs, the script turns on three audit settings and the DNS Client log and raises both log sizes. It puts them back at the end, even after an error. If PowerShell itself was killed:

```powershell
powershell -ExecutionPolicy Bypass -File .\run.ps1 -Restore -Out C:\AnarlogEvidence\run-1
```

## 3. Read the report

`report.md` in the output folder has the verdict, each attempt (phase, process, target, allowed or blocked, count), anything not observed, the operator's workflow answers, on-device IPC and Windows' background activity.

- **A gap names a Windows process and a new destination.** Windows did something it had not done during the baseline. Run again from the snapshot. If it returns in the same phase, treat it as Anarlog's doing until explained.
- **An attempt names a prerequisite installer** such as `vc_redist.x64.exe`. Everything in the deployment folder counts as part of the deployment. If the prerequisite needs the network or a Windows restart, install it before the snapshot and record that with the evidence.
- **Names under "first seen after the baseline"** belong to Microsoft. They do not change the verdict; review them.
- **Analyze again** without repeating the run: `powershell -ExecutionPolicy Bypass -File .\analyze.ps1 -Evidence <folder>`.

## Evidence to keep

A claim that a build makes no outbound attempts needs all of these for that exact build:

- Two PASS runs from the clean snapshot on each supported Windows version, using the real installer, policy, models and engine.
- For each run, the whole output folder: `security.evtx` and `dns.evtx` (the original Windows logs), their XML copies, `run.json`, `report.md` and `report.json`. The report lists the SHA-256 of each evidence file.
- The installer version and SHA-256, the policy file, and the models and engine used.
- The name of the person who ran it, and how the network was isolated.

The evidence holds process paths, account and computer names, addresses and looked-up names. It holds no audio, transcript, summary or packet contents. The operator's answers are the only proof of the workflow steps.

## Limits

- A result covers one build, policy, Windows version and time window. It is not a general guarantee.
- The network never answers. Behavior that follows a successful reply is not exercised, though the attempt that must come first is recorded.
- Work that a Windows service does because an application asked appears under the Windows service. A destination Windows did not use during the baseline makes the run INCONCLUSIVE; Microsoft's own names are only listed.
- Software that bypasses the Windows Filtering Platform, such as a kernel driver, is outside this method.
- Checks that run less than once every 35 minutes are observed only if they also run at launch.
- It covers closing and reopening Anarlog, not restarting Windows or uninstalling Anarlog.

## Test the analyzer

`node --test scripts/desktop-offline-acceptance/analyze.test.mjs` needs `pwsh`. It uses synthetic events and proves only that the analyzer reaches the right verdict from them. It is not evidence about Windows or Anarlog.
