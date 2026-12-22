# meshtop watch: the machine contract

`meshtop watch` prints the whole mesh as JSON lines on stdout: every host, the
coding agents and jobs on it, who is logged in and how to open its desktop. It
is meant to run as a child of another program (a GUI server, a dashboard) that
reads its stdout. There is no port and no token: the child inherits the
caller's ssh setup, exactly like the TUI.

## Running it

```
meshtop watch              # snapshot line, then a line per change, until stopped
meshtop watch --once       # the snapshot line only, then exit 0
meshtop watch --every 10   # figure-only updates at most every 10s (default 5)
meshtop -c <file> watch    # another config.toml
```

Spawn the `meshtop` the user's shell finds (installed by fspec at
`/opt/fspec/current/bin/meshtop` on these hosts) with stdin closed and stdout
piped. Read stdout line by line; stderr is human text for logs only.

- Stop it with SIGTERM or SIGINT. It exits 0 within a second and its ssh
  sessions end with it.
- Closing its stdout also stops it, at its next write (a few seconds at most).
- A non-zero exit before the first line means it could not start (an
  unreadable config); the message is on stderr. Once running it does not exit
  on its own. If it dies anyway, restart it with a backoff and expect a new
  `snapshot` line.
- One `meshtop watch` holds one ssh session per configured host, the same
  sessions the TUI would hold. Run one per consumer, not one per viewer.
- A dual-boot host's session goes to the registry alias of the OS it is
  booted in and moves with it after a reboot into the other OS. The host
  keeps one `name`; `os` and `via` say where it is now.

## Lines

Every line is one JSON object with `type` and `schemaVersion` (now `1`).
Ignore line types and fields you do not know: fields are only ever added
within a version. A rename or removal bumps `schemaVersion`.

| `type` | when | payload |
|---|---|---|
| `snapshot` | first line, once every host has answered or failed (10s at most) | `hosts`: every host, `links`, `intervalMs`, `meshtop` (its version), `at` |
| `host` | a host changed | `host`: the complete new state of that host, `at` |
| `links` | the connections between hosts changed | `links`: the complete new list, `at` |

A `host` line replaces everything known about the host with that `name`;
there are no partial updates and no removal lines (the host list comes from
the config and is fixed for the life of the process). `at` is Unix ms.

### When a `host` line is sent

Hosts are sampled every `intervalMs` (the config's `interval`, 1s by
default). A change to the host's shape goes out with the next sample: online
state, OS, agents starting or ending, jobs, logins, desktop endpoints,
registry roles and holds. A change only to figures (`cpu`, `load`, `memory`,
`swap`, `disks`, `uptime`, `seenAt`, an agent's `cpu`, `mem` and its
`working`/`idle` state, `registry.observedAt`) goes out at most every
`--every` seconds. With four hosts that is a few lines per second at most.

The `gpus` and `net` figures follow the same rule. A `links` line goes out
when the list differs from the last one sent, at most every `--every`
seconds, since session counts move as connections open and close.

### Link

`{client, server, kinds}`: established TCP connections from `client` to a
port `server` listens on, merged from whichever end reported them, as the
TUI's map draws them. `kinds` counts them by what they are: `ssh`,
`nix build`, `syncthing`, `rdp`, `vnc`, `sunshine`, `git`, `http`, a port
label from config.toml, or the server process name (`:<port>` when unknown).
Only hosts whose agent streams contribute; connections to addresses outside
the mesh are left out.

## Host

`null` means unknown: the host is offline, or its meshtop is too old to
report the field. An empty array means known to be none.

