# CLI contracts

Ground truth for the two apps `sshw` wraps. Every command below was **run**, not
read off a website. Versions: `yazi 26.5.6`, `ya 26.5.6`, `fresh 0.4.9`,
`ssh` OpenSSH (host `lo-test` = 127.0.0.1 loopback).

Re-verify with `xtask contracts` after upgrading either app.

## Fresh

### Remote editing — use `ssh://`, never scp-style

The scp-style form advertised in `fresh --help` **does not work** in 0.4.9:

```
fresh lo-test:/home/claude/sshw-probe.txt     # ✗ status bar reads "Local", buffer EMPTY
fresh ssh://lo-test/home/claude/sshw-probe.txt # ✓ "Connecting via SSH to claude@lo-test...",
                                               #   content loaded, status bar reads "claude@lo-test"
```

`host:path` silently opens a *local* file literally named `host:path` instead of
failing. It loses work. **`sshw` must only ever emit the `ssh://` form.**

Syntax: `ssh://[user@]host[:port]/abs/path[:line[:col]]`

- The path must be **absolute**. `~` is not expanded — resolve it host-side first
  (`ssh <host> -- printf %s "$HOME"`) and cache per host.
- The host component accepts an `~/.ssh/config` alias, so `ProxyJump`,
  `IdentityFile`, and friends are honoured by Fresh's own ssh.

### Remote directories open as projects

```
fresh ssh://lo-test/home/claude/repositories/tui-notes
```

Opens a project with the file-explorer sidebar (`Ctrl+E`) titled `[lo-test]`,
listing the remote tree. Status bar: `claude@lo-test`. Files, the integrated
terminal, and LSP servers all run **on the remote host**.

First open of a folder containing `Cargo.toml` (or similar) raises a modal
**SECURITY WARNING** offering Trust / Keep Restricted / Block. It defaults to
Restricted, which disables LSP. `sshw` must not swallow this modal — it is the
user's decision — but should mention it in the toast when it opens the first
editor pane for a host.

### Daemon

```
fresh --cmd daemon new NAME              # start named daemon
fresh --cmd daemon list                  # list running daemons
fresh --cmd daemon open-file NAME FILES  # open into an existing daemon (--wait blocks)
fresh --cmd daemon kill NAME
fresh -a NAME                            # attach interactively
```

`NAME` of `.` targets the daemon for the current working directory, and is
auto-started if absent. `sshw` uses one daemon per workspace, named after the
host alias, so repeated handoffs land in the same IDE session.

### Other surface worth knowing

- `fresh --cmd script <api|check|run|types>` — drive a *running* editor with
  TypeScript. The richest integration hook if `open-file` proves too blunt.
- `fresh --cmd config paths` — config at `~/.config/fresh/config.json`, plugins,
  themes, grammars; data at `~/.local/share/fresh`.
- `--no-upgrade-check` disables telemetry/upgrade pings; `sshw` passes it always.
- `--safe` / `--no-init` / `--no-plugins` are the recovery flags to suggest if an
  editor pane wedges.

## Yazi

```
yazi [ENTRIES]...
  --cwd-file <F>        write cwd on exit
  --chooser-file <F>    write selection when "open" fires
  --client-id <N>       globally unique instance id  ← sshw generates one per pane
  --local-events <K>    report local events to stdout
  --remote-events <K>   report remote events to stdout
```

### `ya` — the control channel

```
ya emit <NAME> [ARGS]        # action → current instance
ya emit-to <RECEIVER> <NAME> [ARGS]
ya exec <NAME> [ARGS]        # action → current instance, prints result
ya sub <KINDS>               # subscribe to messages from all remote instances
ya pub / ya pub-to           # publish (--str | --json | --list)
ya pkg                       # package manager
```

### The handoff mechanism (verified)

`ya sub` streams events from every Yazi on the host to any process — including
one reached over SSH. Verified live:

