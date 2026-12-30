//! End-to-end tests of the real binary over the real protocol, without ssh ("loopback"): the
//! project's `mirako.toml` sets `ssh = ["sh", "-c", "exec <bin> serve"]`, so the client starts the
//! agent as a local child and the ssh arguments it appends become `$0..$n` of the script.
//!
//! Hermetic: every child runs with `HOME` and `GRADLE_USER_HOME` inside the test's scratch dir, so
//! the global config, both index caches and the Gradle retention script never touch the real ones.

#![cfg(unix)] // the loopback "ssh" is `sh`, and the sandbox is `HOME`

use mirako::proto::{read_frame, write_frame, Req, Resp};
use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_mirako");

fn write(root: &Path, rel: &str, bytes: &[u8]) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, bytes).unwrap();
}

fn read(path: &Path) -> Vec<u8> {
    fs::read(path).unwrap_or_else(|e| panic!("reading {}: {e}", path.display()))
}

fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

/// A scratch dir holding a fake `home`, the shared `remote` folder and any number of projects.
struct Scratch {
    _dir: TempDir,
    path: PathBuf,
}

impl Scratch {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        // canonical, or the remote path the client rewrites (/var/…) differs from the agent's $PWD (/private/var/…)
        let path = dir.path().canonicalize().unwrap();
        fs::create_dir_all(path.join("home")).unwrap();
        Self { _dir: dir, path }
    }

    fn home(&self) -> PathBuf {
        self.path.join("home")
    }

    fn remote_folder(&self) -> PathBuf {
        self.path.join("remote")
    }

    fn gradle_home(&self) -> PathBuf {
        self.path.join("gradle")
    }

    /// The agent's index cache for the mirror `canon` (`Index::cache_path` under the fake HOME).
    fn agent_idx(&self, canon: &Path) -> PathBuf {
        let key = blake3::hash(canon.to_string_lossy().as_bytes()).to_hex();
        let cache = if cfg!(target_os = "macos") {
            self.home().join("Library/Caches")
        } else {
            self.home().join(".cache")
        };
        cache.join("mirako").join(format!("{}.idx", &key[..16]))
    }

    /// A project `<scratch>/<name>` with the loopback `mirako.toml` plus `extra` lines.
    fn project(&self, name: &str, extra: &str) -> Proj<'_> {
        let root = self.path.join(name);
        fs::create_dir_all(&root).unwrap();
        let p = Proj {
            scratch: self,
            remote: self.remote_folder().join(name),
            root,
        };
        p.config(extra);
        p
    }

    /// `mirako <args…>` inside the sandbox, not started yet.
    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.args(args)
            .current_dir(&self.path)
            .env("HOME", self.home())
            .env("GRADLE_USER_HOME", self.gradle_home())
            // on Linux the cache dir follows this one before `HOME`
            .env_remove("XDG_CACHE_HOME")
            .env_remove("MIRAKO_LOCAL")
            .env_remove("MIRAKO_REMOTE")
            .env_remove("MIRAKO_USAGE")
            .env("MIRAKO_RETRY_PAUSE", "0")
            .env_remove("PWD");
        cmd
    }

    fn mirako(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }
}

struct Proj<'a> {
    scratch: &'a Scratch,
    root: PathBuf,
    /// the mirror on the "remote": `remote_folder/<name of root>`
    remote: PathBuf,
}

impl Proj<'_> {
    /// Rewrites `mirako.toml`; a key in `extra` replaces the default one of the same name.
    fn config(&self, extra: &str) {
        let defaults = [
            ("host", "\"loop\"".to_string()),
            ("remote_folder", format!("{:?}", self.scratch.remote_folder().to_str().unwrap())),
            ("remote_bin", format!("{BIN:?}")),
            ("ssh", format!("[\"sh\", \"-c\", {:?}]", format!("exec {BIN} serve"))),
            ("fallback", "false".into()),
            ("gc_days", "0".into()),
            ("gc_after_pull", "[]".into()),
            ("exclude_local", "[\"build\"]".into()),
            ("exclude_remote", "[\"src\"]".into()),
            ("exclude_common", "[\".git\", \"mirako.toml\", \".DS_Store\"]".into()),
        ];
        let overridden = |k: &str| extra.lines().any(|l| l.split('=').next().map(str::trim) == Some(k));
        let mut text: String = defaults
            .iter()
            .filter(|(k, _)| !overridden(k))
            .map(|(k, v)| format!("{k} = {v}\n"))
            .collect();
        text.push_str(extra);
        text.push('\n');
        fs::write(self.root.join("mirako.toml"), text).unwrap();
    }

    /// A `mirako.toml` whose "ssh" is `between_client_and_agent`: see there for `cut` and `hook`.
    fn between(&self, cut: &str, hook: &str) {
        fs::write(self.scratch.path.join("hook.sh"), hook).unwrap();
        let script = format!(
            "BETWEEN={:?} CUT={cut:?} exec {:?} --exact between_client_and_agent --nocapture 3>&1 >/dev/null",
            self.scratch.path,
            std::env::current_exe().unwrap()
        );
        self.config(&format!("ssh = [\"sh\", \"-c\", {script:?}]"));
    }

    fn mirako(&self, args: &[&str]) -> Output {
        self.scratch.mirako(args)
    }

    /// `mirako <sub> --project <root> [rest…]`
    fn sub(&self, sub: &str, rest: &[&str]) -> Output {
        let root = self.root.to_str().unwrap();
        let mut args = vec![sub, "--project", root];
        args.extend_from_slice(rest);
        self.mirako(&args)
    }

    /// `mirako run --project <root> [flags…] -- <cmd…>`
    fn run(&self, flags: &[&str], cmd: &[&str]) -> Output {
        let mut rest = flags.to_vec();
        rest.push("--");
        rest.extend_from_slice(cmd);
        self.sub("run", &rest)
    }

    /// `run` that must exit 0; returns stdout.
    fn run_ok(&self, flags: &[&str], cmd: &[&str]) -> String {
        let out = self.run(flags, cmd);
        assert_eq!(out.status.code(), Some(0), "{}", show(&out));
        stdout(&out)
    }

    fn write(&self, rel: &str, bytes: &[u8]) {
        write(&self.root, rel, bytes)
    }
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn show(o: &Output) -> String {
    format!("status {:?}\n--- stdout\n{}--- stderr\n{}", o.status, stdout(o), stderr(o))
}

/// The summary line starting with `prefix` (`push`, `pull`, `exec`, `gc`, `total`).
fn line<'a>(out: &'a str, prefix: &str) -> &'a str {
    out.lines()
        .find(|l| l.split_whitespace().next() == Some(prefix))
        .unwrap_or_else(|| panic!("no `{prefix}` line in\n{out}"))
}

/// `push   {files} files ({deltas} as delta), {bytes} ({wire} on the wire), …` → (files, deltas, wire);
/// a line that names no files (`push   up to date, …`) counts none
fn counts(l: &str) -> (usize, usize, String) {
    let w: Vec<&str> = l.split_whitespace().collect();
    if !w[2].starts_with("file") {
        return (0, 0, String::new());
    }
    let deltas = if w[4] == "as" {
        w[3].trim_start_matches('(').parse().unwrap()
    } else {
        0
    };
    let on = w.iter().position(|s| *s == "on").unwrap_or_else(|| panic!("{l}"));
    (
        w[1].parse().unwrap(),
        deltas,
        format!("{} {}", w[on - 2].trim_start_matches('('), w[on - 1]),
    )
}

#[test]
fn cold_run_pushes_sources_runs_the_command_and_pulls_outputs() {
    let s = Scratch::new();
    let p = s.project("app", "");
    p.write("src/a.txt", b"alpha\n");
    p.write("src/sub/b.txt", b"beta\n");
    p.write("build/old.bin", b"stale");
    p.write("gradlew", b"#!/bin/sh\n");
    fs::set_permissions(p.root.join("gradlew"), fs::Permissions::from_mode(0o755)).unwrap();
    symlink("a.txt", p.root.join("src/link")).unwrap();

    let out = p.run_ok(
        &[],
        &[
            "sh",
            "-c",
            "mkdir -p build/outputs && cat src/a.txt src/sub/b.txt > build/outputs/out.txt && echo \"built in $PWD\"",
        ],
    );
    assert!(out.contains(&format!("built in {}\n", p.root.display())), "{out}");
    assert!(!out.contains(p.remote.to_str().unwrap()), "remote path not rewritten:\n{out}");
    for prefix in ["push", "pull", "total"] {
        line(&out, prefix);
    }
    assert!(line(&out, "exec").starts_with("exec   exit 0"), "{out}");

    assert_eq!(read(&p.remote.join("src/a.txt")), b"alpha\n");
    assert_eq!(read(&p.remote.join("src/sub/b.txt")), b"beta\n");
    assert_eq!(fs::read_link(p.remote.join("src/link")).unwrap(), Path::new("a.txt"));
    let mode = fs::metadata(p.remote.join("gradlew")).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode, 0o755);
    assert!(!p.remote.join("build/old.bin").exists());
    assert!(!p.remote.join("mirako.toml").exists());

    assert_eq!(read(&p.root.join("build/outputs/out.txt")), b"alpha\nbeta\n");
    assert_eq!(read(&p.root.join("build/old.bin")), b"stale", "pull never deletes locally");
}

