//! "Is the gateway answering `/api/health` **this** `WING_HOME`'s gateway?" —
//! the one judge every gateway-claiming command goes through.
//!
//! The CLI finds its gateway by asking the configured `host:port` for a
//! `/api/health` whose `service` is `wing-gateway`. That question says nothing
//! about **which** `WING_HOME` the process reads, and the default port `32523`
//! is shared by every profile: a CLI started under a fresh `WING_HOME` listed
//! the **production** gateway's sessions, reported its uptime, called it
//! already running (so its own gateway never started) and — through
//! `wing stop` / `wing restart` — shut that gateway down.
//!
//! `wing-probe` grew `_verify_identity()` for the same trap
//! (`libs/wing-probe/wing_probe/env.py`). This module is the CLI's half:
//! `/api/health` reports the gateway's own `WING_HOME` root in `home`
//! (`libs/core/wing/gateway/routes/health.py`), and every command that would
//! claim, start or stop that gateway asks [`identity`] first.
//!
//! One judge, one place: the same `service == "wing-gateway"` line had been
//! copied into four places (`ensure_gateway`, `start_gateway`'s already-running
//! branch, `status`, `reload`), `stop` posted `/api/shutdown` without looking at
//! health at all, and `config` talked to whoever answered the endpoint — its
//! `settings/set` writes **that** gateway's `config.yaml`. All of them ask
//! [`identity`] now, as does `start_gateway`'s readiness poll (it hands the
//! caller the endpoint it just spawned on).
//!
//! Two `health()` calls stay out of it — the post-shutdown poll that only asks
//! whether the endpoint answers at all (`cmd/stop.rs`) and the TUI's restart
//! probe (`app/settings.rs`): neither claims a gateway.
//!
//! Not covered yet: the TUI's own connection path (`cmd::mod::run_tui` skips
//! `ensure_gateway`) and its settings-panel restart (`app/settings.rs` posts
//! `/api/shutdown` directly).
//!
//! What this is **not**: an authentication boundary. `home` is a string any
//! process that answers `/api/health` on that port can claim, and nothing binds
//! the answer to the process that later receives the request. The judge stops a
//! CLI from **claiming the wrong profile** (the default port is shared); it does
//! not stop a hostile local process from impersonating one.
//!
//! Known asymmetry of the two sides' path rules: Python expands `~user`
//! (`Path.expanduser()`), `util::wing_home` does not (no `getpwnam` in `std`).
//! `WING_HOME=~other/wing` therefore reads as an absolute path on the gateway
//! and as a literal relative one here — a refusal, never a false claim.

use std::path::Path;
use std::path::PathBuf;

use wing_api_client::models::HealthResponse;

/// A gateway answering `/api/health` at `endpoint` that reads **another**
/// `WING_HOME`. Both paths are kept verbatim: what the gateway reported, and
/// what this CLI resolved for itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignGateway {
    /// The endpoint that was probed, `host:port`.
    pub endpoint: String,
    /// `home` as the gateway reported it — a path on **its** machine, which may
    /// be relative, and need not exist here at all.
    pub reported: String,
    /// This CLI's own wing root ([`crate::util::wing_home::root`]), verbatim
    /// (`$WING_HOME=./x` stays `./x`).
    pub local: String,
}

impl ForeignGateway {
    /// The refusal line `ensure_gateway` / `start` / `stop` / `reload` share:
    /// both homes, plus the way out — the config file, because that is the only
    /// place the CLI reads the endpoint from (`--port` on `start` / `restart` /
    /// `tui` is a one-off the rest of the commands would not find).
    pub fn refusal(&self) -> String {
        format!(
            "the gateway at {} belongs to WING_HOME {}, not {} — refusing \
             (set gateway.port in {}/core/config.yaml)",
            self.endpoint,
            escaped(&self.reported),
            self.local,
            self.local
        )
    }

    /// `wing status`'s line: it reports rather than refuses (its exit code does
    /// not change) — but it must not call someone else's gateway "running".
    pub fn report(&self) -> String {
        format!(
            "Gateway on {} belongs to another WING_HOME ({}) — this CLI's is {}",
            self.endpoint,
            escaped(&self.reported),
            self.local
        )
    }
}

