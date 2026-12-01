# Machine inventory and diagnostics

Home AI can inventory the current computer, configured Linux and Windows SSH machines, and a WSL 2 guest. A local model plans the inventory, workers run independent reads concurrently, and execution receipts support the resulting report.

## Control a machine

Save a connection as `.local/machine.json`. Choose a transport.

```json
{"id":"desktop","transport":{"kind":"local"}}
```

```json
{"id":"kali-lab","transport":{"kind":"ssh","host":"192.168.56.20","user":"student","port":22,"identity":null,"os":"posix"}}
```

```json
{"id":"windows-lab","transport":{"kind":"ssh","host":"192.168.56.21","user":"student","port":22,"identity":null,"os":"powershell"}}
```

```json
{"id":"kali-local","transport":{"kind":"wsl","distribution":"kali-linux","user":"student"}}
```

SSH uses your existing keys and confirmed host keys. POSIX remote execution uses GNU `timeout`, included with Kali. Windows SSH targets require Windows PowerShell. These interfaces control commands and files; desktop screen control remains separate.

```powershell
./target/release/home-ai.exe machine inventory --config .local/machine.json
./target/release/home-ai.exe machine exec --config .local/machine.json -- hostname
./target/release/home-ai.exe machine read --config .local/machine.json '/home/student/notes.txt'
./target/release/home-ai.exe machine write --config .local/machine.json '/home/student/notes.txt' --source .local/notes.txt
```

These are operator-invoked commands. `exec` preserves argv, accepts `--cwd`, and records exit code, timeout, elapsed time, and bounded stdout/stderr. Receipts are saved under `.local/security-evidence` and linked into the graph. Failed commands retain receipts and return a failing CLI status. `write` edits UTF-8 text up to 4 KiB.

## Run the native planner

Start the local deep model on port 8081 with `crates/llm/scripts/Start-Cuda.ps1`. Save `.local/agent-task.json`.

```json
{
  "goal":"Identify this Windows computer's hostname, executing account, and OS version using hostname.exe, whoami.exe, and cmd.exe /d /c ver. Explain the observed results.",
  "scope":"Read-only inventory of this local Windows computer.",
  "machines":[{"id":"desktop","transport":{"kind":"local"}}],
  "budget":{"tokens":16384,"turns":16,"workers":2},
  "max_tokens":1536,
  "approved_prefixes":[
    {"machine":"desktop","argv_prefix":["hostname.exe"]},
    {"machine":"desktop","argv_prefix":["whoami.exe"]},
    {"machine":"desktop","argv_prefix":["cmd.exe","/d","/c","ver"]}
  ]
}
```

```powershell
./target/release/home-ai.exe agent create .local/agent-task.json --run
./target/release/home-ai.exe agent status '<task-id>'
./target/release/home-ai.exe agent approve '<task-id>' '<action-id>'
./target/release/home-ai.exe agent run '<task-id>'
./target/release/home-ai.exe agent control '<task-id>' pause
./target/release/home-ai.exe agent control '<task-id>' resume
./target/release/home-ai.exe agent control '<task-id>' cancel
./target/release/home-ai.exe agent retest '<task-id>' '<finding-id>'
```

The planner only runs fixed read-only inventory commands. Windows reads hostname, executing account, and OS version. Linux and WSL can also read the kernel, machine architecture, numeric user ID, and distribution identity. Commands use exact arguments and the configured account's default working directory. The planner sees the allowed commands for each machine.

Approve or deny each pending command individually. Set `approved_prefixes` to preapprove particular commands. Despite its historical name, `argv_prefix` must match the full argument list. Findings cite an exact quote from a successful receipt. Retests preserve original evidence and repeat the approved inventory command.

## Optional managed Kali

WSL 2 provides the managed lightweight Linux VM on Windows. Existing Kali VMs or physical machines use SSH.

```powershell
./target/release/home-ai.exe lab status
./target/release/home-ai.exe lab install
```