#[test]
fn warm_run_sends_nothing() {
    let s = Scratch::new();
    let p = s.project("app", "");
    p.write("src/a.txt", b"alpha\n");
    p.run_ok(&[], &["sh", "-c", "mkdir -p build && cp src/a.txt build/a.out"]);

    let out = p.run_ok(&[], &["true"]);
    assert!(line(&out, "push").starts_with("push   up to date, "), "{out}");
    assert!(line(&out, "pull").starts_with("pull   up to date, "), "{out}");
}

#[test]
fn changes_and_deletes_are_mirrored_and_the_exit_code_propagates() {
    let s = Scratch::new();
    let p = s.project("app", "");
    p.write("src/a.txt", b"alpha\n");
    p.write("src/sub/b.txt", b"beta\n");
    p.run_ok(&[], &["true"]);

    p.write("src/a.txt", b"alpha v2\n");
    fs::remove_file(p.root.join("src/sub/b.txt")).unwrap();
    p.write("src/c.txt", b"gamma\n");
    let o = p.run(&[], &["sh", "-c", "exit 3"]);
    assert_eq!(o.status.code(), Some(3), "{}", show(&o));
    let out = stdout(&o);
    let push = line(&out, "push");
    assert_eq!(counts(push).0, 2, "{out}");
    assert!(push.contains(", 1 deleted"), "{out}");
    assert!(line(&out, "exec").starts_with("exec   exit 3"), "{out}");

    assert_eq!(read(&p.remote.join("src/a.txt")), b"alpha v2\n");
    assert_eq!(read(&p.remote.join("src/c.txt")), b"gamma\n");
    assert!(!p.remote.join("src/sub/b.txt").exists());
}

#[test]
fn big_changed_file_goes_as_a_delta() {
    let s = Scratch::new();
    let p = s.project("app", "");
    let mut big = noise(2 << 20, 7);
    p.write("src/big.bin", &big);
    p.run_ok(&[], &["true"]);

    big[1 << 20..(1 << 20) + 1024].copy_from_slice(&noise(1024, 99));
    p.write("src/big.bin", &big);
    let out = p.run_ok(&[], &["true"]);
    let (files, deltas, wire) = counts(line(&out, "push"));
    assert_eq!((files, deltas), (1, 1), "{out}");
    assert!(
        wire.ends_with(" KB") || wire.ends_with(" B"),
        "wire {wire} is not under 1 MB:\n{out}"
    );
    if let Some(kb) = wire.strip_suffix(" KB") {
        assert!(kb.parse::<u64>().unwrap() < 500, "{out}");
    }
    assert!(read(&p.remote.join("src/big.bin")) == big, "remote copy differs");
}

#[test]
fn pull_uses_a_delta_when_the_local_copy_is_close() {
    let s = Scratch::new();
    let p = s.project("app", "");
    let seed = noise(2 << 20, 3);
    let mut seed2 = seed.clone();
    seed2[1 << 20..(1 << 20) + 1024].copy_from_slice(&noise(1024, 5));
    p.write("src/seed.bin", &seed);
    p.write("src/seed2.bin", &seed2);

    let out = p.run_ok(&[], &["sh", "-c", "mkdir -p build && cp src/seed.bin build/out.bin"]);
    assert_eq!(counts(line(&out, "pull")).0, 1, "{out}");
    assert!(read(&p.root.join("build/out.bin")) == seed);

    let out = p.run_ok(&[], &["sh", "-c", "cp src/seed2.bin build/out.bin"]);
    let (files, deltas, wire) = counts(line(&out, "pull"));
    assert_eq!((files, deltas), (1, 1), "{out}");
    assert!(wire.ends_with(" KB") || wire.ends_with(" B"), "{out}");
    assert!(read(&p.root.join("build/out.bin")) == seed2, "local copy differs");
}

#[test]
fn no_push_and_no_pull_flags() {
    let s = Scratch::new();
    let p = s.project("app", "");
    p.write("src/a.txt", b"v1");
    p.run_ok(&[], &["true"]);

    p.write("src/a.txt", b"v2");
    let out = p.run_ok(&["--no-push"], &["sh", "-c", "mkdir -p build && cp src/a.txt build/seen.txt"]);
    assert!(!out.lines().any(|l| l.starts_with("push")), "{out}");
    assert_eq!(read(&p.remote.join("src/a.txt")), b"v1", "--no-push uploaded");
    assert_eq!(read(&p.root.join("build/seen.txt")), b"v1");

    let out = p.run_ok(
        &["--no-pull"],
        &["sh", "-c", "cp src/a.txt build/seen.txt && echo x > build/new.txt"],
    );
    assert!(!out.lines().any(|l| l.starts_with("pull")), "{out}");
    assert_eq!(read(&p.remote.join("src/a.txt")), b"v2");
    assert_eq!(read(&p.root.join("build/seen.txt")), b"v1", "--no-pull downloaded");
    assert!(!p.root.join("build/new.txt").exists());

    p.write("src/a.txt", b"v3");
    let o = p.sub("push", &[]);
    assert_eq!(o.status.code(), Some(0), "{}", show(&o));
    assert!(!stdout(&o).lines().any(|l| l.starts_with("pull")), "{}", show(&o));
    assert_eq!(read(&p.remote.join("src/a.txt")), b"v3");
    assert!(!p.root.join("build/new.txt").exists());

    p.write("src/a.txt", b"v4");
    let o = p.sub("pull", &[]);
    assert_eq!(o.status.code(), Some(0), "{}", show(&o));
    assert!(!stdout(&o).lines().any(|l| l.starts_with("push")), "{}", show(&o));
    assert_eq!(read(&p.remote.join("src/a.txt")), b"v3", "pull uploaded");
    assert_eq!(read(&p.root.join("build/new.txt")), b"x\n");
    assert_eq!(read(&p.root.join("build/seen.txt")), b"v2");
}

fn backdate(path: &Path, by: Duration) {
    let t = filetime::FileTime::from_system_time(SystemTime::now() - by);
    filetime::set_file_mtime(path, t).unwrap();
}

#[test]
fn gc_lists_and_removes_stale_mirrors() {
    let s = Scratch::new();
    let alpha = s.project("alpha", "");
    let beta = s.project("beta", "");
    for p in [&alpha, &beta] {
        p.write("src/a.txt", b"a");
        p.run_ok(&[], &["true"]);
    }
    fs::create_dir_all(s.remote_folder().join("stray")).unwrap();
    let alpha_idx = s.agent_idx(&alpha.remote.canonicalize().unwrap());
    assert!(alpha_idx.exists(), "no agent index at {}", alpha_idx.display());
    backdate(&alpha_idx, Duration::from_secs(10 * 86_400));

    let o = beta.sub("gc", &["--dry-run", "--days", "7"]);
    assert_eq!(o.status.code(), Some(0), "{}", show(&o));
    let out = stdout(&o);
    assert!(line(&out, "alpha").ends_with("unused 10 d, would be removed"), "{out}");
    assert!(line(&out, "beta").ends_with("used today"), "{out}");
    assert!(line(&out, "stray").ends_with("not synced by mirako, left alone"), "{out}");
    assert!(alpha.remote.exists() && beta.remote.exists());

    let o = beta.sub("gc", &["--days", "7"]);
    assert_eq!(o.status.code(), Some(0), "{}", show(&o));
    let out = stdout(&o);
    assert!(line(&out, "alpha").ends_with("unused 10 d, removed"), "{out}");
    assert!(!alpha.remote.exists(), "{out}");
    assert!(!alpha_idx.exists(), "the removed mirror's index stays behind");
    assert!(beta.remote.exists());
    assert!(s.remote_folder().join("stray").exists());

    // `--days 0` removes every copy idle for at least a whole second: the check is `idle > 0 days`
    // in whole seconds, so one synced in the same second as the gc survives
    let beta_idx = s.agent_idx(&beta.remote.canonicalize().unwrap());
    backdate(&beta_idx, Duration::from_secs(5));
    let o = beta.sub("gc", &["--days", "0"]);
    assert_eq!(o.status.code(), Some(0), "{}", show(&o));
    let out = stdout(&o);
    assert!(line(&out, "beta").ends_with("unused 0 d, removed"), "{out}");
    assert!(!beta.remote.exists());
    assert!(line(&out, "stray").ends_with("left alone"), "{out}");
    assert!(s.remote_folder().join("stray").exists());

    beta.run_ok(&[], &["true"]);
    let o = beta.sub("gc", &["--days", "0"]);
    let out = stdout(&o);
    // a copy synced moments ago is idle for 0 s; kept unless the second ticked over in between
    if !line(&out, "beta").ends_with("removed") {
        assert!(line(&out, "beta").ends_with("used today"), "{out}");
        assert!(beta.remote.exists());
    }
}