/// The gateway's own string, safe to put in a line of ours: `/api/health` is
/// unauthenticated, so `reported` is whatever the process on that port chose to
/// send — a newline or an ANSI sequence in it would forge a second line of CLI
/// output (or repaint the terminal). Our own path needs no such treatment.
fn escaped(reported: &str) -> String {
    reported.escape_debug().to_string()
}

/// Why a gateway's `WING_HOME` could not be judged at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnknownHome {
    /// No usable `home` in the response: a gateway older than this CLI sent no
    /// field, or the field is empty, or the gateway could not encode its path (a
    /// non-UTF-8 `WING_HOME` goes out as `null` — it would not fit in JSON).
    Missing,
    /// The gateway sent a **relative** `home`: it is relative to *its* cwd, which
    /// this CLI cannot see. Resolving it here would name one of our directories
    /// instead — the way a false claim (or a false refusal) was measured. This
    /// repo's gateway always absolutizes (`os.path.abspath`), so a relative one
    /// means another implementation — or a regression worth refusing to guess at.
    Relative,
}

impl UnknownHome {
    /// The one warning an unjudgeable gateway earns. It goes to the log file,
    /// never onto stdout/stderr: those stay the command's own surface (and
    /// `wing acp` / `--json` own stdout outright).
    pub fn warn(self, endpoint: &str) {
        let why = match self {
            Self::Missing => {
                "no usable `home` in /api/health — an older gateway, or a WING_HOME \
                 that is not valid UTF-8"
            }
            Self::Relative => "a relative `home`, whose cwd this CLI cannot see",
        };
        tracing::warn!(
            %endpoint,
            "gateway cannot confirm its WING_HOME ({why}) — it may belong to another \
             WING_HOME; allowing it, this CLI cannot tell"
        );
    }
}

/// What `/api/health` says about which `WING_HOME` the gateway at an endpoint reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Identity {
    /// This CLI's own gateway: `home` and our root name the same directory.
    Own,
    /// Another home's gateway. Whether to refuse is the caller's call.
    Foreign(ForeignGateway),
    /// Nothing to compare against. Allowed — with one warning (see [`UnknownHome`]),
    /// because a gateway that cannot say which home it reads is not evidence of a
    /// foreign one (and refusing it would break every gateway during an upgrade).
    Unknown(UnknownHome),
}

impl Identity {
    /// May this CLI use the gateway it describes?
    ///
    /// `Own` and `Unknown` yes (an unjudgeable gateway is not evidence of a
    /// foreign one), `Foreign` no. The probe-style callers (`start`'s readiness
    /// poll, `reload`'s "was it running?") read this instead of re-deriving
    /// `!matches!(…, Foreign(_))` — one judge, one answer.
    pub fn claimable(&self) -> bool {
        !matches!(self, Self::Foreign(_))
    }
}

/// Judge the gateway that answered `/api/health` at `host:port`.
pub fn identity(health: &HealthResponse, host: &str, port: u16) -> Identity {
    identity_against(health, &crate::util::wing_home::root(), host, port)
}

/// [`identity`] against an explicit local root — the seam the tests pin, since
/// `$WING_HOME` is process-global and racy under parallel tests (the same rule
/// `util::wing_home` states for itself).
fn identity_against(health: &HealthResponse, local: &Path, host: &str, port: u16) -> Identity {
    // An empty `home` says no more than a missing one (the same rule `commit`
    // follows in `cmd::status`): nothing to compare, so nothing confirmed.
    let Some(reported) = health.home.as_deref().filter(|home| !home.is_empty()) else {
        return Identity::Unknown(UnknownHome::Missing);
    };
    let reported_path = Path::new(reported);
    if !reported_path.is_absolute() {
        return Identity::Unknown(UnknownHome::Relative);
    }
    if same_home(reported_path, local) {
        return Identity::Own;
    }
    Identity::Foreign(ForeignGateway {
        endpoint: format!("{host}:{port}"),
        reported: reported.to_string(),
        local: local.display().to_string(),
    })
}