| field | type | |
|---|---|---|
| `name` | string | config or registry name, the key |
| `role` | string or null | free text from config.toml |
| `description` | string or null | from the registry's hosts.toml |
| `local` | bool | the machine `meshtop watch` runs on |
| `state` | `online`, `offline`, `connecting` | `online`: its agent streams, or the registry just reached it over ssh |
| `reason` | string or null | why it is offline, e.g. `tailscale reports g815 offline, last seen ...` |
| `os` | `macos`, `linux`, `windows` or null | the OS running now; a dual-boot host reports the one it is in |
| `osName` | string or null | e.g. `macOS 27.2.1`, `openSUSE Tumbleweed` |
| `hostname` | string or null | the machine's own hostname |
| `via` | string or null | ssh alias that reaches it now (the registry mode for the running OS); null for the local host |
| `agent` | bool | its meshtop agent is streaming; false means every figure below is null, as on a host booted into Windows, which has no meshtop |
| `seenAt` | ms or null | time of the last reading (host clock) |
| `uptime` | s or null | |
| `cpu` | percent or null | all cores |
| `load` | [1m, 5m, 15m] or null | |
| `memory`, `swap` | `{used, total}` bytes or null | |
| `disks` | `[{mount, used, total}]` or null | one entry per pool, `/` first |
| `gpus` | `[{name, util, memUsed, memTotal}]` or null | `util` percent; memory in bytes, null where the driver does not say. Empty on a machine without a GPU |
| `net` | `{rx, tx}` or null | bytes per second, summed over physical interfaces |
| `logins` | `[Login]` or null | who is logged in |
| `agents` | `[Agent]` or null | coding agent processes, by pid |
| `jobs` | `[Job]` or null | running jobs and those that ended in the last 24h, newest first, at most 30 |
| `desktop` | `[Endpoint]` | ways to open its screen from here; empty when none, or when offline |
| `stream` | `{command}` or null | the host can send its screen as video: run `command` on it (over `ssh -T <via>`, or directly for the local host) and speak [desktop-stream.md](desktop-stream.md) on its stdio. Null when it cannot, or when offline |
| `registry` | object or null | null for a host the registry does not list |

`registry`: `reach` (`ready`, `auth_failed`, `mismatch`, `ssh_refused`,
`timeout`, `unreachable`, `unknown`), `fresh`, `observedAt`, `roles`,
`eligible` (roles it can take now: ready and not held), `restrictions`,
`hold` (`{reason, until, user}` or null), `lastKnown` (`{os, at}`: the last
time it was ready, possibly in another OS).

### Login

`{user, uid, sessions, gui, console}`. `sessions` counts terminal, ssh and GUI
logins. `gui`: has a desktop session (in front or switched to the
background). `console`: that session is the one on the screen.

### Agent

`{kind, state, cwd, pid, user, started, cpu, mem}`. `kind` is the process
name: `claude`, `codex`, `opencode`, `gemini`, `amp`, `droid`, `cursor-agent`,
`kimi`, `qwen`. `state` is `working` (using CPU now) or `idle`. `cwd` is the
working directory, the best repo hint there is. `started` is Unix ms (null
from older hosts). `mem` is bytes, `cpu` percent of one core.

### Job

`{id, state, cmd, cwd, owner, user, created, started, finished, exitCode,
signal, needsAuth, detail}`. `state` is `starting`, `running`, `succeeded`,
`failed`, `blocked` (a lock it needed was held; it never ran), `cancelled` or
`lost` (no result and nobody holds its lock: the outcome is unknown, never
assume success or failure). `needsAuth`: it is stuck on or was refused an
authorization (a password prompt, a macOS dialog); `detail` says which. Times
are Unix ms. A job's env and notify URL are never sent.

### Endpoint

```json
{"protocol": "vnc", "port": 5900, "access": "direct", "address": "mbp14.local", "remoteAddress": "mbp14.local", "sshAlias": "mbp14", "user": "kyandesutter"}
```

| field | |
|---|---|
| `protocol` | `vnc` (macOS Screen Sharing, wayvnc, x11vnc, TigerVNC: ports 5900 to 5909) or `rdp` (Windows, GNOME Remote Desktop, xrdp: 3389) |
| `port` | the port on the host |
| `access` | as seen from the machine running `meshtop watch`. `direct`: `address:port` answers from there. `ssh-tunnel`: the server listens on the host's loopback only, or does not answer from there; forward a local port with `ssh -N -L <local>:127.0.0.1:<port> <sshAlias>` and connect to `127.0.0.1:<local>` |
| `address` | where the machine running `meshtop watch` connects for `direct`, else null. For the host it runs on (`local: true`) this is `127.0.0.1` |
| `remoteAddress` | where another machine on the network connects directly (for the local host, its name as `ssh -G <sshAlias>` resolves it); null when only a tunnel reaches the server |
| `sshAlias` | the alias that reaches the host in its current OS, from other machines too: the local host gets its registry alias even though its `via` is null. A tunnel through it works for `direct` endpoints as well |
| `user` | the account `sshAlias` logs in as (for the local host, the account `meshtop watch` runs as), which is the account to sign in to the desktop with |

A client on another machine than the one running `meshtop watch` uses
`remoteAddress`, or a tunnel through `sshAlias` when it is null; `address`
and `access` only hold for the machine running `meshtop watch`. Versions
before this field could send `access: "local"` for the local host; treat it
as `direct` to `127.0.0.1`.

No password, key or other secret is ever emitted, nor where one is kept: the
consumer asks the user for the desktop password.

