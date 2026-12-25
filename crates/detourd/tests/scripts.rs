//! Regression tests for `scripts/resolve-host.sh` and `scripts/authorize-key.sh`.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("macdetour-scripts-{name}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn write_executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn path_with_bin(bin_dir: &Path) -> String {
    let base = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
    format!("{}:{base}", bin_dir.display())
}

fn run_script(script: &str, args: &[&str], env: &[(&str, String)]) -> Output {
    let mut cmd = Command::new("/bin/bash");
    cmd.arg(repo_root().join("scripts").join(script)).args(args);
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().unwrap()
}

#[test]
fn resolve_host_separates_alias_with_double_dash_and_unbrackets_ipv6() {
    let tmp = TempDir::new("resolve");
    let bin = tmp.path().join("bin");
    let log = tmp.path().join("ssh-argv.txt");
    fs::create_dir_all(&bin).unwrap();

    // Stub ssh that records argv and returns a bracketed IPv6 hostname.
    write_executable(
        &bin.join("ssh"),
        &format!(
            "#!/bin/bash\nprintf '%s\\n' \"$@\" > \"{}\"\nprintf 'hostname [2001:db8::1]\\nuser tunnel\\nport 2222\\n'\n",
            log.display()
        ),
    );

    let out = run_script("resolve-host.sh", &["-oProxyCommand=id"], &[("PATH", path_with_bin(&bin))]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let argv: Vec<String> = fs::read_to_string(&log).unwrap().lines().map(String::from).collect();
    assert_eq!(argv, vec!["-G", "--", "-oProxyCommand=id"], "ssh -G must separate alias with --");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "2001:db8::1 tunnel 2222\n");

    // Passing a bracketed IPv6 or user@[ipv6] directly should also unbracket cleanly.
    let out = run_script("resolve-host.sh", &["tunnel@[2001:db8::1]"], &[("PATH", path_with_bin(&bin))]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let argv: Vec<String> = fs::read_to_string(&log).unwrap().lines().map(String::from).collect();
    assert_eq!(argv, vec!["-G", "--", "tunnel@2001:db8::1"]);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "2001:db8::1 tunnel 2222\n");
}

#[test]
fn resolve_host_with_real_ssh_rejects_option_injection_and_handles_bracketed_ipv6() {
    let bad = run_script("resolve-host.sh", &["-oProxyCommand=id"], &[]);
    assert!(!bad.status.success(), "real ssh -G -- must reject leading-dash alias");

    let v6 = run_script("resolve-host.sh", &["tunnel@[2001:db8::1]"], &[]);
    assert!(v6.status.success(), "stderr: {}", String::from_utf8_lossy(&v6.stderr));
    let fields: Vec<&str> = std::str::from_utf8(&v6.stdout).unwrap().split_whitespace().collect();
    assert_eq!(fields.len(), 3);
    assert_eq!(fields[0], "2001:db8::1");
    assert_eq!(fields[1], "tunnel");
}

#[test]
fn authorize_key_passes_double_dash_and_unbrackets_ipv6() {
    let tmp = TempDir::new("auth-args");
    let bin = tmp.path().join("bin");
    let log = tmp.path().join("ssh-argv.txt");
    let pub_key = tmp.path().join("id_ed25519.pub");
    fs::create_dir_all(&bin).unwrap();
    fs::write(
        &pub_key,
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITestKeyBodyForUnitTestOnly0000000000000000= macdetour@test\n",
    )
    .unwrap();

    write_executable(&bin.join("ssh"), &format!("#!/bin/bash\nprintf '%s\\n' \"$@\" > \"{}\"\n", log.display()));

    let env = [("PATH", path_with_bin(&bin)), ("MACDETOUR_PUB_KEY", pub_key.display().to_string())];

    let out = run_script("authorize-key.sh", &["-oProxyCommand=id"], &env);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let argv: Vec<String> = fs::read_to_string(&log).unwrap().lines().map(String::from).collect();
    let dash_pos = argv.iter().position(|a| a == "--").expect("ssh must receive -- before alias");
    assert_eq!(argv.get(dash_pos + 1).map(String::as_str), Some("-oProxyCommand=id"));

    for (input, expected) in [("[2001:db8::1]", "2001:db8::1"), ("tunnel@[2001:db8::1]", "tunnel@2001:db8::1")] {
        let out = run_script("authorize-key.sh", &[input], &env);
        assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
        let argv: Vec<String> = fs::read_to_string(&log).unwrap().lines().map(String::from).collect();
        let dash_pos = argv.iter().position(|a| a == "--").expect("ssh must receive -- before alias");
        assert_eq!(argv.get(dash_pos + 1).map(String::as_str), Some(expected));
    }
}

