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
2. Copy this folder and, in a separate folder of its own, the Anarlog installer with the rest of the deployment files. If the deployment verifies its files first, do that now. Do not install anything yet.
3. Have IT set up trust the way your company approves it, before the snapshot:
   - **Scripts.** Review the three `.ps1` files, sign them all if your policy requires it, and use the approved execution policy. Do not override the policy to run them.
   - **Certificates.** If the installer's signature does not verify, IT decides whether to trust its root certificate and installs only that one. The report records the signature status.
4. Move the machine to a network with nothing else on it. On a Hyper-V host:

   ```powershell
   New-VMSwitch -Name AnarlogOffline -SwitchType Private
   Connect-VMNetworkAdapter -VMName <vm> -SwitchName AnarlogOffline
   ```

5. In the machine, give the adapter addresses, gateways and a DNS server that do not exist:

   ```powershell
   New-NetIPAddress -InterfaceAlias Ethernet -IPAddress 10.77.0.2 -PrefixLength 24 -DefaultGateway 10.77.0.1
   New-NetIPAddress -InterfaceAlias Ethernet -IPAddress fd77::2 -PrefixLength 64 -DefaultGateway fd77::1
   Set-DnsClientServerAddress -InterfaceAlias Ethernet -ServerAddresses 10.77.0.1, fd77::1
   ```

   This network leads nowhere: the addresses are private, the gateway does not exist, and nothing connects it to the internet or the company network.

   **It is not the same as unplugging the machine.** An unplugged machine has no route, so Windows can refuse a connection without logging it, and the app can tell that it is offline. Silence there proves nothing. Where the IT guide says to disconnect, use this network instead. The script does not start without a route, and a route seen missing during the run, or more than 10 seconds without a check, makes the run INCONCLUSIVE.

6. Keep everything on local disks, for the account that will use Anarlog. Windows opens file shares itself, so that traffic appears as `System` and cannot be traced back to Anarlog.
   - Remove mapped drives, open shares, roaming profiles and folders redirected to a server or OneDrive.
   - Bring files in on a virtual disk or ISO image, not over a share. In a Hyper-V enhanced session, leave every drive unticked under Local Resources.
   - The script cannot detect three kinds of storage. Check them by hand and write down what you found:
     - **Sync or backup tools** other than OneDrive: none is installed.
     - **Network disks that look local:** `Get-Disk | Select-Object Number, FriendlyName, BusType` lists no `iSCSI` disk.
     - **Drives shared by the host:** File Explorer shows none under **This PC**.

     If you find one, remove it. If you cannot tell, treat the result as INCONCLUSIVE, whatever the report says.
7. Remove outbound firewall blocks, hosts file entries and third-party security software. They can hide or change what Anarlog tries.
8. Take a snapshot. Every run starts from it.

## 2. Run the test

Sign in as the account that will use Anarlog. On this test machine it must be an administrator with User Account Control on, so that steps meant for a normal user run in an ordinary window. Open Windows PowerShell with **Run as administrator** and go to this folder first:

```powershell
cd C:\AnarlogTest
powershell -NoProfile -File .\run.ps1 -Installer C:\AnarlogKit\setup\anarlog-windows-x86_64-setup.exe -KitRoot C:\AnarlogKit -Out C:\AnarlogEvidence\run-1
```

`-KitRoot` is the top folder of the deployment files. Everything run from it is observed as part of the deployment. Leave off the trailing backslash. The script refuses packages that Windows itself installs, such as `.msi`, because their traffic would look like Windows'.

The script checks the machine first and changes nothing if it is not ready.

**Storage check.** An administrator window and an ordinary window can have different mapped drives, and Anarlog runs from the ordinary one. The script therefore asks you to run `storage.ps1` in an ordinary window at the start and again at the end. It reads local settings and does not open the folders it finds elsewhere. The script stops if either window has storage that is:

- **found** to be elsewhere: a mapped drive, connected share, redirected folder, OneDrive folder or roaming profile
- **unknown**: something could not be read, a drive is not a known local disk, a folder passes through a link, or the two windows belong to different accounts or sign-ins

The administrator window is checked again after every phase. A problem found during the run makes it INCONCLUSIVE.

The script then tells you what to do in each phase. Allow about an hour of observation plus the steps you do by hand.

| Phase         | What happens                                                                                               | Observed after the last step |
| ------------- | ---------------------------------------------------------------------------------------------------------- | ---------------------------- |
| baseline      | Nothing. Records what Windows does on its own                                                              | 10 minutes                   |
| install       | You deploy the machine files, policy and app                                                               |                              |
| first-launch  | You open Anarlog, only after the policy and the build's device-only support are confirmed                  | 2 minutes                    |
| meeting       | A synthetic voice plays; you record, transcribe, summarize, search, export a PDF and run the bundled command | 2 minutes                    |
| idle          | Anarlog stays open, long enough for one of its 30-minute background checks                                 | 35 minutes                   |
| exit          | You quit Anarlog                                                                                           | 2 minutes                    |
| restart       | You reopen it and check the meeting                                                                        | 5 minutes                    |
| missing-model | The script sets the models aside; you record again                                                         | 2 minutes                    |