#[test]
fn gc_after_pull_deletes_intermediates_on_the_remote() {
    let s = Scratch::new();
    let p = s.project("app", "gc_after_pull = [\"build/intermediates\", \"!build/intermediates/keep\"]");
    p.write("src/a.txt", b"a");
    let out = p.run_ok(
        &[],
        &[
            "sh",
            "-c",
            "mkdir -p build/intermediates/keep build/outputs && head -c 5000 /dev/zero > build/intermediates/junk.bin \
             && echo k > build/intermediates/keep/k.txt && echo o > build/outputs/o.txt",
        ],
    );
    assert!(line(&out, "gc").contains("of intermediates deleted"), "{out}");
    assert!(!p.remote.join("build/intermediates/junk.bin").exists());
    assert!(p.remote.join("build/intermediates/keep/k.txt").exists());
    assert!(p.remote.join("build/outputs/o.txt").exists());
    assert_eq!(read(&p.root.join("build/intermediates/junk.bin")).len(), 5000);
    assert_eq!(read(&p.root.join("build/intermediates/keep/k.txt")), b"k\n");
    assert_eq!(read(&p.root.join("build/outputs/o.txt")), b"o\n");
}

#[test]
fn gc_days_writes_the_gradle_retention_script_on_the_host() {
    let s = Scratch::new();
    fs::create_dir_all(s.gradle_home()).unwrap();
    let script = s.gradle_home().join("init.d/mirako-gc.gradle");
    let p = s.project("app", "gc_days = 5");
    p.write("src/a.txt", b"a");
    p.run_ok(&[], &["true"]);
    let text = String::from_utf8(read(&script)).unwrap();
    assert!(text.contains("setRemoveUnusedEntriesAfterDays(5)"), "{text}");

    // `mirako gc` with `gc_days = 0` takes it away again
    p.config("gc_days = 0");
    let o = p.sub("gc", &[]);
    assert_eq!(o.status.code(), Some(0), "{}", show(&o));
    assert!(!script.exists());
}

/// README: the script is "removed again with `gc_days = 0`": the `Gc` request still rides behind
/// the `Pull` of such a run, and nothing else in it applies.
#[test]
fn a_run_with_gc_days_0_removes_the_gradle_retention_script() {
    let s = Scratch::new();
    fs::create_dir_all(s.gradle_home()).unwrap();
    let script = s.gradle_home().join("init.d/mirako-gc.gradle");
    let p = s.project("app", "gc_days = 5");
    p.write("src/a.txt", b"a");
    p.run_ok(&[], &["true"]);
    assert!(script.exists());
    p.config("gc_days = 0");
    p.run_ok(&[], &["true"]);
    assert!(!script.exists(), "still there after a run with gc_days = 0");
}

#[test]
fn fallback_runs_locally_when_the_host_is_unreachable() {
    let s = Scratch::new();
    let p = s.project("app", "ssh = [\"sh\", \"-c\", \"exit 1\"]\nfallback = true");
    let cmd = ["sh", "-c", "echo local=$MIRAKO_LOCAL; pwd"];
    let o = p.run(&[], &cmd);
    assert_eq!(o.status.code(), Some(0), "{}", show(&o));
    assert!(stdout(&o).contains("local=1\n"), "{}", show(&o));
    assert!(stdout(&o).contains(&format!("{}\n", p.root.display())), "{}", show(&o));
    assert!(stderr(&o).contains("running locally"), "{}", show(&o));

    p.config("ssh = [\"sh\", \"-c\", \"exit 1\"]\nfallback = false");
    let o = p.run(&[], &cmd);
    assert_eq!(o.status.code(), Some(2), "{}", show(&o));
    assert!(stderr(&o).contains("no answer from"), "{}", show(&o));
    assert!(!stdout(&o).contains("local=1"), "{}", show(&o));
}

/// `MIRAKO_USAGE` is `<idle seconds> <load per core>`: the client's in its environment, the host's in the loopback "ssh".
#[test]
fn idle_minutes_builds_on_the_machine_nobody_is_at_or_else_on_the_less_loaded() {
    let s = Scratch::new();
    let p = s.project("app", "");
    p.write("src/a.txt", b"a");
    let root = p.root.to_str().unwrap();
    for (here, there, remote) in [
        ("599 0", "600 9", true),  // in use here only, a second before the limit
        ("600 9", "599 0", false), // in use there only
        ("600 2", "600 1", true),  // neither in use: the less loaded one
        ("600 1", "600 2", false),
        ("0 2", "0 1", true), // both in use: the less loaded one
        ("0 1", "0 2", false),
        ("0 1", "0 1", false), // a tie saves the sync
    ] {
        p.config(&format!(
            "idle_minutes = 10\nssh = [\"sh\", \"-c\", {:?}]",
            format!("MIRAKO_USAGE='{there}' exec {BIN} serve")
        ));
        let mirako = |args: &[&str]| s.command(args).env("MIRAKO_USAGE", here).output().unwrap();
        let case = format!("here {here}, there {there}");

        let _ = fs::remove_dir_all(&p.remote);
        let o = mirako(&[
            "run",
            "--project",
            root,
            "--",
            "sh",
            "-c",
            "echo local=$MIRAKO_LOCAL remote=$MIRAKO_REMOTE",
        ]);
        assert_eq!(o.status.code(), Some(0), "{case}: {}", show(&o));
        let ran = if remote { "local= remote=1\n" } else { "local=1 remote=\n" };
        assert!(stdout(&o).contains(ran), "{case}: {}", show(&o));
        assert_eq!(stderr(&o).contains("running locally"), !remote, "{case}: {}", show(&o));
        // a build that stays here leaves nothing on the host
        assert_eq!(p.remote.join("src/a.txt").exists(), remote, "{case}");

        let o = mirako(&["check", "--for-build", "--project", root]);
        assert_eq!(o.status.success(), remote, "{case}: {}", show(&o));
        let o = mirako(&["check", "--project", root]);
        assert_eq!(o.status.code(), Some(0), "{case}: {}", show(&o));
        let says = if remote { "builds go to loop" } else { "builds stay here" };
        assert!(stdout(&o).contains(says), "{case}: {}", show(&o));
    }
}

#[test]
fn in_the_preferred_hours_the_loads_do_not_matter() {
    let s = Scratch::new();
    let p = s.project("app", "");
    let root = p.root.to_str().unwrap();
    for (prefer, here, there, says) in [
        ("prefer_host", "600 0", "600 9", "builds go to loop"),
        ("prefer_here", "600 9", "600 0", "builds stay here"),
        ("prefer_host", "600 0", "0 0", "builds stay here"), // the host alone is in use
    ] {
        p.config(&format!(
            "idle_minutes = 10\n{prefer} = \"Sun-Sat 00:00-24:00\"\nssh = [\"sh\", \"-c\", {:?}]",
            format!("MIRAKO_USAGE='{there}' exec {BIN} serve")
        ));
        let o = s.command(&["check", "--project", root]).env("MIRAKO_USAGE", here).output().unwrap();
        assert!(stdout(&o).contains(says), "{prefer}, here {here}, there {there}: {}", show(&o));
    }
}

/// The third field of `MIRAKO_USAGE` is the free space of the host in bytes.
#[test]
fn a_host_short_of_disk_gets_no_build_whoever_is_in_use() {
    const GIB: u64 = 1 << 30;
    let s = Scratch::new();
    let p = s.project("app", "");
    let root = p.root.to_str().unwrap();
    let always = "prefer_host = \"Sun-Sat 00:00-24:00\"\n";
    for (prefer, here, there, left) in [
        ("", "0 9", format!("600 0 {}", 5 * GIB - 1), Some("5.0 GB")), // in use here only
        ("", "600 9", format!("600 0 {}", 3 * GIB), Some("3.0 GB")),   // the host is the less loaded one
        (always, "0 9", "0 0 0".into(), Some("0 B")),                  // preferred, and full to the last byte
        ("", "0 9", format!("600 0 {}", 5 * GIB), None),
        ("", "0 9", "600 0".into(), None), // not measured
        ("", "600 0", format!("0 9 {}", 100 * GIB), Some("in use")),
    ] {
        p.config(&format!(
            "idle_minutes = 10\n{prefer}ssh = [\"sh\", \"-c\", {:?}]",
            format!("MIRAKO_USAGE='{there}' exec {BIN} serve")
        ));
        let mirako = |args: &[&str]| s.command(args).env("MIRAKO_USAGE", here).output().unwrap();
        let case = format!("{prefer}here {here}, there {there}");

        let o = mirako(&["run", "--project", root, "--", "sh", "-c", "echo local=$MIRAKO_LOCAL"]);
        assert_eq!(o.status.code(), Some(0), "{case}: {}", show(&o));
        assert_eq!(stdout(&o).contains("local=1\n"), left.is_some(), "{case}: {}", show(&o));

        let o = mirako(&["check", "--project", root]);
        assert_eq!(o.status.code(), Some(0), "{case}: {}", show(&o));
        let says = stdout(&o).lines().last().unwrap().to_string();
        match left {
            Some(why) => assert!(says.starts_with("builds stay here: loop ") && says.contains(why), "{case}: {says}"),
            None => assert!(says.starts_with("builds go to loop: "), "{case}: {says}"),
        }

        // the same words whatever the reason: Gradle fingerprints them
        let o = mirako(&["check", "--for-build", "--project", root]);
        let want = if left.is_some() {
            "mirako: `idle_minutes` keeps this build here (`mirako check` says why)\n"
        } else {
            ""
        };
        assert_eq!(o.status.success(), left.is_none(), "{case}: {}", show(&o));
        assert_eq!(stderr(&o), want, "{case}");
        assert_eq!(stdout(&o).lines().count(), 1, "{case}: {}", show(&o));
    }
}

