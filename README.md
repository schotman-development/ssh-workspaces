# sshw

A terminal workspace manager where every workspace is an SSH host.

If you know [Herdr](https://herdr.dev/), you know the shape: a sidebar of
workspaces, tabs, splits, a prefix key, sessions that survive detaching. Herdr
gives each workspace to an AI agent. `sshw` gives each workspace to a machine.

It is **not** a file manager, an editor, or a terminal. It owns none of those. It
is the chrome around them, plus the SSH plumbing that makes running them against
a remote host cheap.

## The workflow it exists for

Open a workspace for a host. Browse that host's filesystem with
[Yazi](https://yazi-rs.github.io/). Land on a directory. Press `prefix+e`.
[Fresh](https://getfresh.dev/) opens as an IDE on that exact directory, editing
the remote files by downloading and uploading them.

```
┌─ hosts ────┬─ prod · ~/srv/api ─────────────────────────┐
│▸ prod   ●  │ ┌ yazi @ prod ──────┐┌ fresh → ssh://prod ┐│
│  staging ○ │ │ ▸ src/            ││  1 use axum::…     ││
│  pi      ● │ │ ▸ tests/          ││  2                 ││
│            │ │   Cargo.toml      ││  3 #[tokio::main]  ││
│ ── panes ──│ │   README.md       ││  4 async fn main() ││
│  1 yazi    │ └───────────────────┘└────────────────────┘│
│  2 fresh   │                                            │
└────────────┴────────────────────────────────────────────┘
```

### Why the two apps run in different places

Yazi runs **on the host**. A file browser belongs where the files are: no sync
layer, no FUSE mount, no cache to go stale, and previews use the host's own
tools.

Fresh runs **locally**, pointed at `ssh://host/path`. Fresh already implements
remote editing — it transfers only the diff, and it runs the integrated terminal
and language servers on the remote side. Downloading and uploading files is
exactly what it does, so `sshw` does not reimplement it.

The join between them is Yazi's own event bus. `sshw` holds a long-lived
`ya sub cd,hover` subscription per host over the shared SSH connection, so it
always knows what every Yazi pane is looking at. `prefix+e` is a local lookup,
not a round trip.

One `ControlMaster` connection per host carries all of it, so you authenticate
once and every later pane, probe, and subscription starts instantly.

### Why detaching is safe

A background server owns every pty and every connection. The client owns only
pixels: a mirror of the session and one VT parser per pane, fed by the server's
raw byte stream. Nothing the panes depend on lives in the thing you close, so
closing it costs nothing.

Pane output crosses the socket as **raw bytes**, tapped before the server's own
parser — re-encoding a parsed grid would lose exactly the sequences Yazi and
Fresh rely on: alternate screen, mouse modes, bracketed paste. On attach the
server replays each pane's current screen, which is why reattaching shows a
populated terminal rather than a blank one waiting for a keystroke.

## Status

**Usable.** The loop above works end to end: open a host, browse it with Yazi,
press `prefix+e`, and Fresh opens on that remote path with its own file
explorer, its remote grep, and language servers running host-side.

Working: hosts read from `~/.ssh/config`, one `ControlMaster` per host opened in
the background, remote shells, Yazi panes on the host, local Fresh panes on
`ssh://` targets, the live handoff, tabs, recursive splits, zoom, a host picker,
and a sidebar showing connection state and the live remote path.

`prefix+q` detaches rather than quitting: the panes keep running in a background
server, and `sshw` brings them back with every terminal repainted from replay.
Close the laptop lid, lose the wifi, kill the terminal — the remote shells, the
Yazi and the editor are all still there.

Configuration works: twelve built-in themes plus `[theme.custom]` token
overrides (Herdr's token names are accepted, so a palette pastes across),
per-host `[hosts.<alias>]` blocks for start directory, sidebar colour and
per-host commands, rebindable actions, and `[[keys.command]]` custom commands
that open a pane or run detached, locally or on the host.

`sshw --default-config` prints an annotated file where every setting is real —
a test parses it, uncomments it, and validates it, so the example can never
document something that does not exist.

Not yet: sessions are not persisted across a *server* restart, so a reboot loses
them. No mouse support.

See `docs/cli-contracts.md` for the verified behaviour of the tools this builds
on — including the one that bites: Fresh's advertised `user@host:path` syntax
silently opens a *local* file, so `sshw` only ever emits the `ssh://` form.

## Use

```sh
sshw                      # attach, starting a server if none is running
sshw prod                 # open a host straight away
sshw --session work prod  # a second, independent session
sshw sessions             # what is running in the background
sshw sessions --kill work # stop a session and everything it owns
sshw hosts                # what sshw found in ~/.ssh/config
sshw probe prod           # is it reachable, and does it have yazi?
sshw explain prod ~/srv   # the exact commands, without running them
sshw --default-config     # an annotated config where every setting works
```

| Key | |
| --- | --- |
| `prefix+w` | open a host |
| `prefix+y` | Yazi pane, **on the host** |
| `o` *(in Yazi)* | open the highlighted file or directory in your editor |
| `prefix+e` | same, from anywhere in the tab |
| `prefix+enter` | shell on the host |
| `prefix+v` / `prefix+-` | split vertical / horizontal |
| `prefix+h j k l` | focus pane |
| `prefix+z` / `prefix+x` | zoom / close pane |
| `prefix+c` / `n` / `p` | new tab / next / previous |
| `prefix+q` | **detach** — panes keep running, `sshw` reattaches |
| `prefix+?` | everything else |

The prefix is `ctrl+b`, as in Herdr and tmux. Press it twice to send a literal
`ctrl+b` to the pane.

`o` is Yazi's own open key, and it would normally run the *host's* `$EDITOR` —
vim, in the pane, editing the file locally to itself. sshw installs a shim at
`~/.cache/sshw/open` on the host and points `$EDITOR` at it; the shim edits
nothing, it just hands the path back so your editor opens it over `ssh://`.
Delete the file and the host is as it was.

## Install

Prebuilt binaries are attached to every
[release](https://github.com/schotman-development/ssh-workspaces/releases).

| Platform | Asset |
| --- | --- |
| Linux, Intel/AMD | `sshw-x86_64-unknown-linux-musl.tar.gz` |
| Linux, ARM | `sshw-aarch64-unknown-linux-musl.tar.gz` |
| macOS, Apple Silicon | `sshw-aarch64-apple-darwin.tar.gz` |
| macOS, Intel | `sshw-x86_64-apple-darwin.tar.gz` |

```sh
# pick your asset from the table above
curl -sSL https://github.com/schotman-development/ssh-workspaces/releases/latest/download/sshw-aarch64-apple-darwin.tar.gz | tar xz
```

The Linux builds are fully static — no glibc, no runtime, any distro. The macOS
builds link only against system libraries, so they need no Homebrew.

macOS will quarantine a binary downloaded with a browser. Either fetch it with
`curl` as above, or clear the flag:

```sh
xattr -d com.apple.quarantine sshw
```


## Build

```sh
cargo build --release
cargo test --workspace
```

On macOS that is all there is to it. On Linux, the release targets are musl, and
they need no C toolchain and no cross compiler — `rust-lld` ships inside the Rust
toolchain and links against a self-contained musl sysroot:

```sh
cargo build --release --target x86_64-unknown-linux-musl
cargo build --release --target aarch64-unknown-linux-musl   # cross-links from x86_64
```

If your Linux box has no C toolchain at all, the host gnu target cannot link, so
pass `--target x86_64-unknown-linux-musl` for every build — or set it as your
personal default in `~/.cargo/config.toml`, outside version control. The
committed `.cargo/config.toml` deliberately pins no default target, because
doing so would break the build on macOS.

The SSH integration tests want a reachable host aliased `lo-test`. They skip
themselves rather than fail when there isn't one, so a plain `cargo test` is green
on any machine.

## Layout

| Crate | What it does |
| --- | --- |
| `sshw` | binary: CLI, background server, attaching client |
| `sshw-proto` | wire protocol, session model, recursive pane-tree layout |
| `sshw-term` | PTY spawning, VT parsing, the ratatui terminal widget |
| `sshw-ssh` | `~/.ssh/config`, ControlMaster lifecycle, Yazi event subscription |

## Requirements

Runs on Linux and macOS. Windows is not supported: sshw is built on unix ptys
and unix-domain control sockets throughout.

**Locally**, wherever you run sshw:

- `ssh` (OpenSSH) — preinstalled on both platforms
- [`fresh`](https://getfresh.dev/)

**On each host** you want to browse:

- [`yazi`](https://yazi-rs.github.io/) and its `ya` companion binary

The host needs nothing else — no agent, no daemon, no sshw installed remotely.
