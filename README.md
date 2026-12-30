# mirako

Run your builds on another machine without noticing.

```
mirako ./gradlew assembleDebug
```

mirako syncs the project to a remote host over ssh, runs the command there, and brings the
build outputs back. It is a single Rust binary, installed on both ends, in the spirit of
[Mainframer](https://github.com/buildfoundation/mainframer) and
[Mirakle](https://github.com/Adambl4/mirakle) but without rsync:

- **Content-hash sync.** Both sides keep a blake3 index (re-hashing only files whose size or
  mtime changed), exchange manifests once, and transfer only what differs. A warm sync of a
  5 000-file Android project is ~100 ms.
- **Block deltas for big outputs.** Files ≥ 256 KB that exist on both sides travel as rsync-style
  block deltas (64 KB blocks, rolling checksum + blake3). An 84 MB APK rebuilt after a
  one-line change comes back as ~200 KB on the wire.
- **zstd, pipelined, one ssh session.** Every phase (push, exec, pull) runs on the same
  connection; transfers stream without per-file round trips, and the requests of each phase
  are queued ahead of the replies they do not need: the whole round trip of a no-op run is
  three link latencies (handshake + push manifest, flush + exec, pull).
- **Never deletes locally.** The upload mirrors the remote to your sources (deletes there);
  the download only adds or replaces files, and none that you changed while the build ran.
  Your `.git`, `local.properties` and IDE state are untouched.
- **Output paths rewritten.** Remote paths in the build log are replaced by local ones, so
  error links in the terminal and the IDE keep working.
- **Android Studio support** through a Gradle init script that hands every build to
  mirako (and silently builds locally when the host is down).

## Install

Every [release](https://github.com/Nam0101/mirako/releases) has binaries for macOS (arm64),
Linux (x86_64 and arm64, static) and Windows (x86_64): put the one for your machine on `PATH`
as `mirako`. Or build it (Rust 1.99 or later):

```
cargo install --git https://github.com/Nam0101/mirako
```

Then, once:

```
mirako setup --host m4                   # global config, Gradle init script, agent on the host, handshake
```

`setup` first makes sure `ssh m4` works without a password (if not, it generates a key when
there is none and runs `ssh-copy-id`, which asks for the host's password once), reports what
the agent's non-interactive shell on the host sees (java, `ANDROID_HOME`, free disk) with a
warning for each missing piece, writes the Gradle init script, and handshakes, which puts this
binary on the host as `~/.local/bin/mirako` (`remote_bin`). A host with another OS or
architecture gets the release binary of this version for it instead, downloaded there (with
`curl`, or PowerShell on Windows); for one that has none (an Intel Mac, Windows on ARM) the agent
is built there by its own cargo from this version's release tag (`cargo install --git … --tag
v<version>`, a few minutes), which needs Rust 1.99 or later on the host.
From then on the client keeps both in step: a handshake that finds no agent, or one of another
version, installs it the same way and retries, and `mirako run` rewrites the Gradle init script
when it is out of date, so after a `cargo install` nothing else is needed. The pieces on their
own: `mirako init --global`, `mirako gradle-shim install`, `mirako remote-install --host m4`.

The remote needs whatever the command needs (JDK, Android SDK, …) reachable from a
non-interactive ssh shell. On macOS put `JAVA_HOME`/`ANDROID_HOME`/`PATH` in `~/.zshenv`; on a
Windows host make them environment variables of your user there.

### Windows

Windows runs natively at either end, with the OpenSSH that ships with it: no WSL, no Cygwin.

**As the client**, the machine you work on, with a macOS, Linux or Windows host:

- Windows has no `ssh-copy-id`: `mirako setup` adds your key to `~/.ssh/authorized_keys` of a
  Unix host itself (ssh asks for the host's password once). For a Windows host, put it in place
  yourself (below).
- Windows has no permission bits: every file is uploaded as 0755, which lets `./gradlew` run on
  a Unix host. It also needs LF line endings there (`gradlew text eol=lf` in `.gitattributes`).
- Symlinks among the downloaded files are not created; one line on stderr counts them
  (`exclude_remote_extra` leaves them out).
- With `fallback = true`, a `./gradlew …` that cannot reach the host runs the `gradlew.bat`
  next to it.

**As the host**, the build machine, for a client of any OS:

1. Turn on its OpenSSH server: Settings → System → Optional features → OpenSSH Server, then
   `Start-Service sshd; Set-Service sshd -StartupType Automatic` in an administrator PowerShell.
2. Key authentication: the key of a user in the Administrators group goes into
   `C:\ProgramData\ssh\administrators_authorized_keys` (which only Administrators and SYSTEM
   may read: `icacls administrators_authorized_keys /inheritance:r /grant Administrators:F /grant SYSTEM:F`),
   anyone else's into `%USERPROFILE%\.ssh\authorized_keys`.
3. `JAVA_HOME`, `ANDROID_HOME` and `PATH` as environment variables of your user (System
   Properties → Environment Variables, or `setx`): that is the environment of the builds.
4. `mirako setup --host <it>` on the client, which reports what the host has and installs the
   agent there: a copy of the client's binary from a Windows client, the `windows-x86_64`
   release binary otherwise (or, without one, `cargo install`, which needs Rust and the MSVC
   build tools on the host).

What differs from a Unix host:

- Every command mirako sends goes through the host's shell, `cmd.exe`, or PowerShell when
  OpenSSH's `DefaultShell` is set to it. The client finds out which on its first contact (cmd
  then says once on stderr that it does not know `~/.local/bin/mirako`) and remembers it, next
  to its index caches.
- `~` in `remote_bin` and `remote_folder` is your profile (`%USERPROFILE%`), and a `remote_bin`
  without an extension gets `.exe`: the defaults are `%USERPROFILE%\.local\bin\mirako.exe` and
  `%USERPROFILE%\mirako`.
- `./gradlew` runs the project's `gradlew.bat`: a command with a relative path runs the `.exe`,
  `.bat` or `.cmd` of that name in the project copy. Keep `gradlew.bat` with CRLF line endings
  (`*.bat text eol=crlf`, as Gradle's own `.gitattributes` has it).
- The build prints the project copy as `C:\Users\you\mirako\app\…`: those paths are
  rewritten to the client's, `/` for `\` on a macOS or Linux client.
- Stopping a run stops the command at once, with all it started (a job object holds them):
  Windows has no SIGTERM to give it first. A Gradle daemon an earlier run started is not part of
  it and stops the build as Gradle does when its client goes away.
- The Gradle daemon outlives the run, as on a Unix host. OpenSSH ends a session by killing
  every process in it, so the agent starts the command outside that job, and none of the
  session's pipes reach it (a daemon holding one would keep the client waiting).
- There are no permission bits: modes are not compared, and a file pulled from the host gets
  the mode of a new file on the client. Symlinks are not made on the host: each one is reported
  on stderr and the build runs without it.

## Configure

`mirako init --global` writes `~/.config/mirako/config.toml`:

```toml
host = "m4"                      # ssh host or ~/.ssh/config alias
remote_folder = "~/mirako"       # one sub-folder per project on the remote
remote_bin = "~/.local/bin/mirako"
fallback = true                  # run locally when the host is unreachable
# idle_minutes = 10              # two machines that build for each other: a build runs on the one nobody has touched for this long, or on the less loaded one when that is both or neither
# prefer_host = "Mon-Fri 08:30-18:00"   # with idle_minutes: in these hours "both or neither" goes to the host, whatever the loads; `prefer_here` keeps it here
gc_days = 7                      # remove a project's remote copy unused for this long (Gradle's caches there too); 0 = never
# gc_after_pull = ["build/intermediates", "build/tmp"]   # deleted on the remote after every pull: saves disk, costs a clean build next time
# shim_check = false             # Gradle shim: skip the ~0.1 s handshake before each build (a dead host then fails, or falls back, inside `mirako run`)
# env = ["KEYSTORE_PASSWORD", "ORG_GRADLE_PROJECT_*"]    # variables of this machine the remote command gets (a name, or a prefix ending in *)
# ssh = ["ssh", "-o", "BatchMode=yes"]
# exclude_local  = ["build"]
# exclude_remote = ["src", "build/intermediates", "!build/intermediates/apk_ide_redirect_file", "!build/intermediates/apk", "build/tmp", "build/kotlin", "build/kspCaches"]
# exclude_common = [".gradle", ".idea", ".git", ".kotlin", ".mirako", "mirako.toml", ".DS_Store"]
```

A `mirako.toml` next to `gradlew` overrides any of these per project (`mirako init` writes a
sample). The `*_extra` keys append instead of replacing:

```toml
exclude_remote_extra = ["build/reports"]
```

Patterns are rsync-like: `build` matches at any depth, `build/intermediates` matches that
relative path at any depth, `/local.properties` is anchored at the project root, `*.log` is a
glob that never crosses `/`. A `!pattern` keeps that path even if an earlier pattern excludes
it (Android Studio deploys through `apk_ide_redirect_file`, which points into
`build/intermediates/apk`, so both come back).

The default `exclude_remote` leaves on the host the Android intermediates nobody reads here
(`build/intermediates` but its `apk` and `apk_ide_redirect_file`, `build/tmp`, `build/kotlin`,
`build/kspCaches`), so a project without a `mirako.toml` pulls back only what Android Studio
uses. Setting `exclude_remote` replaces that list; `exclude_remote_extra` adds to it.

- `exclude_local`: not uploaded (your local build outputs)
- `exclude_remote`: not downloaded (sources on the remote, Android intermediates)
- `exclude_common`: never synced either way

A pull compares content: a file whose mode alone changed on the host keeps its mode here until
its content changes too.

You can go on working while a build runs. A file of the upload that you edit, create, delete or
replace after the run has scanned it stays as you left it: the pull does not write the host's older
copy over it, and one line on stderr names such files. What the build itself changed on the host (a
formatter, a new file) comes back as long as you did not touch the same file. Files outside the
upload, the build outputs, are always the host's, and so is everything in a `mirako pull` or a run
with `--no-push`, which have no upload to compare with.

`local.properties` is uploaded without its `sdk.dir`, `ndk.dir` and `cmake.dir` lines: the keys a
build reads from it (API keys, the secrets plugin) are there on the host, and the SDK is still
found through the host's `ANDROID_HOME`. It is never downloaded. This goes for every file of
that name in the project (an included build has its own). A `local.properties` written by hand
on the host is replaced like any other file, which 0.5 did not do: the host's SDK path belongs
in `ANDROID_HOME` (`mirako setup` checks it). To keep the file off the host altogether, add it
to `exclude_local_extra`; a copy an earlier run uploaded stays there until you delete it.

`env` names the environment variables of this machine that the remote command gets on top of
the host's own (signing passwords, `ORG_GRADLE_PROJECT_*` properties): a name, or a prefix
ending in `*`. They travel inside the ssh connection and are not written to the host's disk.

## Use

```
mirako ./gradlew assembleDebug              # push → run → pull
mirako run --no-pull -- ./gradlew test      # skip the download
mirako push | mirako pull | mirako check    # the phases on their own
mirako gc [--days N] [--dry-run]            # what is on the remote, remove the stale copies
mirako --help
```

Stopping a run (Ctrl-C, the stop button of Android Studio) stops the command on the host as
well: when the connection closes the agent sends SIGTERM to the command and everything it
started, and SIGKILL to what is left two seconds later at most (a Windows host ends them all at
once). Two runs of one project never overlap: the second waits for the first.

A connection that drops while the command runs has the same effect: the host stops the command, and
the run ends with exit code 2 and says to run it again. One that drops after the command has finished
costs nothing but time: the client connects again, up to three times (after 2, 5 and 15 seconds), and
fetches the outputs that are still missing. The command does not run a second time, and the run ends
with its exit code; when none of the three gets through, with 2 and a message that says how the
command ended.

A transfer that takes more than a second reports on stderr how far it is
(`push   42.0 MB of 95.4 MB, 12.1 MB/s`; a pull counts the bytes received): one line redrawn in
place on a terminal, a line every five seconds anywhere else. `mirako run --quiet` leaves it out.

A run then says where its time went, one line per phase: `ssh` is the connection, the agent
starting and the handshake; `push` and `pull` end with the scan times that were not hidden
behind other work, `(scan 0.4s, host scan 1.1s)`: the local scan (for a pull, what is left of it
once the command ends) and the wait for the host's first byte after it. A time under 50 ms is
left out.

### Keeping the remote's disk in check

Every project gets a copy under `remote_folder`, build outputs included, and it stays there
after you stop working on the project. After each run, and on `mirako gc`, the agent removes
the copies that have not been synced for more than `gc_days` days (default 7; the copy of the
project being built is never touched) and tells Gradle on the host to drop cache entries and
wrapper distributions unused for the same time (`~/.gradle/init.d/mirako-gc.gradle`, removed
again with `gc_days = 0`). A copy is recognised by the agent's own index of it, so other
directories in `remote_folder` are listed but never removed. Leftover `.mirako.*.tmp` files
from an interrupted transfer are deleted by the next scan on either side.

`gc_after_pull` goes further: the patterns are deleted inside the project's remote copy after
every pull, which is the one place the intermediates you never download can be reclaimed.
The next build is then a clean build there, so leave it unset unless the disk is the problem.

Use `ssh` `ControlMaster`/`ControlPersist` in `~/.ssh/config` so the connection is reused
between builds; the handshake then costs ~70 ms.

## Android Studio / `./gradlew`

```
mirako gradle-shim install     # writes ~/.gradle/init.d/mirako.gradle (`mirako setup` does this too)
```

From then on every Gradle build on this machine, including the ones Android Studio starts,
runs on the remote: the init script points Gradle at an empty stub project, registers a single
`mirako` task that invokes `mirako run -- ./gradlew <your args>`, and streams the output back.
Deploy-to-device works because the APK is pulled into `app/build/outputs` before Gradle
finishes.

- one build locally: `./gradlew <task> -x mirako` (or `-Pmirako.disabled`)
- `updateDaemonJvm` and `wrapper` (they edit the project's Gradle config) always run locally
- `install<Variant>` of a debug or release variant (`installDebug`, `:app:installProductionDebug`,
  `installDebugAndroidTest`) builds `assemble<Variant>` on the remote, then runs
  `adb install -r -t` here with the pulled APK (the one `build/outputs/apk/**/output-metadata.json`
  lists for that variant) on every attached device, or on the one `ANDROID_SERIAL` names. `adb`
  is the one under `sdk.dir` of `local.properties`, else under `ANDROID_HOME`, else on the `PATH`.
  With no device to install on the build fails before anything is sent or built: `adb devices`
  is asked first. A variant with several APKs (splits) fails with a message: build that one
  with `-x mirako`
- a build with any other `install…` task, or an `uninstall…`, `connected…` or `deviceCheck` one,
  runs locally: those talk to the device attached to this machine. Names are matched as typed,
  so an abbreviation (`iD`) goes to the host as it is. (Run in Android Studio is none of these:
  it assembles on the remote and deploys the pulled APK itself)
- tests started in the IDE (the gutter icon, a test run configuration of IntelliJ or Android
  Studio): from Gradle 8.3 on the IDE asks Gradle's test launcher for them, which looks the
  test tasks up in the build it runs, so that build runs locally and says so. With the
  registry key `gradle.testLauncherAPI.enabled` off (Find Action → `Registry…`) the IDE starts
  them as tasks (`:app:testDebugUnitTest --tests …`), and those run on the remote: the script
  calls `mirako run --test-events`, which puts `.gradle/mirako-test-events.gradle` into the
  project, uploads it and loads it with `--init-script`. Under it every test task prints its suites, tests, results and output as the
  `<ijLog>` lines the test console of the IDE reads from the build output, and always runs
  (never `UP-TO-DATE`). That build takes `--no-configuration-cache`
- a debug run of the IDE (tests or any other Gradle task) runs locally: its debugger attaches
  to a JVM on this machine
- one project always local: `mirako.enabled=false` in its `local.properties`
- host unreachable: the build simply runs locally. The script asks `mirako check` first (one
  handshake, ~0.1 s); `shim_check = false` in the global config skips that, and a dead host then
  fails the build, or with `fallback = true` runs it locally inside `mirako run`
- two machines that build for each other, and `idle_minutes` keeps this one's builds here (see
  [Two machines](#two-machines)): the build runs locally. The same `mirako check` answers that
- the script follows the binary: `mirako run`/`check` rewrite it when this binary's copy of it
  is out of date (after a `cargo install`, or a `shim_check` change); a mirako started from
  another path never touches it
- back to local builds for good: delete `~/.gradle/init.d/mirako.gradle`

## Two machines

You sit at one of two machines at a time, and the other one is free. Point each at the other
(`host`), install the Gradle shim on both, and set `idle_minutes = 10` in both global configs.
Nothing has to be switched when you move:

| used in the last 10 minutes | the build runs |
|---|---|
| one of the two | on the other |
| both, or neither | on the one preferred at this hour; without one, on the one with the lower 1-minute load average per core (where it was started on a tie) |

- It holds for `./gradlew` through the shim and for `mirako run`, each time one starts: a build
  that is running does not move. `mirako run --host …` always goes to that host.
- "Used" is a key press, a click or a mouse move, read from macOS (`HIDIdleTime`). An ssh session
  is not one. Linux and Windows do not tell: there, a client counts as in use and a host as idle.
- The preferred one is per machine, in its local time: `prefer_host = "Mon-Fri 08:30-18:00"` on one
  and `prefer_here = "Mon-Fri 08:30-18:00"` on the other name the same machine for office hours, so
  a lunch break does not bring builds to the desk you come back to. Not read on Windows.
- A host with less than 5 GiB free on the volume of its `remote_folder` gets no build, whoever is in
  use and whatever is preferred: the build stays here. Only `idle_minutes` asks for that; without it,
  or with `--host`, a build goes to a full host all the same.
- `mirako check` says where a build would go now, and why.

## How it works

```
╭──────────── local ────────────╮        ssh         ╭──────────── remote ───────────╮
│ scan + blake3 index (cached)  │ ◀─── manifest ──── │ scan + blake3 index (cached)  │
│ diff → Put / Delta / Delete   │ ═══ zstd frames ═▶ │ apply into tmp, rename        │
│ Exec                          │ ──────────────────▶│ ./gradlew …  (MIRAKO_REMOTE=1)│
│ rewrite paths, print          │ ◀═══ Output ═══════│                               │
│ meanwhile: scan outputs, sigs │ ── Pull ─────────▶ │ scan, diff against the client │
│ apply into tmp, rename        │ ◀═ Put / Delta ═══ │ rolling-checksum delta vs sig │
╰───────────────────────────────╯                    ╰───────────────────────────────╯
```

The download is driven by the client's own manifest: while the command runs, the client
scans its copy of the download scope, computes block signatures of its big files and sends
both up, so the moment the command exits the agent streams exactly what differs, deltas
included, without another exchange.

The protocol is length-prefixed postcard frames on the agent's stdin/stdout (`mirako serve`),
so nothing listens on a port and ssh handles auth and encryption.

## License

MIT