/// The host measures itself here, and has no `remote_folder` yet. (Fails on a machine with less
/// than 5 GiB free.)
#[test]
fn a_new_host_without_its_remote_folder_gets_the_build() {
    let s = Scratch::new();
    let p = s.project(
        "app",
        "idle_minutes = 10\nprefer_host = \"Sun-Sat 00:00-24:00\"\nssh = [\"env\", \"-u\", \"MIRAKO_USAGE\", \"sh\", \"-c\", \"exec $BIN serve\"]",
    );
    assert!(!s.remote_folder().exists());
    let o = s
        .command(&["check", "--project", p.root.to_str().unwrap()])
        .env("MIRAKO_USAGE", "0 0")
        .env("BIN", BIN)
        .output()
        .unwrap();
    assert!(stdout(&o).contains("builds go to loop: "), "{}", show(&o));
}

#[test]
fn check_reports_the_agent_version() {
    let s = Scratch::new();
    let p = s.project("app", "");
    let o = p.sub("check", &[]);
    assert_eq!(o.status.code(), Some(0), "{}", show(&o));
    assert!(stdout(&o).contains(" ok ("), "{}", show(&o));

    p.config("ssh = [\"sh\", \"-c\", \"exec /nonexistent/mirako serve\"]");
    let o = p.sub("check", &[]);
    assert_ne!(o.status.code(), Some(0), "{}", show(&o));
    assert!(stderr(&o).contains("remote-install"), "{}", show(&o));
}

#[test]
fn exec_output_streams_stderr_and_stdout_separately() {
    let s = Scratch::new();
    let p = s.project("app", "");
    let o = p.run(&[], &["sh", "-c", "echo out; echo err 1>&2"]);
    assert_eq!(o.status.code(), Some(0), "{}", show(&o));
    assert!(stdout(&o).lines().any(|l| l == "out"), "{}", show(&o));
    assert!(!stdout(&o).lines().any(|l| l == "err"), "{}", show(&o));
    assert!(stderr(&o).lines().any(|l| l == "err"), "{}", show(&o));
    assert!(!stderr(&o).lines().any(|l| l == "out"), "{}", show(&o));
}

#[test]
fn local_properties_goes_up_without_its_machine_paths_and_never_comes_back() {
    let s = Scratch::new();
    let p = s.project("app", "");
    let local = b"sdk.dir=/Users/me/Library/Android/sdk\nMAPS_API_KEY=abc\n";
    p.write("local.properties", local);
    p.write("src/a.txt", b"alpha\n");

    let out = p.run_ok(&[], &["cat", "local.properties"]);
    assert!(out.lines().any(|l| l == "MAPS_API_KEY=abc"), "{out}");
    assert_eq!(read(&p.remote.join("local.properties")), b"MAPS_API_KEY=abc\n");
    assert_eq!(
        read(&p.root.join("local.properties")),
        local,
        "the host's copy came back over the local one"
    );

    // the host's copy counts as in sync with the local one
    let out = p.run_ok(&[], &["true"]);
    assert_eq!(counts(line(&out, "push")).0, 0, "{out}");
    assert_eq!(counts(line(&out, "pull")).0, 0, "{out}");
}

/// What the Gradle shim passes for a test run of the IDE: the init script that reports the tests is
/// written into the project, goes up although `.gradle` does not, and the command gets the flags that load it.
#[test]
fn test_events_uploads_the_init_script_and_passes_it_to_the_command() {
    let s = Scratch::new();
    let common = "exclude_common = [\".gradle\", \".git\", \"mirako.toml\"]";
    let p = s.project("app", common);
    p.write("src/a.txt", b"alpha\n");
    p.write(".gradle/9.8/fileHashes.bin", b"state of the local Gradle");
    // the appended flags are `$2…` of this script
    let cmd = ["sh", "-c", "echo \"args=$*\"; head -1 \"$3\"", "gradlew", ":app:test"];
    let args = "args=:app:test --init-script .gradle/mirako-test-events.gradle --no-configuration-cache";
    let first = "// .gradle/mirako-test-events.gradle";

    let out = p.run_ok(&["--test-events"], &cmd);
    assert!(out.lines().any(|l| l == args), "{out}");
    assert!(out.lines().any(|l| l.starts_with(first)), "{out}");
    let script = read(&p.root.join(".gradle/mirako-test-events.gradle"));
    assert!(script.starts_with(first.as_bytes()));
    assert_eq!(read(&p.remote.join(".gradle/mirako-test-events.gradle")), script);
    assert!(!p.remote.join(".gradle/9.8").exists(), "the rest of .gradle went up");

    // the script is sent once
    let out = p.run_ok(&["--test-events"], &cmd);
    assert_eq!(counts(line(&out, "push")).0, 0, "{out}");

    // a run that falls back finds it in the project itself
    p.config(&format!("{common}\nssh = [\"sh\", \"-c\", \"exit 1\"]\nfallback = true"));
    let out = p.run_ok(&["--test-events"], &cmd);
    assert!(out.lines().any(|l| l == args), "{out}");
    assert!(out.lines().any(|l| l.starts_with(first)), "{out}");
}

#[test]
fn only_the_variables_the_env_key_names_reach_the_remote_command() {
    let s = Scratch::new();
    // an "ssh" that, like the real one, hands none of the client's variables on to the agent
    let ssh = format!(
        "ssh = [\"env\", \"-u\", \"MK_ONE\", \"-u\", \"MK_PRE_X\", \"-u\", \"MK_OTHER\", \"sh\", \"-c\", {:?}]",
        format!("exec {BIN} serve")
    );
    let p = s.project("app", &format!("{ssh}\nenv = [\"MK_ONE\", \"MK_PRE_*\"]"));
    let script = "echo \"one=$MK_ONE pre=$MK_PRE_X other=$MK_OTHER remote=$MIRAKO_REMOTE\"";
    let o = s
        .command(&["run", "--project", p.root.to_str().unwrap(), "--", "sh", "-c", script])
        .env("MK_ONE", "1")
        .env("MK_PRE_X", "2")
        .env("MK_OTHER", "3")
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(0), "{}", show(&o));
    assert!(stdout(&o).lines().any(|l| l == "one=1 pre=2 other= remote=1"), "{}", show(&o));
}

#[test]
fn a_second_run_of_the_project_waits_for_the_first() {
    let s = Scratch::new();
    let p = s.project("app", "");
    p.write("src/a.txt", b"alpha\n");
    let log = p.remote.join("build/log");
    let first = "mkdir -p build && echo A-start >> build/log && sleep 1 && echo A-end >> build/log";
    thread::scope(|scope| {
        let a = scope.spawn(|| p.run(&[], &["sh", "-c", first]));
        // the first run has the project once its command is running
        let deadline = Instant::now() + Duration::from_secs(20);
        while !log.exists() {
            assert!(Instant::now() < deadline, "the first run never started its command");
            thread::sleep(Duration::from_millis(10));
        }
        let b = p.run(&[], &["sh", "-c", "echo B-start >> build/log"]);
        let a = a.join().unwrap();
        assert_eq!(a.status.code(), Some(0), "{}", show(&a));
        assert_eq!(b.status.code(), Some(0), "{}", show(&b));
        assert!(stderr(&b).contains("another run of this project"), "{}", show(&b));
    });
    assert_eq!(read(&log), b"A-start\nA-end\nB-start\n");
}

/// Runs `script` on the remote, kills the client once the script has printed `started`, and says
/// `wait` later whether the script got as far as its `touch finished`.
fn finishes_after_its_client_is_killed(script: &str, wait: Duration) -> bool {
    let s = Scratch::new();
    let p = s.project("app", "");
    p.write("src/a.txt", b"alpha\n");
    let mut client = s
        .command(&["run", "--project", p.root.to_str().unwrap(), "--", "sh", "-c", script])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // the command is running once its first line is here
    let mut lines = BufReader::new(client.stdout.take().unwrap()).lines();
    assert!(lines.any(|l| l.unwrap() == "started"));
    client.kill().unwrap();
    client.wait().unwrap();

    thread::sleep(wait);
    p.remote.join("finished").exists()
}

#[test]
fn killing_the_client_stops_the_command_on_the_remote() {
    // the marker is written by a child of the command's shell: its whole process group has to stop
    let script = "echo started; (sleep 1; touch finished) & wait";
    assert!(
        !finishes_after_its_client_is_killed(script, Duration::from_millis(1500)),
        "the command outlived its client"
    );
}

#[test]
fn killing_the_client_stops_what_the_command_left_running() {
    // the shell is gone at once; its child holds the output open, so the run is not over
    let script = "(sleep 1; touch finished) & echo started";
    assert!(
        !finishes_after_its_client_is_killed(script, Duration::from_millis(1500)),
        "the child outlived the client"
    );
}

