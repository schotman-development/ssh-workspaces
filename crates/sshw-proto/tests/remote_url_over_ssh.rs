//! The one claim in this crate a unit test cannot check: that the string
//! [`RemoteUrl`] builds actually names the file the user meant, on a real host.
//!
//! Everything else here is pure logic, but the `ssh://` contract is only true if
//! the *host's* idea of `$HOME` and ours agree, and the only way to know that is
//! a genuine round trip. This targets the `lo-test` alias from
//! `docs/cli-contracts.md` and skips itself cleanly anywhere it is absent, so
//! `cargo test` still passes on a machine without it.

use std::process::Command;

use sshw_proto::RemoteUrl;

const HOST: &str = "lo-test";

/// Run one shell command on the host, returning stdout on success.
///
/// A single string, not an argv: `ssh` flattens its arguments with spaces and
/// the *remote* shell re-splits them, so passing pre-split words only looks like
/// it works until one contains a space.
fn ssh(command: &str) -> Option<String> {
    let out = Command::new("ssh")
        .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=5", HOST])
        .arg(command)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn host_available() -> bool {
    ssh("true").is_some()
}

/// Single-quote for the remote shell.
fn shq(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

#[test]
fn resolved_urls_name_real_files_on_a_real_host() {
    if !host_available() {
        eprintln!("skipping: `ssh {HOST}` is not usable here");
        return;
    }

    // The probe sshw performs once per connection and caches on the workspace.
    let home = ssh(r#"printf %s "$HOME""#).expect("probe $HOME");
    assert!(
        home.starts_with('/'),
        "remote $HOME is not absolute: {home:?}"
    );

    let name = format!(".sshw-proto-{}.txt", std::process::id());
    let body = "the bytes fresh should load";
    ssh(&format!(
        r#"printf %s {} > "$HOME"/{}"#,
        shq(body),
        shq(&name)
    ))
    .expect("create probe file");

    // What `prefix+e` does: take a `~`-relative path and the cached home, and
    // produce the target Fresh is spawned with.
    let url = RemoteUrl::resolve(HOST, Some(&home), &format!("~/{name}")).expect("resolve");
    assert_eq!(url.to_string(), format!("ssh://{HOST}{home}/{name}"));
    assert_eq!(url.file_name(), Some(name.as_str()));

    // The absolute path inside the URL is that file, on the host.
    let seen = ssh(&format!("cat {}", shq(url.path())))
        .expect("read the file back through the resolved path");
    assert_eq!(seen, body);

    // And the form we must never emit points at nothing here — which is exactly
    // why it is dangerous: Fresh opens it as an empty *local* buffer instead of
    // failing. See docs/cli-contracts.md.
    let scp_style = format!("{HOST}:{}", url.path());
    assert!(
        !std::path::Path::new(&scp_style).exists(),
        "the scp-style form would silently create a local file"
    );
    assert!(
        scp_style.parse::<RemoteUrl>().is_err(),
        "RemoteUrl must refuse to represent the scp-style form"
    );

    ssh(&format!("rm -f {}", shq(url.path())));
}

#[test]
fn a_directory_target_is_the_project_form_fresh_expects() {
    if !host_available() {
        eprintln!("skipping: `ssh {HOST}` is not usable here");
        return;
    }
    let home = ssh(r#"printf %s "$HOME""#).expect("probe $HOME");

    // Directories open as projects; the URL shape is identical, which is why
    // the handoff never has to know which of the two it is holding.
    let url = RemoteUrl::resolve(HOST, Some(&home), "~/.").expect("resolve");
    assert_eq!(url.to_string(), format!("ssh://{HOST}{home}"));
    assert!(
        ssh(&format!("test -d {}", shq(url.path()))).is_some(),
        "{} is not a directory on the host",
        url.path()
    );
}
