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

## Status

**Early.** The foundation crates are landing; the client is not usable yet. See
`docs/cli-contracts.md` for the verified behaviour of the tools this builds on —
including the one that bites: Fresh's advertised `user@host:path` syntax silently
opens a *local* file, so `sshw` only ever emits the `ssh://` form.

## Build

No C toolchain required. The workspace links with `rust-lld` against a
self-contained musl sysroot and produces a single static binary.

```sh
cargo build --release
```

## Layout

| Crate | What it does |
| --- | --- |
| `sshw` | binary: CLI, background server, client TUI |
| `sshw-proto` | wire protocol, session model, recursive pane-tree layout |
| `sshw-term` | PTY spawning, VT parsing, the ratatui terminal widget |
| `sshw-ssh` | `~/.ssh/config`, ControlMaster lifecycle, Yazi event subscription |

## Requirements

- `ssh` (OpenSSH) locally
- [`fresh`](https://getfresh.dev/) locally
- [`yazi`](https://yazi-rs.github.io/) and `ya` **on each host** you want to browse