#[test]
fn a_command_that_ignores_the_first_signal_is_killed_after_the_grace_period() {
    let script = "trap '' TERM; echo started; sleep 3; touch finished";
    assert!(
        !finishes_after_its_client_is_killed(script, Duration::from_millis(3500)),
        "SIGTERM was the last word"
    );
}

#[test]
fn a_project_without_host_fails_clearly() {
    let s = Scratch::new();
    let root = s.path.join("app");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("mirako.toml"), "fallback = false\n").unwrap();
    let o = s.mirako(&["run", "--project", root.to_str().unwrap(), "--", "true"]);
    assert_eq!(o.status.code(), Some(2), "{}", show(&o));
    assert!(stderr(&o).contains("no host configured"), "{}", show(&o));
}

/// A stand-in for `ssh` whose last argument is the remote command, like ssh's: `uname -sm` and
/// the install script run locally, `<bin> serve` is exec'd (exit 126/127 while `<bin>` is missing).
fn fake_ssh(s: &Scratch) -> PathBuf {
    let path = s.path.join("fakessh.sh");
    fs::write(
        &path,
        "#!/bin/sh\nfor last; do :; done\ncase \"$last\" in\n  \"uname -sm\") uname -sm ;;\n  *\" serve\") exec $last ;;\n  *) exec sh -c \"$last\" ;;\nesac\n",
    )
    .unwrap();
    path
}

#[test]
fn a_missing_agent_is_installed_on_the_first_handshake() {
    let s = Scratch::new();
    let fake = fake_ssh(&s);
    let agent = s.path.join("agent/mirako");
    let p = s.project(
        "app",
        &format!(
            "ssh = [\"sh\", {:?}]\nremote_bin = {:?}",
            fake.to_str().unwrap(),
            agent.to_str().unwrap()
        ),
    );
    let o = p.sub("check", &[]);
    assert_eq!(o.status.code(), Some(0), "{}", show(&o));
    assert!(stderr(&o).contains("installing mirako"), "{}", show(&o));
    assert!(stdout(&o).contains(" ok ("), "{}", show(&o));
    assert_eq!(fs::read(&agent).unwrap(), fs::read(BIN).unwrap());

    // installed: the next handshake is silent, and a run goes through
    let o = p.sub("check", &[]);
    assert_eq!(o.status.code(), Some(0), "{}", show(&o));
    assert!(!stderr(&o).contains("installing"), "{}", show(&o));
    p.run_ok(&[], &["true"]);
}

/// An agent from before the frames were postcard cannot decode the `Hello` and exits 0 in silence.
#[test]
fn an_agent_that_leaves_without_answering_is_replaced() {
    let s = Scratch::new();
    let fake = fake_ssh(&s);
    let agent = s.path.join("agent/mirako");
    fs::create_dir_all(agent.parent().unwrap()).unwrap();
    fs::write(&agent, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&agent, fs::Permissions::from_mode(0o755)).unwrap();
    let p = s.project(
        "app",
        &format!(
            "ssh = [\"sh\", {:?}]\nremote_bin = {:?}",
            fake.to_str().unwrap(),
            agent.to_str().unwrap()
        ),
    );
    let o = p.sub("check", &[]);
    assert_eq!(o.status.code(), Some(0), "{}", show(&o));
    assert!(stderr(&o).contains("does not answer the handshake"), "{}", show(&o));
    assert!(stdout(&o).contains(" ok ("), "{}", show(&o));
    assert_eq!(fs::read(&agent).unwrap(), fs::read(BIN).unwrap());
}

/// A stand-in for `ssh` to a Windows host whose `DefaultShell` is cmd, at `<scratch>/winssh.sh`:
/// it answers the probe as cmd does, runs `agent` for a `serve` spelled for cmd (exit 127 while
/// `agent` is missing), fails as cmd does on one spelled for sh, and exits 3 on the PowerShell
/// scripts that install an agent (no cargo there either). Each command is a line of `<scratch>/ssh.log`.
fn fake_windows_ssh(s: &Scratch, agent: &Path) -> PathBuf {
    let path = s.path.join("winssh.sh");
    let script = format!(
        "#!/bin/sh\nfor last; do :; done\nprintf '%s\\n' \"$last\" >> {log:?}\ncase \"$last\" in\n  \"echo %OS%\"*) echo 'Windows_NT AMD64 $env:OS $env:PROCESSOR_ARCHITECTURE; uname -sm' ;;\n  \"if exist \"*) [ -x {agent:?} ] || exit 127; exec {agent:?} serve ;;\n  powershell\\ *) exit 3 ;;\n  *) echo \"'~' is not recognized as an internal or external command\" >&2; exit 1 ;;\nesac\n",
        log = s.path.join("ssh.log"),
    );
    fs::write(&path, script).unwrap();
    path
}

/// What the stand-ins of `ssh` were asked since the last call: `sh serve`, `cmd serve`, `probe`,
/// `powershell`, or the command itself.
fn ssh_log(s: &Scratch) -> Vec<String> {
    let log = s.path.join("ssh.log");
    let text = fs::read_to_string(&log).unwrap_or_default();
    let _ = fs::remove_file(&log);
    text.lines()
        .map(|l| match l {
            _ if l.starts_with("if exist ") => "cmd serve".to_string(),
            _ if l.starts_with("echo %OS%") => "probe".to_string(),
            _ if l.starts_with("powershell ") => "powershell".to_string(),
            _ if l.ends_with(" serve") => "sh serve".to_string(),
            _ => l.to_string(),
        })
        .collect()
}

#[test]
fn a_host_whose_shell_is_cmd_is_probed_once_and_remembered() {
    let s = Scratch::new();
    let fake = fake_windows_ssh(&s, Path::new(BIN));
    let p = s.project("app", &format!("ssh = [\"sh\", {:?}]", fake.to_str().unwrap()));
    let o = p.sub("check", &[]);
    assert_eq!(o.status.code(), Some(0), "{}", show(&o));
    assert_eq!(ssh_log(&s), ["sh serve", "probe", "cmd serve"]);
    // known from now on
    let o = p.sub("check", &[]);
    assert_eq!(o.status.code(), Some(0), "{}", show(&o));
    assert_eq!(ssh_log(&s), ["cmd serve"]);
    p.write("src/a.txt", b"a");
    p.run_ok(&[], &["true"]);
    assert_eq!(ssh_log(&s), ["cmd serve"]);
    assert_eq!(read(&p.remote.join("src/a.txt")), b"a");

    // the same host turns out to run sh after all (the alias names another machine now): found again
    fs::write(
        &fake,
        format!(
            "#!/bin/sh\nfor last; do :; done\nprintf '%s\\n' \"$last\" >> {:?}\ncase \"$last\" in\n  \"if exist \"*) exit 2 ;;\n  *\" serve\") exec $last ;;\n  *) exec sh -c \"$last\" ;;\nesac\n",
            s.path.join("ssh.log")
        ),
    )
    .unwrap();
    let o = p.sub("check", &[]);
    assert_eq!(o.status.code(), Some(0), "{}", show(&o));
    assert_eq!(ssh_log(&s), ["cmd serve", "probe", "sh serve"]);
    let o = p.sub("check", &[]);
    assert_eq!(o.status.code(), Some(0), "{}", show(&o));
    assert_eq!(ssh_log(&s), ["sh serve"]);
}

#[test]
fn a_windows_host_without_an_agent_is_sent_powershell_to_download_or_build_one() {
    let s = Scratch::new();
    let agent = s.path.join("agent/mirako");
    let fake = fake_windows_ssh(&s, &agent);
    let p = s.project(
        "app",
        &format!(
            "ssh = [\"sh\", {:?}]\nremote_bin = {:?}",
            fake.to_str().unwrap(),
            agent.to_str().unwrap()
        ),
    );
    let o = p.sub("check", &[]);
    assert_eq!(o.status.code(), Some(2), "{}", show(&o));
    // the release binary for Windows first, then cargo, which the host does not have
    assert_eq!(ssh_log(&s), ["sh serve", "probe", "cmd serve", "probe", "powershell", "powershell"]);
    let err = stderr(&o);
    for want in [
        "installing mirako",
        "is `Windows AMD64`",
        "downloading mirako",
        "building it there",
        "no cargo on loop",
    ] {
        assert!(err.contains(want), "missing {want:?} in {}", show(&o));
    }
}

#[test]
fn the_installed_init_script_follows_this_binary_and_shim_check() {
    let s = Scratch::new();
    let p = s.project("app", "");
    let script = s.home().join(".gradle/init.d/mirako.gradle");
    fs::create_dir_all(script.parent().unwrap()).unwrap();
    let current = stdout(&s.mirako(&["gradle-shim", "print"]));
    assert!(current.contains("\"check\"") && current.contains(BIN), "{current}");

    // a stale script of this binary is rewritten by the next check or run
    fs::write(&script, current.replace("def args = []", "def args = [] // stale")).unwrap();
    let o = p.sub("check", &[]);
    assert_eq!(o.status.code(), Some(0), "{}", show(&o));
    assert!(stderr(&o).contains("updated"), "{}", show(&o));
    assert_eq!(fs::read_to_string(&script).unwrap(), current);

    // `shim_check = false` in the global config drops the handshake from it
    let global = s.home().join(".config/mirako/config.toml");
    fs::create_dir_all(global.parent().unwrap()).unwrap();
    fs::write(&global, "shim_check = false\n").unwrap();
    p.run_ok(&[], &["true"]);
    let now = fs::read_to_string(&script).unwrap();
    assert!(!now.contains("\"check\"") && now.contains("shim_check = false"), "{now}");

    // another binary's script, stale or not, is left alone
    let other = current.replace(BIN, "/elsewhere/mirako").replace("def args = []", "// stale");
    fs::write(&script, &other).unwrap();
    let o = p.sub("check", &[]);
    assert_eq!(o.status.code(), Some(0), "{}", show(&o));
    assert!(!stderr(&o).contains("updated"), "{}", show(&o));
    assert_eq!(fs::read_to_string(&script).unwrap(), other);
}