How it is found: the host's agent lists its listening sockets on those ports
(nothing connects to them there). On macOS that is launchd's Screen Sharing
job (`launchctl print system/com.apple.screensharing`), since macOS 27 hides
other users' sockets from `netstat`. This machine then opens one TCP connection
to `address:port` to tell `direct` from `ssh-tunnel`, at most every two
minutes per endpoint. A host without a listener list (Windows, which runs no
meshtop agent, or a host on an older meshtop) is offered only a port that
answers from here, as `direct`. A host that goes offline or boots another OS
loses its endpoints at once; they come back after the next check (a few
seconds).

## Example session

```
$ meshtop watch
{"type":"snapshot","schemaVersion":1,"meshtop":"0.2.0","at":1797000873245,"intervalMs":1000,"hosts":[{"name":"g815","state":"offline","reason":"linux: tailscale reports g815 offline, last seen 2026-12-11T00:20:00.1Z; windows: tailscale reports windows offline, last seen 2026-12-01T23:33:46.1Z","os":null,"agent":false,"agents":null,"jobs":null,"desktop":[],...},{"name":"mbp14","state":"online","os":"macos","agent":true,"desktop":[{"protocol":"vnc","port":5900,"access":"direct","address":"mbp14.local","sshAlias":"mbp14","user":"kyandesutter"}],...}]}
{"type":"host","schemaVersion":1,"at":1797000878328,"host":{"name":"mbp14","state":"online","os":"macos","via":"mbp14","agent":true,"cpu":5.3,"load":[1.65,2.25,2.64],"memory":{"used":12536446976,"total":17179869184},"agents":[{"kind":"claude","state":"idle","cwd":"/Users/kyandesutter/Developer/meshtop","pid":7735,"user":"kyandesutter","started":null,"cpu":0.5,"mem":236699648}],"jobs":null,"logins":null,...}}
{"type":"host","schemaVersion":1,"at":1797000879420,"host":{"name":"studio","state":"online","os":"macos","agent":true,"logins":[{"user":"kyandesutter","uid":502,"sessions":2,"gui":true,"console":true}],"jobs":[{"id":"macos-27-2-1-install-c","state":"failed","cmd":["sh","-c","softwareupdate --install ..."],"exitCode":13,"needsAuth":false,...}],...}}
^C
```

(Objects shortened with `...`; real lines carry every field in the tables
above.)

## Jobs from a machine client

Jobs are detached and survive the caller. Every command takes `--host <name>`
to act on another host over ssh; the remote host needs a meshtop with the same
flags. With `--json` each prints one JSON object: the job status with
`"schema": "meshtop.job/1"`.

```
meshtop job start --host studio --id <stable-id> --cwd <dir> --owner <thread> --json -- <cmd> <args>...
meshtop job status <id> --host studio --json
meshtop job list --host studio --json          # array of statuses
meshtop job cancel <id> --host studio
meshtop job logs <id> --host studio -n 200 --follow --json
```

Pass a stable `--id`: starting an id that exists reports that job instead of
running it twice, so a retry after a lost reply is safe. Status fields:
`id`, `state` (as above), `record` (`cmd`, `cwd`, `owner`, `host`, `created`,
`started`, `pid`, `user {name, uid}`), `outcome` (`code`, `signal`,
`finished`, `error`, or null while running), `quiet_ms` (since the log last
grew), `log_bytes`, `detail`, `auth`.

`job logs --follow --json` streams:

```
{"type":"log","line":"Compiling meshtop v0.2.0"}
{"type":"log","line":"Finished `dev` profile"}
{"type":"end","status":{"schema":"meshtop.job/1","id":"...","state":"succeeded",...}}
```

It starts with the last `-n` lines, sends each new line as it is written, and
ends with an `end` line once the job has finished. SIGTERM ends it early with
exit 0 and no `end` line. Without `--follow` it sends the last `-n` lines and
the `end` line at once. Exit codes for `status`, `wait` and a finished
`logs`: 0 succeeded, 1 failed, blocked or cancelled, 74 lost, 75 still
running, 76 the host could not be asked (the job's state is unknown, ask
again), 77 needs authorization.

Worktrees are not in the stream (listing them runs git on every repo):
`meshtop worktrees list --host <name> --json` answers on demand.

## Version skew

The stream reads what each host's own meshtop sends. A host on an older
meshtop still streams figures and agents, with `logins` and `jobs` null and
`agents[].started` null, and its desktop endpoints are only the ones that
answer directly from here. Updating meshtop on the host fills them in; no
consumer change is needed.
