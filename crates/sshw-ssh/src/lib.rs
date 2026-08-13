//! Everything in `sshw` that talks to a remote host.
//!
//! There is deliberately no SSH protocol implementation here. Every connection
//! is made by executing the system `ssh` binary, because reusing the user's
//! `~/.ssh/config` — `ProxyJump`, `IdentityFile`, agent forwarding, hardware
//! keys, `Match exec` rules, whatever they have — *is* the product. A Rust SSH
//! client would understand a fraction of that and silently behave differently
//! from the `ssh` the user tested by hand.
//!
//! The four pieces:
//!
//! - [`config`] reads `~/.ssh/config` so the sidebar can list hosts. It parses
//!   just enough for display; connection semantics stay with `ssh`.
//! - [`master`] owns one `ControlMaster` per host, so every later command,
//!   probe and pane costs no handshake and authenticates zero times.
//! - [`probe`] asks a freshly connected host what it can do — most importantly
//!   its `$HOME` (Fresh's `ssh://` URLs cannot contain `~`) and where `yazi`
//!   and `ya` actually live.
//! - [`events`] holds a long-lived `ya sub cd,hover` over that master and turns
//!   it into a live picture of every Yazi on the host. That is what makes the
//!   Yazi → Fresh handoff a local lookup instead of a round trip.

pub mod config;
pub mod events;
pub mod master;
pub mod opener;
pub mod probe;

pub use config::{SshHost, hosts};
pub use events::{ClientId, EventKind, SubMessage, YaziEvent, YaziSub, YaziTracker};
pub use master::{ConnState, Master, Output, exec, ssh_argv, ssh_argv_tty};
pub use opener::{install as install_opener, requested_path};
pub use probe::{HostCaps, ProbeCache, probe};