#[test]
fn setup_checks_ssh_reports_the_host_and_installs_shim_and_agent() {
    let s = Scratch::new();
    let fake = fake_ssh(&s);
    let agent = s.path.join("agent/mirako");
    let global = s.home().join(".config/mirako/config.toml");
    fs::create_dir_all(global.parent().unwrap()).unwrap();
    fs::write(
        &global,
        format!(
            "host = \"loop\"\nssh = [\"sh\", {:?}]\nremote_bin = {:?}\nfallback = false\n",
            fake.to_str().unwrap(),
            agent.to_str().unwrap()
        ),
    )
    .unwrap();
    let o = s.mirako(&["setup"]);
    assert_eq!(o.status.code(), Some(0), "{}", show(&o));
    let out = stdout(&o);
    for want in ["config.toml exists", "ssh loop: ok", "\nloop: ", "init.d/mirako.gradle", " ok ("] {
        assert!(out.contains(want), "missing {want:?} in {}", show(&o));
    }
    assert!(stderr(&o).contains("installing mirako"), "{}", show(&o));
    assert_eq!(fs::read(&agent).unwrap(), fs::read(BIN).unwrap());
    assert!(fs::read_to_string(s.home().join(".gradle/init.d/mirako.gradle"))
        .unwrap()
        .contains(BIN));

    // a refusal from something that is not ssh is reported, not repaired
    fs::write(
        &global,
        "host = \"loop\"\nssh = [\"sh\", \"-c\", \"echo 'Permission denied (publickey).' >&2; exit 255\"]\n",
    )
    .unwrap();
    let o = s.mirako(&["setup"]);
    assert_eq!(o.status.code(), Some(2), "{}", show(&o));
    assert!(stderr(&o).contains("ssh loop failed: Permission denied"), "{}", show(&o));
}

/// Not a test of its own: with `BETWEEN` set (the scratch dir) it is the "ssh" of `Proj::between`,
/// a process that passes the frames of client and agent on.
///
/// * `hook.sh` runs in the scratch dir before a `Flush` or a `Pull` goes on to the agent, so after
///   the client's scan for the push, or for the pull; `$1` is that name, `$2` the number of the connection.
/// * `CUT` has a word for each connection, from the first: the name of the frame of the agent after
///   which it breaks, in the middle of the next one, or `none` for one that never comes up.
/// * `frames.log` gets a line `<connection> <request>` for each request but the file contents.
#[test]
fn between_client_and_agent() {
    let Some(dir) = std::env::var_os("BETWEEN").map(PathBuf::from) else {
        return;
    };
    let append = |name: &str, line: String| {
        let mut f = fs::OpenOptions::new().create(true).append(true).open(dir.join(name)).unwrap();
        writeln!(f, "{line}").unwrap();
    };
    append("connections", "up".into());
    let connection = read(&dir.join("connections")).iter().filter(|b| **b == b'\n').count();
    let cuts = std::env::var("CUT").unwrap();
    let cut = cuts.split_whitespace().nth(connection - 1).unwrap_or_default().to_string();
    if cut == "none" {
        std::process::exit(255);
    }

    // without the client's end of the pipe, or the agent would hold the broken connection open
    let mut agent = Command::new("sh")
        .args(["-c", &format!("exec {BIN} serve 3>&-")])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut to_agent = agent.stdin.take().unwrap();
    let mut from_agent = BufReader::new(agent.stdout.take().unwrap());
    // stdout is the test harness's
    let mut to_client = fs::OpenOptions::new().write(true).open("/dev/fd/3").unwrap();
    thread::scope(|scope| {
        scope.spawn(|| {
            let mut from_client = io::stdin().lock();
            while let Ok(req) = read_frame::<_, Req>(&mut from_client) {
                let name = match req {
                    Req::Hello { .. } => "Hello",
                    Req::Manifest { .. } => "Manifest",
                    Req::Flush => "Flush",
                    Req::Exec { .. } => "Exec",
                    Req::Pull { .. } => "Pull",
                    Req::Gc(_) => "Gc",
                    Req::Bye => "Bye",
                    _ => "",
                };
                if !name.is_empty() {
                    append("frames.log", format!("{connection} {name}"));
                }
                if ["Flush", "Pull"].contains(&name) {
                    let hook = Command::new("sh")
                        .args(["hook.sh", name, &connection.to_string()])
                        .current_dir(&dir)
                        .status();
                    assert!(hook.unwrap().success());
                }
                write_frame(&mut to_agent, &req).unwrap();
                if name == "Exec" && cut == "Exit" {
                    // the `Pull` of the client stays in the pipe
                    loop {
                        thread::park();
                    }
                }
            }
            // the client is gone
            std::process::exit(0);
        });
        while let Ok(resp) = read_frame::<_, Resp>(&mut from_agent) {
            write_frame(&mut to_client, &resp).unwrap();
            let name = match resp {
                Resp::Output { .. } => "Output",
                Resp::Exit { .. } => "Exit",
                Resp::Put(_) => "Put",
                _ => "",
            };
            if name == cut && !cut.is_empty() {
                // a frame of 100 bytes, two of them
                to_client.write_all(&[0, 0, 0, 100, 1, 2]).unwrap();
                std::process::exit(255);
            }
        }
        agent.wait().unwrap();
        std::process::exit(0);
    });
}

/// The requests of one connection through `between_client_and_agent`.
fn requests(s: &Scratch, connection: usize) -> Vec<String> {
    let log = String::from_utf8(read(&s.path.join("frames.log"))).unwrap();
    let of = format!("{connection} ");
    log.lines().filter_map(|l| l.strip_prefix(&of)).map(str::to_string).collect()
}

/// The line naming the files the pull left alone, if there is one.
fn kept(o: &Output) -> Option<String> {
    let err = stderr(o);
    let lines: Vec<&str> = err.lines().filter(|l| l.contains("changed here during the run")).collect();
    assert!(lines.len() < 2, "{}", show(o));
    lines.first().map(|l| l.to_string())
}

fn assert_holds(path: &Path, want: &str) {
    let is = read(path);
    assert!(
        is == want.as_bytes(),
        "{} should hold {want:?}, it holds {} bytes: {:?}…",
        path.file_name().unwrap().display(),
        is.len(),
        String::from_utf8_lossy(&is[..is.len().min(20)])
    );
}

/// Edited, created, deleted and turned into something else here, between the scan for the push and
/// the one for the pull (`Flush`) and after both (`Pull`), while the command changes the same files.
#[test]
fn what_changes_here_during_a_run_survives_its_pull() {
    for window in ["Flush", "Pull"] {
        let s = Scratch::new();
        let p = s.project("app", "");
        for f in ["edited.md", "docs/gone.md", "swapped.md"] {
            p.write(f, b"v1\n");
        }
        symlink("v1", p.root.join("link")).unwrap();
        let here = "echo mine > edited.md; echo mine > new.md; rm -r docs swapped.md; mkdir swapped.md; ln -sfn mine link";
        p.between("", &format!("if [ $1 = {window} ]; then cd app; {here}; fi"));
        let there = "for f in edited.md docs/gone.md swapped.md new.md; do echo host > $f; done; ln -sfn host link; exit 3";
        let o = p.run(&[], &["sh", "-c", there]);
        assert_holds(&p.root.join("edited.md"), "mine\n");
        assert_holds(&p.root.join("new.md"), "mine\n");
        assert!(!p.root.join("docs").exists(), "{window}: a deleted file came back");
        assert!(p.root.join("swapped.md").is_dir(), "{window}");
        assert_eq!(fs::read_link(p.root.join("link")).unwrap(), Path::new("mine"), "{window}");
        assert_eq!(o.status.code(), Some(3), "{window}: {}", show(&o));
        let line = kept(&o).unwrap_or_else(|| panic!("{window}: nothing said: {}", show(&o)));
        assert!(
            line.starts_with("mirako: 5 files ") && line.ends_with(": docs/gone.md, edited.md, link, new.md, swapped.md"),
            "{window}: {line}"
        );
        assert_eq!(counts(self::line(&stdout(&o), "pull")).0, 0, "{window}: {}", show(&o));

        // the next run takes them up
        p.config("");
        let o = p.run(&[], &["true"]);
        assert_eq!(kept(&o), None, "{window}");
        assert_holds(&p.remote.join("edited.md"), "mine\n");
        assert!(!p.remote.join("docs/gone.md").exists(), "{window}");
    }
}