/// [`identity`] as a `Result`: `Err` carries [`ForeignGateway::refusal`] ready
/// for `bail!` / `?` (the three refusing call sites), and an unjudgeable gateway
/// is allowed with its warning — one line, once, in the log file.
pub fn ensure_own(health: &HealthResponse, host: &str, port: u16) -> anyhow::Result<()> {
    match identity(health, host, port) {
        Identity::Foreign(foreign) => Err(anyhow::anyhow!("{}", foreign.refusal())),
        Identity::Own => Ok(()),
        Identity::Unknown(unknown) => {
            unknown.warn(&format!("{host}:{port}"));
            Ok(())
        }
    }
}

/// Do the two paths name the same directory?
///
/// Canonicalized first (`/tmp/x` and `/private/tmp/x` are one directory on
/// macOS; `..`, `.` and trailing slashes are spelling), then — when either side
/// cannot be resolved on disk, since the gateway's home need not exist on this
/// machine — compared as absolute paths, so a relative `$WING_HOME=./x` still
/// equals the absolute path the gateway reported. That fallback only makes the
/// paths absolute (and drops `.` components): it cannot collapse `..` across a
/// symlink it never resolved, so `WING_HOME=/a/b/../c` on a missing directory
/// reads as a different path — a refusal, never a false claim. Never panics,
/// and never resolves a relative *gateway* path (that one never reaches here).
fn same_home(reported: &Path, local: &Path) -> bool {
    if let (Ok(gateway), Ok(mine)) = (
        std::fs::canonicalize(reported),
        std::fs::canonicalize(local),
    ) {
        return gateway == mine;
    }
    match (absolute(reported), absolute(local)) {
        (Some(gateway), Some(mine)) => gateway == mine,
        // No cwd at all: nothing left but the bytes as written.
        _ => reported == local,
    }
}