First-time WSL setup requires an Administrator terminal and can request a restart. The script launcher handles Windows PowerShell's disabled-script policy for the installer process.

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass -File ".\scripts\Setup-KaliLab.ps1" -InstallWSL
```

Complete any requested restart, launch `wsl.exe --distribution kali-linux`, and create your Linux account. Then save the connection in Home AI.

```powershell
./target/release/home-ai.exe lab configure --distribution kali-linux --linux-user student --output .local/machine.json
./target/release/home-ai.exe lab start kali-linux
./target/release/home-ai.exe lab verify --linux-user student
./target/release/home-ai.exe lab stop kali-linux
./target/release/home-ai.exe lab export kali-linux .local/kali-backup.tar
./target/release/home-ai.exe lab import --distribution home-ai-kali --location .local/kali-vm --archive .local/kali-rootfs.tar --sha256 '<expected-sha256>'
```

Import verifies the supplied hash and requires a new or empty destination. Export requires a new path. Stop affects the selected distribution. WSL may stop idle distributions and starts them on demand. Configure writes a connection; it does not certify that Kali is installed. [Microsoft WSL commands](https://learn.microsoft.com/en-us/windows/wsl/basic-commands) · [Kali WSL](https://www.kali.org/docs/wsl/wsl-preparations/)

`lab verify` checks the guest's Kali release identifier, kernel, account, and a UTF-8 read/write round trip in a temporary directory. It uses the same transport and file helpers as `home-ai machine`. If installation requests a restart, run `lab status` afterwards. If `kali-linux` is still absent, run `lab install` again before creating the Linux account.

Run the SSH inventory regression from the repository folder with PowerShell 7.3 or later, the release binaries, a running local planner model on port 8081, and OpenSSH Server installed inside `kali-linux` on WSL 2.

```powershell
pwsh -NoProfile -File .\scripts\Test-KaliSshInventory.ps1
```

The test starts a temporary loopback SSH listener and pins its guest host key in the Windows OpenSSH `known_hosts` file for the duration of the test. It approves only the three exact inventory reads. It requires two raw planner responses, three successful authenticated SSH commands, and verified removal of the test listener, guest account, and keys. Reports stay under `.local/kali-ssh-regression/`. Use `-Distribution` for a different Kali WSL 2 registration or `-ModelPort` for a different local planner port.

## Standalone diagnostics

- [Browser capture](../../tools/browser-diagnostics/README.md) starts from the extension popup and measures one local `/health` tab. Feed its export or a browser-exported HAR to `home-ai diagnostics browser capture.har` for aggregate method, status and timing. The summary omits hosts, paths, headers and content.
- `home-ai diagnostics proxy --upstream-port 8088 --port 8765 --report .local/health.jsonl` records requests to `http://127.0.0.1:8765/health` for 60 seconds by default. It makes a separate GET or HEAD request to the fixed loopback upstream's `/health` path and records status, latency and response byte count.
- `home-ai diagnostics desktop --wait-ms 3000 foreground` lets you switch to a Windows window before inspecting its ID and client dimensions. Use that ID with `desktop --wait-ms 3000 capture --window <id> --output .local/window.bmp` or `desktop --wait-ms 3000 click --window <id> --x 120 --y 80`. Bring the same window to the foreground for each action. Capture writes a new file, and input is one click at client coordinates. Protected or accelerated window content may be blank.

## Teach from evidence

```powershell
./target/release/home-ai.exe security teach --evidence .local/security-evidence/<receipt>.json 'Explain the observations and relevant Security+ concepts.'
./target/release/home-ai.exe security --user local teach --task '<task-id>' --report .local/lesson.json 'Explain what was established, what needs verification, and remediation.'
./target/release/home-ai.exe security graph --task '<task-id>'
```

The tutor uses the local deep model and requires a verbatim quote. Invalid answers are retained with a grounded fallback. Source scope stays attached to the lesson. Graph tasks and assets belong to the selected user. Voice turns and training artifacts feed the same evidence journal.

## Capability coverage

| Capability | Native support |
|---|---|
| Planner, concurrent workers, dependencies, replanning | Local-model agent and leased graph workers |
| Read-only inventory | Local, POSIX SSH, Windows SSH, WSL |
| Operator-invoked commands and file edits | Local, POSIX SSH, Windows SSH, WSL |
| Kali execution environment | Existing machine or managed WSL 2 distribution |
| Evidence, findings, retests, teaching | Hashed receipts, quoted findings, exact-command retests, Security+ tutor |
| Budgets and decisions | Token, turn, and worker limits with exact-command decisions |
| Asset and task history | Persistent user-owned graphs and worker traces |
| Browser capture and HTTP recording | Standalone loopback health diagnostics and offline HAR summary |
| Desktop window inspection, capture and clicking | Standalone foreground Windows controls |
| Local VM provisioning | WSL 2 guest lifecycle and Kali verification |

## Verify

```powershell
cargo test --locked --offline -p home-exploration
cargo clippy --locked --offline -p home-exploration --all-targets -- -D warnings
```

Tests execute real local processes and bounded failure cases. SSH/WSL construction is checked independently; live remote and Kali execution require configured environments. `STATUS.md` distinguishes these cases.