/// The host has nothing to do with the file: it only still has what was pushed.
#[test]
fn a_change_made_here_during_the_upload_is_not_reverted() {
    let s = Scratch::new();
    let p = s.project("app", "");
    p.write("CHANGELOG.md", b"v1\n");
    p.write("gone.md", b"v1\n");
    p.between("", "if [ $1 = Flush ]; then echo mine > app/CHANGELOG.md; rm app/gone.md; fi");
    let o = p.run(&[], &["true"]);
    assert_holds(&p.root.join("CHANGELOG.md"), "mine\n");
    assert!(!p.root.join("gone.md").exists(), "a deleted file came back");
    assert_eq!(o.status.code(), Some(0), "{}", show(&o));
    let line = kept(&o).unwrap_or_else(|| panic!("nothing said: {}", show(&o)));
    assert!(line.ends_with(": CHANGELOG.md, gone.md"), "{line}");
}

#[test]
fn a_big_file_changed_here_survives_whole_or_as_a_delta() {
    let s = Scratch::new();
    let p = s.project("app", "");
    p.write("mid.bin", &noise(300_000, 1));
    p.write("large.bin", &noise(5_000_000, 2));
    p.write("gone.bin", &noise(5_000_000, 3));
    // the first two are in the `Pull` with their signatures, so they come as deltas; the others
    // are not, and come in two chunks each
    p.between(
        "",
        "case $1 in Flush) rm app/gone.bin ;; Pull) for f in mid large new; do echo mine > app/$f.bin; done ;; esac",
    );
    let change = "echo x >> mid.bin; echo x >> large.bin; head -c 5000000 /dev/zero > new.bin";
    let o = p.run(&[], &["sh", "-c", change]);
    for f in ["mid.bin", "large.bin", "new.bin"] {
        assert_holds(&p.root.join(f), "mine\n");
    }
    assert!(!p.root.join("gone.bin").exists(), "a deleted file came back");
    assert_eq!(o.status.code(), Some(0), "{}", show(&o));
    let line = kept(&o).unwrap_or_else(|| panic!("nothing said: {}", show(&o)));
    assert!(line.ends_with(": gone.bin, large.bin, mid.bin, new.bin"), "{line}");
    let left = fs::read_dir(&p.root)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap());
    assert_eq!(left.filter(|n| n.starts_with(".mirako.")).count(), 0);
}

#[test]
fn what_only_the_host_changed_still_comes_back() {
    let s = Scratch::new();
    let p = s.project("app", "");
    for f in ["rewritten.md", "touched.md", "build/out.txt"] {
        p.write(f, b"v1\n");
    }
    p.write("large.bin", &noise(5_000_000, 2));
    p.write("local.properties", b"sdk.dir=/x\nKEY=1\n");
    // a new mtime is no change, and a build output is the host's whatever happened to it here
    p.between(
        "",
        "if [ $1 = Pull ]; then touch app/touched.md app/large.bin; echo mine > app/build/out.txt; echo KEY=2 > app/local.properties; fi",
    );
    let change = "mkdir build; for f in rewritten.md touched.md new.md build/out.txt; do echo host > $f; done; echo host > large.bin";
    let o = p.run(&[], &["sh", "-c", change]);
    assert_eq!(o.status.code(), Some(0), "{}", show(&o));
    for f in ["rewritten.md", "touched.md", "new.md", "build/out.txt", "large.bin"] {
        assert_holds(&p.root.join(f), "host\n");
    }
    assert_holds(&p.root.join("local.properties"), "KEY=2\n");
    assert_eq!(kept(&o), None);
}

#[test]
fn without_a_push_the_hosts_copy_wins_as_ever() {
    let s = Scratch::new();
    let p = s.project("app", "");
    p.write("notes.md", b"v1\n");
    p.run_ok(&[], &["true"]);
    for args in [&["pull", "--project"][..], &["run", "--no-push", "--project"]] {
        p.write("notes.md", b"mine\n");
        let mut args = args.to_vec();
        args.push(p.root.to_str().unwrap());
        if args[0] == "run" {
            args.extend(["--", "true"]);
        }
        let o = s.mirako(&args);
        assert_eq!(o.status.code(), Some(0), "{}", show(&o));
        assert_holds(&p.root.join("notes.md"), "v1\n");
        assert_eq!(kept(&o), None);
    }
}

/// How often a run said that it connects again.
fn reconnects(o: &Output) -> usize {
    stderr(o)
        .lines()
        .filter(|l| l.contains("was lost after the command finished"))
        .count()
}

#[test]
fn a_connection_lost_after_the_command_is_made_again_for_the_outputs() {
    let s = Scratch::new();
    let p = s.project("app", "");
    // enough of them that the `Pull` does not fit in a pipe: the client is still writing it when the connection breaks
    for i in 0..2_000 {
        p.write(&format!("docs/{i}.md"), b"v1\n");
    }
    p.between("Exit none", "");
    // the command runs in `<scratch>/remote/app`
    let o = p.run(
        &[],
        &["sh", "-c", "echo ran >> ../../ran; mkdir build; echo out > build/out.txt; exit 3"],
    );
    assert_eq!(o.status.code(), Some(3), "{}", show(&o));
    assert_holds(&p.root.join("build/out.txt"), "out\n");
    assert_holds(&s.path.join("ran"), "ran\n");
    // the second connection did not come up
    assert_eq!(reconnects(&o), 2, "{}", show(&o));
    assert_eq!(requests(&s, 3), ["Hello", "Pull", "Gc", "Bye"]);
    assert_eq!(kept(&o), None);
}

#[test]
fn a_pull_cut_short_goes_on_from_there_and_still_keeps_what_changed_here() {
    let s = Scratch::new();
    let p = s.project("app", "");
    p.write("notes.md", b"v1\n");
    p.between("Put", "if [ \"$*\" = 'Pull 2' ]; then echo mine > app/notes.md; fi");
    let outputs = "echo ran >> ../../ran; mkdir build; for f in build/a build/b notes.md; do echo host > $f; done";
    let o = p.run(&[], &["sh", "-c", outputs]);
    assert_eq!(o.status.code(), Some(0), "{}", show(&o));
    for f in ["build/a", "build/b"] {
        assert_holds(&p.root.join(f), "host\n");
    }
    assert_holds(&p.root.join("notes.md"), "mine\n");
    assert_holds(&s.path.join("ran"), "ran\n");
    assert_eq!(reconnects(&o), 1, "{}", show(&o));
    let line = kept(&o).unwrap_or_else(|| panic!("nothing said: {}", show(&o)));
    assert!(line.ends_with(": notes.md"), "{line}");
    // `build/a` came over the first connection, and not again over the second
    assert_eq!(counts(self::line(&stdout(&o), "pull")).0, 2, "{}", show(&o));
}

#[test]
fn a_run_whose_outputs_never_come_back_says_that_the_command_finished() {
    let s = Scratch::new();
    let p = s.project("app", "");
    p.write("src/a.txt", b"a");
    p.between("Exit Put Put Put", "");
    let outputs = "echo ran >> ../../ran; mkdir build; for f in a b c d e; do echo host > build/$f; done; exit 3";
    let o = p.run(&[], &["sh", "-c", outputs]);
    assert_eq!(o.status.code(), Some(2), "{}", show(&o));
    let want = "mirako: the command finished with exit 3 on loop, but its outputs did not come back";
    assert!(stderr(&o).contains(want), "{}", show(&o));
    assert_eq!(reconnects(&o), 3, "{}", show(&o));
    assert_holds(&s.path.join("ran"), "ran\n");
    // one more output over each connection
    assert!(p.root.join("build/c").exists() && !p.root.join("build/d").exists());
}

#[test]
fn a_connection_lost_while_the_command_runs_is_the_end_of_the_run() {
    let s = Scratch::new();
    let p = s.project("app", "");
    p.write("src/a.txt", b"a");
    p.between("Output", "");
    let o = p.run(&[], &["sh", "-c", "echo ran >> ../../ran; echo started; sleep 1; touch finished"]);
    assert_eq!(o.status.code(), Some(2), "{}", show(&o));
    let want = "mirako: lost the connection to loop while the command was running: the host stops it, run it again\n";
    assert!(stderr(&o).contains(want), "{}", show(&o));
    assert!(!stderr(&o).contains("fill whole buffer"), "{}", show(&o));
    thread::sleep(Duration::from_millis(1_200));
    assert_holds(&s.path.join("ran"), "ran\n");
    assert!(!p.remote.join("finished").exists(), "the command went on");
    assert_holds(&s.path.join("connections"), "up\n");
}

#[test]
fn only_a_lost_connection_is_made_again() {
    let s = Scratch::new();
    let p = s.project("app", "");
    p.write("src/a.txt", b"a");
    p.between("", "");
    // the agent cannot read an output, then this side cannot write one: `build` is a file here
    for (command, says) in [
        ("mkdir build; echo x > build/out; chmod 0 build/out", "remote: hashing build/out"),
        ("chmod 600 build/out; echo mine > ../../app/build", "writing build/out"),
    ] {
        let o = p.run(&[], &["sh", "-c", command]);
        assert_eq!(o.status.code(), Some(2), "{}", show(&o));
        assert!(stderr(&o).contains(says), "{}", show(&o));
        assert_eq!(reconnects(&o), 0, "{}", show(&o));
    }
    assert_holds(&s.path.join("connections"), "up\nup\n");
}