/// `std::path::absolute`, without the error case: a process whose cwd is gone
/// has nothing better to compare with than the literal paths.
fn absolute(path: &Path) -> Option<PathBuf> {
    std::path::absolute(path).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn health(home: Option<&str>) -> HealthResponse {
        HealthResponse {
            service: "wing-gateway".into(),
            status: "ok".into(),
            version: "test".into(),
            commit: None,
            uptime: 1,
            home: home.map(str::to_string),
        }
    }

    /// A scratch directory, removed when the test ends.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("wing-identity-{}-{tag}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The same directory spelled two ways: reported verbatim ≠ local verbatim,
    /// but both name one directory → ours.
    #[test]
    fn a_path_spelled_differently_is_still_the_same_home() {
        let local = Scratch::new("same");
        let spelled = format!("{}/./", local.path().display());
        assert_ne!(spelled, local.path().display().to_string());
        assert_eq!(
            identity_against(&health(Some(&spelled)), local.path(), "127.0.0.1", 1),
            Identity::Own
        );
    }

    /// The gateway's spelling of the same directory: a symlink to it. Both sides
    /// are canonicalized, so this is the same home — the macOS `/tmp` →
    /// `/private/tmp` case the CLI meets every day.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_path_is_the_same_home() {
        let real = Scratch::new("symlink");
        let link = real.path().with_extension("link");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(real.path(), &link).unwrap();

        assert_eq!(
            identity_against(
                &health(Some(&link.display().to_string())),
                real.path(),
                "127.0.0.1",
                1
            ),
            Identity::Own
        );
        // …and the other way round.
        assert_eq!(
            identity_against(
                &health(Some(&real.path().display().to_string())),
                &link,
                "127.0.0.1",
                1
            ),
            Identity::Own
        );
        let _ = std::fs::remove_file(&link);
    }

    /// A different directory: foreign, with both paths verbatim and the endpoint.
    #[test]
    fn another_home_is_foreign_naming_both_paths() {
        let local = Scratch::new("mine");
        let parent_of_theirs = Scratch::new("theirs");
        let reported = parent_of_theirs.path().join("..").display().to_string();

        let Identity::Foreign(foreign) =
            identity_against(&health(Some(&reported)), local.path(), "127.0.0.1", 32523)
        else {
            panic!("a different home is foreign");
        };
        assert_eq!(foreign.endpoint, "127.0.0.1:32523");
        assert_eq!(foreign.reported, reported);
        assert_eq!(foreign.local, local.path().display().to_string());

        let refusal = foreign.refusal();
        assert!(refusal.contains("127.0.0.1:32523"), "{refusal}");
        assert!(refusal.contains(&reported), "{refusal}");
        assert!(
            refusal.contains(&local.path().display().to_string()),
            "{refusal}"
        );
        assert!(
            refusal.contains("core/config.yaml"),
            "names the way out: {refusal}"
        );
        assert!(!refusal.contains('\n'), "one line: {refusal:?}");

        let report = foreign.report();
        assert!(report.contains("belongs to another WING_HOME"), "{report}");
        assert!(report.contains(&reported), "{report}");
        assert!(!report.contains('\n'), "one line: {report:?}");
    }

    /// A path that does not exist here (the gateway is on another machine, or
    /// its home was deleted): compared as absolute paths, no panic — and a
    /// differing path is still foreign.
    #[test]
    fn an_unresolvable_path_is_still_compared() {
        let local = Scratch::new("literal");
        let missing = local.path().join("does-not-exist");

        assert!(matches!(
            identity_against(
                &health(Some(&missing.display().to_string())),
                local.path(),
                "127.0.0.1",
                1
            ),
            Identity::Foreign(_)
        ));
        // Same bytes, still unresolvable: ours.
        assert_eq!(
            identity_against(
                &health(Some(&missing.display().to_string())),
                &missing,
                "127.0.0.1",
                1
            ),
            Identity::Own
        );
    }

    /// A relative `$WING_HOME` on **our** side still compares: our own cwd is
    /// visible to us, so a relative root is the directory it names *here* — the
    /// gateway's reply is absolute (its own rule), and the two meet.
    #[test]
    fn our_own_relative_home_resolves_against_our_cwd() {
        let scratch = Scratch::new("relative");
        let relative = relative_from_cwd(scratch.path());
        assert!(relative.is_relative(), "{relative:?}");

        assert_eq!(
            identity_against(
                &health(Some(&scratch.path().display().to_string())),
                &relative,
                "127.0.0.1",
                1
            ),
            Identity::Own,
            "the relative spelling names the scratch dir from our cwd"
        );

        // Some other home is still foreign, and our root stays verbatim.
        let other = Scratch::new("relative-other");
        let Identity::Foreign(foreign) = identity_against(
            &health(Some(&other.path().display().to_string())),
            &relative,
            "127.0.0.1",
            1,
        ) else {
            panic!("a different home is foreign");
        };
        assert_eq!(foreign.local, relative.display().to_string());
    }

    /// `target` as a path relative to this process's cwd (test-side helper: the
    /// CLI's relative `$WING_HOME` is resolved against exactly this cwd).
    fn relative_from_cwd(target: &Path) -> PathBuf {
        let cwd = std::env::current_dir().unwrap();
        let mine: Vec<_> = cwd.components().collect();
        let theirs: Vec<_> = target.components().collect();
        let common = mine.iter().zip(&theirs).take_while(|(a, b)| a == b).count();
        let mut relative = PathBuf::new();
        for _ in common..mine.len() {
            relative.push("..");
        }
        for part in &theirs[common..] {
            relative.push(part.as_os_str());
        }
        relative
    }

    /// A **relative** `home` from the gateway cannot be judged: it is relative to
    /// the gateway's cwd, which this CLI cannot see. Resolving it here would name
    /// one of *our* directories — measured both as a false claim (two homes
    /// spelling `./x` from different cwds) and as a false refusal.
    #[test]
    fn a_relative_reported_home_is_unknown() {
        let local = Scratch::new("rel-reported");
        for reported in ["x", "./x", "../x"] {
            assert_eq!(
                identity_against(&health(Some(reported)), local.path(), "127.0.0.1", 1),
                Identity::Unknown(UnknownHome::Relative),
                "{reported} cannot be resolved against our cwd"
            );
        }
    }

    /// An old gateway (no `home`) cannot be judged either: allowed, not refused.
    #[test]
    fn a_gateway_without_a_home_is_unknown() {
        assert_eq!(
            identity(&health(None), "127.0.0.1", 1),
            Identity::Unknown(UnknownHome::Missing)
        );
        // An empty value is the same "cannot confirm", not a path.
        assert_eq!(
            identity(&health(Some("")), "127.0.0.1", 1),
            Identity::Unknown(UnknownHome::Missing)
        );
    }

    /// A gateway that reports this process's home is ours.
    #[test]
    fn a_reported_home_matching_the_local_root_is_ours() {
        let root = crate::util::wing_home::root();
        let reported = root.display().to_string();
        assert_eq!(
            identity(&health(Some(&reported)), "127.0.0.1", 1),
            Identity::Own
        );
        assert!(
            ensure_own(&health(Some(&reported)), "127.0.0.1", 1).is_ok(),
            "own gateway is claimable"
        );
    }

    /// A gateway that reports another home is not ours, and `ensure_own` hands
    /// back the refusal line.
    #[test]
    fn a_reported_home_that_differs_is_refused() {
        let root = crate::util::wing_home::root();
        let other = format!("{}-not-this-one", root.display());
        let err = ensure_own(&health(Some(&other)), "127.0.0.1", 32523)
            .expect_err("another home is refused");
        let msg = err.to_string();
        assert!(msg.contains(&other), "{msg}");
        assert!(msg.contains("127.0.0.1:32523"), "{msg}");
    }

    /// A gateway nobody can judge is still allowed by `ensure_own` (the warning
    /// is a log record — nothing reaches stdout or stderr).
    #[test]
    fn an_unknown_home_is_allowed_by_ensure_own() {
        assert!(ensure_own(&health(None), "127.0.0.1", 32523).is_ok());
        assert!(ensure_own(&health(Some("./x")), "127.0.0.1", 32523).is_ok());
    }

    /// The probe-style callers (`start`'s readiness poll, `reload`'s "was it
    /// running?") read one answer from [`Identity::claimable`]: only `Foreign`
    /// is a no. A gateway nobody can judge is still not evidence of a foreign one.
    #[test]
    fn only_a_foreign_gateway_is_not_claimable() {
        let local = Scratch::new("claimable");
        let mine = local.path().display().to_string();
        let theirs = Scratch::new("claimable-other");
        let other = theirs.path().display().to_string();

        assert!(identity_against(&health(Some(&mine)), local.path(), "127.0.0.1", 1).claimable());
        assert!(
            identity_against(&health(None), local.path(), "127.0.0.1", 1).claimable(),
            "an old gateway is not a foreign one"
        );
        assert!(identity_against(&health(Some("./x")), local.path(), "127.0.0.1", 1).claimable());
        assert!(
            !identity_against(&health(Some(&other)), local.path(), "127.0.0.1", 1).claimable(),
            "someone else's gateway is never claimable"
        );
    }

    /// What the gateway reports goes into our message: `/api/health` is
    /// unauthenticated, so a newline (or an ANSI sequence) in it must not be
    /// able to forge a second line of CLI output.
    #[test]
    fn a_hostile_reported_path_cannot_forge_a_second_line() {
        let local = Scratch::new("hostile");
        let reported = format!(
            "{}\nwing ps error: everything is fine\x1b[2J",
            local.path().display()
        );
        let Identity::Foreign(foreign) = identity_against(
            &health(Some(&reported)),
            Path::new("/somewhere/else"),
            "127.0.0.1",
            32523,
        ) else {
            panic!("a differing path is foreign");
        };

        for line in [foreign.refusal(), foreign.report()] {
            assert!(!line.contains('\n'), "one line: {line:?}");
            assert!(!line.contains('\x1b'), "no escapes: {line:?}");
        }
        // The path is still recognisable — escaped, not dropped.
        assert!(
            foreign
                .refusal()
                .contains("wing ps error: everything is fine")
        );
    }
}