#[test]
fn authorize_key_safely_installs_pubkey_with_quotes_and_prevents_remote_injection() {
    let tmp = TempDir::new("auth-remote");
    let bin = tmp.path().join("bin");
    let fake_home = tmp.path().join("remote-home");
    let sentinel = tmp.path().join("pwned");
    let pub_key = tmp.path().join("id_ed25519.pub");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(&fake_home).unwrap();

    let pub_line = format!(
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITestKeyBodyForUnitTestOnly0000000000000000= O'Brien'; touch \"{}\"; echo ' $(id) `uname`",
        sentinel.display()
    );
    fs::write(&pub_key, format!("{pub_line}\n")).unwrap();

    // Stub ssh that verifies `--` precedes the host and executes the remote command
    // under `/bin/sh -c` with stdin forwarded, matching how sshd runs remote commands.
    write_executable(
        &bin.join("ssh"),
        &format!(
            "#!/bin/bash\nset -euo pipefail\nwhile [[ $# -gt 0 ]]; do\n  case \"$1\" in\n    --) shift; break ;;\n    -*) shift ;;\n    *) echo 'missing -- before host' >&2; exit 99 ;;\n  esac\ndone\nhost=\"$1\"; shift\ncmd=\"$1\"\nHOME=\"{}\" /bin/sh -c \"$cmd\"\n",
            fake_home.display()
        ),
    );

    let env = [("PATH", path_with_bin(&bin)), ("MACDETOUR_PUB_KEY", pub_key.display().to_string())];

    let first = run_script("authorize-key.sh", &["example-host"], &env);
    assert!(first.status.success(), "stderr: {}", String::from_utf8_lossy(&first.stderr));
    assert!(!sentinel.exists(), "remote shell injection executed!");

    let expected_entry = format!("restrict,port-forwarding,command=\"/usr/bin/false\" {pub_line}");
    let auth_keys = fake_home.join(".ssh/authorized_keys");
    let content = fs::read_to_string(&auth_keys).unwrap();
    assert_eq!(content, format!("{expected_entry}\n"));

    // Running a second time must be idempotent and not fail with SIGPIPE/pipefail.
    let second = run_script("authorize-key.sh", &["example-host"], &env);
    assert!(second.status.success(), "second run stderr: {}", String::from_utf8_lossy(&second.stderr));
    assert!(!sentinel.exists(), "remote shell injection executed on second run!");
    assert_eq!(fs::read_to_string(&auth_keys).unwrap(), format!("{expected_entry}\n"));
}

#[test]
fn authorize_key_rejects_multiline_and_malformed_pubkeys() {
    let tmp = TempDir::new("auth-bad");
    let bin = tmp.path().join("bin");
    let marker = tmp.path().join("ssh-called");
    fs::create_dir_all(&bin).unwrap();
    write_executable(&bin.join("ssh"), &format!("#!/bin/bash\ntouch \"{}\"\n", marker.display()));

    let cases = [
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITestKeyBody= one\nssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIEvilKey= two\n",
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITestKeyBody= cr\r\n",
        "command=\"/bin/sh\" ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITestKeyBody= bad\n",
        "-badtype AAAAC3NzaC1lZDI1NTE5AAAAITestKeyBody= bad\n",
        "ssh-ed25519 not$base64 bad\n",
    ];
    for (i, contents) in cases.iter().enumerate() {
        let pub_key = tmp.path().join(format!("bad-{i}.pub"));
        fs::write(&pub_key, contents).unwrap();
        let out = run_script(
            "authorize-key.sh",
            &["example-host"],
            &[("PATH", path_with_bin(&bin)), ("MACDETOUR_PUB_KEY", pub_key.display().to_string())],
        );
        assert!(!out.status.success(), "case {i} should be rejected");
        assert!(!marker.exists(), "case {i} must fail before invoking ssh");
    }
}