```console
$ ssh lo-test 'ya sub cd,hover'
cd,0,987654321,{"tab":1,"url":"/home/claude/repositories/tui-notes"}
hover,0,987654321,{"tab":1,"url":"/home/claude/repositories/tui-notes/crates"}
cd,0,987654321,{"tab":1,"url":"/home/claude/repositories/aria"}
hover,0,987654321,{"tab":1,"url":"/home/claude/repositories/aria/app_flutter"}
```

Line format: `kind,receiver,sender,{json}` where `sender` is the `--client-id`.

So `sshw` does **not** poll. It holds one long-lived
`ssh <host> -- ya sub cd,hover` per connected host over the shared master
connection, and always knows the live cwd and hovered entry of every Yazi pane.
`prefix+e` is then a zero-round-trip local lookup, and the sidebar can display
the remote path live.

The reverse direction works too, which gives us "point Yazi at what Fresh has
open":

```console
$ ssh lo-test 'ya emit-to 987654321 cd /home/claude/repositories/aria'
```

### Custom DDS kinds are refused

The obvious way to let Yazi *ask* sshw to open something would be a custom
message kind. It does not work — only the built-in kinds cross the bus:

```console
$ ya pub-to 555000111 sshw-open --str /home/claude/notes.md
Cannot send message: Receiver `555000111` does not have the ability to
receive `sshw-open` messages.
```

Same failure with `YAZI_ID` set and plain `ya pub`. So the open request has to
travel some other way.

### `$EDITOR` and the open request

Pressing `o` in Yazi runs `$EDITOR`. Yazi is on the host, so that is the *host's*
`$EDITOR` — vim, inside the pane, editing the file locally to itself. Exactly
what sshw exists to avoid.

sshw installs a shim at `$HOME/.cache/sshw/open` on the host and starts the
browser pane with `env EDITOR=<shim> VISUAL=<shim> yazi …`. `env` rather than
ssh's `SendEnv`, because that needs a matching `AcceptEnv` in the host's sshd
config, which is not ours to change.

The shim edits nothing. It writes the absolute path into the pane's terminal
title and exits:

```sh
printf '\033]2;sshw-open:%s\007' "$path"
```

sshw already parses every byte those panes emit and already tracks their titles
for pane labels, so this needs no second connection, no reverse tunnel, and no
port. Verified to survive `ssh -tt` intact:

```console
$ ssh -tt lo-test -- '/tmp/shimtest.sh /home/claude/repositories/tui-notes'
^[]2;sshw-open:/home/claude/repositories/tui-notes^G
```

The shim sleeps briefly before exiting: Yazi repaints and sets its own title
again the moment it returns, and without the pause that is a race. That the
title *does* get overwritten is what re-arms the pane, so the same file can be
opened twice in a row.

This also fixes directories, which `--cwd-file` and hover tracking handle but
Yazi's own `o` did not: the opener receives the hovered entry whether it is a
file or a directory, and Fresh opens either.

## SSH

One `ControlMaster` per host; every later `ssh`/`ya`/probe reuses it, so spawns
cost no handshake and authentication happens once.

```
ssh -M -N -f -o ControlPath=$XDG_RUNTIME_DIR/sshw/<host>.sock \
       -o ControlPersist=10m -o BatchMode=yes <host>
ssh -O check -o ControlPath=... <host>     # health
ssh -O exit  -o ControlPath=... <host>     # teardown
```

Note Fresh spawns its **own** ssh connection for `ssh://` targets; it does not
share our master unless the user's `~/.ssh/config` sets `ControlMaster auto` +
a matching `ControlPath`. `sshw` should offer to write that stanza, since it
makes editor panes open instantly too.

## Test fixtures on this machine

`~/.ssh/config` has a `lo-test` block (127.0.0.1, key `~/.ssh/id_ed25519`,
already in `authorized_keys`; sshd listens on `:22`). It is a real SSH round
trip and is what the integration tests target.
