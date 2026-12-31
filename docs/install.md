# Installing the native Wing commands

For a fresh install, run this as your own user in a shell such as Bash or Zsh.
If you have used Wing before, read [Changing an installation](#changing-an-installation) first.

```sh
curl -fsSL https://lpdink.github.io/wing-agent/install.sh | sh
```

Copy the `export PATH` line printed by the installer into your shell. For the
default location, the following commands put the new programs first and show
the client version.

```sh
export PATH="$HOME/.wing/bin:$PATH"
command -v wing wing-gateway
wing --version
```

To keep the change in new terminals, add the export to your shell profile.
Run `wing` to get started. The installer itself never launches either command,
changes shell profiles, edits YAML or starts or stops a gateway.

## Requirements

- Linux x86_64 with glibc 2.28 or newer, or macOS 13 or newer on Apple silicon
  in a native arm64 shell. On Linux, `getconf GNU_LIBC_VERSION` shows the libc version.
- `sh`, `curl`, `unzip`, Perl 5 with `JSON::PP` and `Digest::SHA`, and standard
  system utilities including `mktemp`, `sed`, `ln` and `uname`. Check the Perl
  modules with `perl -MJSON::PP -MDigest::SHA -e 1`. No Python, compiler or
  administrator access is needed to run the installer.
- HTTPS access to GitHub Pages, the GitHub API and release downloads. If a wheel
  download stalls or the connection breaks, the installer tries the identical
  file on PyPI. The GitHub API is still required and its public rate limit applies.
- A private writable Wing home on a filesystem that allows execution and hard
  links. The default is `~/.wing`. To use a different location, **export** an
  absolute `WING_HOME` before running the pipeline and keep it set when running
  Wing. Use a path without colons or control characters. Both commands go into
  `$WING_HOME/bin`. The installer refuses a symlink at `bin`.

## Selecting and checking a release

The [installer](../site/install.sh) asks GitHub for the latest published stable
release. To inspect the script first and select a specific release, save it in
an empty directory and run it with a version number. For example, to install 0.11.0
on a fresh system, run the following commands.

```sh
curl -fsSLo install.sh https://lpdink.github.io/wing-agent/install.sh
less install.sh
sh install.sh 0.11.0
```

The script selects one `wing-cli` wheel and one `wing-gateway` wheel for that
release and platform. It checks each download against the GitHub release asset's
SHA-256 before unpacking `wing` and `wing-gateway`. A wheel is a ZIP archive.
Both programs run directly. The hashes verify the release files against GitHub's
metadata and rely on GitHub and the publisher for authenticity.

On failure, check the message and retry once the cause is resolved. No command
is installed until both files have passed verification and extraction. The two
files are linked separately. If power loss interrupts this step, check both paths
before running Wing. Never run a partial pair.

## Changing an installation

The script stops if either destination exists, either command is on `PATH`, or
`WING_GATEWAY_CMD` is set, even to an empty string. It cannot detect every old
client, service or external session directory. Keep one writer for each data set.

1. Keep `WING_HOME` and `WING_SESSIONS_PATH` unchanged. Pause automation, let
   active work finish, close clients that might auto-start a gateway and run
   `wing stop` using the old installation. Confirm process exit and lock release.
   A closed port alone is insufficient. Never delete lock files to force a handoff.
2. [Make and verify a cold backup](upgrade.md#stop-and-back-up) of the whole
   Wing home, any external session root and symlink targets together. Include
   YAML, hidden files, database sidecars and permissions. Keep it private.
3. For a package-managed install, upgrade both commands together with the original
   package manager. For a previous shell install, move both old executables from
   `$WING_HOME/bin` into a private backup directory outside `PATH`. Check for
   other copies and stale `WING_GATEWAY_CMD` settings before rerunning the script.
4. Verify both command paths and `wing --version`. Run `wing start` and compare
   the version and commit in `wing status` with the client. Wing reuses a healthy
   gateway first. On cold start, `WING_GATEWAY_CMD` takes precedence over
   `$WING_HOME/bin/wing-gateway`, then Wing searches `PATH`.

To roll back, stop all writers, preserve the current state separately, and restore
the entire cold backup to its original paths with the matching older commands.
Later writes will remain in the newer copy.

To remove only a shell install, stop the gateway first, remove just the two
installed commands and undo your profile edits. Keep the Wing home and session data.

## Offline regression test

From the repository root, run `sh scripts/tests/test_install.sh`. It also needs
`zip`. It creates disposable homes, uses local wheel fixtures and simulates the
platform checks. It never contacts GitHub or starts a gateway.