// Properties of the sync: random sequences of changes, each round synced by the real binary.

/// Paths a push round changes. `a`, `a/b` and `c` are files at times and directories at others,
/// so a round can turn one into the other (the remote deletes before it writes).
const PUSH_PATHS: &[&str] = &["a", "a/f", "a/b", "a/b/g", "c", "c/h.txt", "top"];
/// Paths a pull round changes on the host: files only, under directories that stay directories,
/// since a pull never deletes here and so cannot put a file where a directory still is.
const PULL_PATHS: &[&str] = &["a/f", "a/b/g", "c/h.txt", "top", "d/e/i"];
const LINK_TARGETS: &[&str] = &["a/f", "nowhere", "../top"];

#[derive(Debug, Clone)]
enum Op {
    /// `len` from 260 000 up makes a file the next round sends as a delta once it is edited
    Write {
        path: &'static str,
        len: usize,
        seed: u64,
    },
    /// overwrite 100 bytes, or insert 700, at `at / 65536` of a regular file
    Edit {
        path: &'static str,
        at: u16,
        insert: bool,
        seed: u64,
    },
    Delete {
        path: &'static str,
    },
    Chmod {
        path: &'static str,
        exec: bool,
    },
    Symlink {
        path: &'static str,
        target: &'static str,
    },
    Rename {
        from: &'static str,
        to: &'static str,
    },
}

fn op(paths: &'static [&'static str]) -> impl Strategy<Value = Op> {
    let path = || proptest::sample::select(paths);
    let len = prop_oneof![3 => 0..2_000usize, 1 => 260_000..400_000usize];
    prop_oneof![
        4 => (path(), len, any::<u64>()).prop_map(|(path, len, seed)| Op::Write { path, len, seed }),
        3 => (path(), any::<u16>(), any::<bool>(), any::<u64>())
            .prop_map(|(path, at, insert, seed)| Op::Edit { path, at, insert, seed }),
        2 => path().prop_map(|path| Op::Delete { path }),
        1 => (path(), any::<bool>()).prop_map(|(path, exec)| Op::Chmod { path, exec }),
        1 => (path(), proptest::sample::select(LINK_TARGETS)).prop_map(|(path, target)| Op::Symlink { path, target }),
        1 => (path(), path()).prop_map(|(from, to)| Op::Rename { from, to }),
    ]
}

/// `chmod`: whether rounds change modes. A pull diffs by content and kind only, so a mode changed
/// alone on the host stays there (with the mode in its diff, a Windows client, where every mode
/// reads 0755, would download every file on every pull).
fn rounds(paths: &'static [&'static str], chmod: bool) -> impl Strategy<Value = Vec<Vec<Op>>> {
    let op = op(paths).prop_filter("no chmod", move |o| chmod || !matches!(o, Op::Chmod { .. }));
    proptest::collection::vec(proptest::collection::vec(op, 1..6), 1..5)
}

/// Each case starts a few binaries, so few cases, from a fixed seed: every run checks the same ones.
fn sync_config() -> ProptestConfig {
    ProptestConfig {
        cases: 12,
        rng_seed: RngSeed::Fixed(0x6d69_7261_6b6f),
        max_shrink_iters: 200,
        ..ProptestConfig::default()
    }
}

fn is_regular(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| m.is_file())
}

/// Makes room for a file at `rel`: an ancestor that is not a directory goes, and so does
/// whatever is at `rel` itself.
fn clear_for(root: &Path, rel: &str) {
    let mut at = root.to_path_buf();
    let parts: Vec<&str> = rel.split('/').collect();
    for dir in &parts[..parts.len() - 1] {
        at.push(dir);
        if fs::symlink_metadata(&at).is_ok_and(|m| !m.is_dir()) {
            fs::remove_file(&at).unwrap();
        }
    }
    let p = root.join(rel);
    match fs::symlink_metadata(&p) {
        Ok(m) if m.is_dir() => fs::remove_dir_all(&p).unwrap(),
        Ok(_) => fs::remove_file(&p).unwrap(),
        Err(_) => {}
    }
    fs::create_dir_all(p.parent().unwrap()).unwrap();
}

/// A new mtime for every change: the index takes a file with the size and mtime it knows for unchanged.
fn touch(p: &Path, clock: &mut i64) {
    *clock += 1;
    filetime::set_file_mtime(p, filetime::FileTime::from_unix_time(1_600_000_000 + *clock, 0)).unwrap();
}

fn apply(root: &Path, op: &Op, clock: &mut i64) {
    match *op {
        Op::Write { path, len, seed } => {
            clear_for(root, path);
            fs::write(root.join(path), noise(len, seed)).unwrap();
            touch(&root.join(path), clock);
        }
        Op::Edit { path, at, insert, seed } => {
            let p = root.join(path);
            if !is_regular(&p) {
                return;
            }
            let mut data = fs::read(&p).unwrap();
            let pos = at as usize * data.len() / 65_536;
            if insert {
                data.splice(pos..pos, noise(700, seed));
            } else {
                let end = (pos + 100).min(data.len());
                data.splice(pos..end, noise(end - pos, seed));
            }
            fs::write(&p, data).unwrap();
            touch(&p, clock);
        }
        Op::Delete { path } => match fs::symlink_metadata(root.join(path)) {
            Ok(m) if m.is_dir() => fs::remove_dir_all(root.join(path)).unwrap(),
            Ok(_) => fs::remove_file(root.join(path)).unwrap(),
            Err(_) => {}
        },
        Op::Chmod { path, exec } => {
            if is_regular(&root.join(path)) {
                let mode = if exec { 0o755 } else { 0o644 };
                fs::set_permissions(root.join(path), fs::Permissions::from_mode(mode)).unwrap();
            }
        }
        Op::Symlink { path, target } => {
            clear_for(root, path);
            symlink(target, root.join(path)).unwrap();
        }
        Op::Rename { from, to } => {
            let nested = |a: &str, b: &str| b.starts_with(&format!("{a}/"));
            if from == to || nested(from, to) || nested(to, from) || fs::symlink_metadata(root.join(from)).map_or(true, |m| m.is_dir()) {
                return;
            }
            clear_for(root, to);
            fs::rename(root.join(from), root.join(to)).unwrap();
        }
    }
}

#[derive(Debug, PartialEq)]
enum Node {
    File { hash: String, mode: u32, mtime_ns: i64 },
    Link(PathBuf),
}

/// Every file and symlink under `root` (directories are not synced as such).
fn snapshot(root: &Path) -> BTreeMap<String, Node> {
    fn walk(dir: &Path, prefix: &str, out: &mut BTreeMap<String, Node>) {
        for e in fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            let name = e.file_name().into_string().unwrap();
            let rel = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
            let m = fs::symlink_metadata(e.path()).unwrap();
            if m.is_dir() {
                walk(&e.path(), &rel, out);
            } else if m.file_type().is_symlink() {
                out.insert(rel, Node::Link(fs::read_link(e.path()).unwrap()));
            } else {
                let hash = blake3::hash(&read(&e.path())).to_hex()[..16].to_string();
                let mtime_ns = m.mtime() * 1_000_000_000 + m.mtime_nsec();
                out.insert(
                    rel,
                    Node::File {
                        hash,
                        mode: m.mode() & 0o777,
                        mtime_ns,
                    },
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, "", &mut out);
    out
}

proptest! {
    #![proptest_config(sync_config())]

    #[test]
    fn a_push_leaves_the_remote_copy_identical_after_any_changes(rounds in rounds(PUSH_PATHS, true)) {
        let s = Scratch::new();
        let p = s.project("app", "");
        let mut clock = 0;
        for ops in &rounds {
            for op in ops {
                apply(&p.root, op, &mut clock);
            }
            let out = p.sub("push", &[]);
            prop_assert!(out.status.success(), "{}", show(&out));
            let mut local = snapshot(&p.root);
            local.remove("mirako.toml");
            prop_assert_eq!(&local, &snapshot(&p.remote), "after {:?}", ops);
        }
    }

    #[test]
    fn a_pull_brings_back_any_changes_of_the_host_and_deletes_nothing_here(rounds in rounds(PULL_PATHS, false)) {
        let s = Scratch::new();
        let p = s.project("app", "");
        fs::create_dir_all(&p.remote).unwrap();
        let mut clock = 0;
        let mut before = snapshot(&p.root);
        for ops in &rounds {
            for op in ops {
                apply(&p.remote, op, &mut clock);
            }
            let out = p.sub("pull", &[]);
            prop_assert!(out.status.success(), "{}", show(&out));
            let (remote, local) = (snapshot(&p.remote), snapshot(&p.root));
            for (path, node) in &remote {
                prop_assert_eq!(local.get(path), Some(node), "{} after {:?}", path, ops);
            }
            for (path, node) in before.iter().filter(|(path, _)| !remote.contains_key(*path)) {
                prop_assert_eq!(local.get(path), Some(node), "{} kept after {:?}", path, ops);
            }
            before = local;
        }
    }
}