In the meeting phase, type `[ ]` and a space in the memo to start a task, and paste this text. Tick only the first task, then export as PDF with **Memo** included:

| Task | Text               |
| ---- | ------------------ |
| Done | 已完成：确认预算   |
| Open | 待办：更新场地清单 |

Open the PDF only when the script asks, after network recording has ended, because a PDF viewer can go online. It must show one ticked box, one empty box and the same Chinese text.

Before the first phase and after every phase, a control process makes one DNS lookup, one IPv4 and one IPv6 connection, one UDP send and one loopback connection, using reserved test addresses and a reserved name. If the logs miss any of them, the run is INCONCLUSIVE.

While it runs, the script turns on three audit settings and the DNS Client log and raises both log sizes. It puts them back at the end, even after an error. If PowerShell itself was killed:

```powershell
powershell -NoProfile -File .\run.ps1 -Restore -Out C:\AnarlogEvidence\run-1
```

## 3. Read the report

`report.md` in the output folder has the verdict, each attempt (phase, process, target, allowed or blocked, count), anything not observed, the storage checks, the operator's workflow answers, on-device IPC and Windows' background activity.

- **A gap names a Windows process and a new destination.** Windows did something it had not done during the baseline. Run again from the snapshot. If it returns in the same phase, treat it as Anarlog's doing until explained.
- **A gap says storage was not local, or that `System` contacted something.** Fix the storage, go back to the snapshot and run again. This applies even if Windows did the same during the baseline.
- **A gap names a server Windows also looked up during the baseline.** Only Microsoft's names, this computer's own name and `wpad` count as background, because any other name could be a file server. If a clean machine also repeats that name without Anarlog, the rule is too strict for it; report the name.
- **An attempt names a prerequisite installer** such as `vc_redist.x64.exe`. Everything in the deployment folder counts as part of the deployment. If the prerequisite needs the network or a Windows restart, install it before the snapshot.
- **"Not covered by this result"** lists prerequisites that were on the machine before the run. A PASS says nothing about them. A deployment program that never ran, and was not there before, makes the run INCONCLUSIVE.
- **Names under "first seen after the baseline"** belong to Microsoft. They do not change the verdict; review them.
- **Analyze again** without repeating the run: `powershell -NoProfile -File .\analyze.ps1 -Evidence <folder>`.

## Evidence to keep

A claim that a build makes no outbound attempts needs all of these for that exact build:

- Two PASS runs from the clean snapshot on each supported Windows version, using the real installer, policy, models and engine.
- For each run, the whole output folder: `security.evtx` and `dns.evtx` (the original Windows logs), their XML copies, `network.csv`, `run.json`, `report.md` and `report.json`. The report lists the SHA-256 of each evidence file.
- What was set up before the snapshot: the storage checks done by hand, prerequisites, trusted certificates, the execution policy and any script signing.
- The installer version and SHA-256, the policy file, and the models and engine used.
- The name of the person who ran it, and how the network was isolated.

The evidence holds process paths, folder and share paths, account and computer names, addresses and looked-up names. It holds no audio, transcript, summary or packet contents. The operator's answers are the only proof of the workflow steps.

## Limits

- A result covers one build, policy, Windows version and time window. It is not a general guarantee.
- The network never answers. Behavior that follows a successful reply is not exercised, though the attempt that must come first is recorded.
- Work that a Windows service does because an application asked appears under the Windows service. A destination Windows did not use during the baseline makes the run INCONCLUSIVE; Microsoft's own names are only listed.
- Software that bypasses the Windows Filtering Platform, such as a kernel driver, is outside this method.
- The connection is sampled about every two seconds. A shorter interruption may go unnoticed.
- Storage is checked at the start, after each phase and at the end. A share opened and closed in between shows up only if Windows logs a connection. Backup or sync programs other than OneDrive, and network disks that look local, such as iSCSI, are not detected; section 1 has the checks to do by hand.
- Checks that run less than once every 35 minutes are observed only if they also run at launch.
- It covers closing and reopening Anarlog, not restarting Windows or uninstalling Anarlog.

## Test the analyzer

`node --test scripts/desktop-offline-acceptance/analyze.test.mjs` needs `pwsh`. It uses synthetic events and proves only that the analyzer and the storage rules reach the right verdict from them. It is not evidence about Windows or Anarlog.
