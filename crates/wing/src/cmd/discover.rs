//! Gateway executable discovery for a cold start.

use std::env;
use std::path::{Path, PathBuf, absolute};

/// Treat the override as one executable path, including spaces or non-UTF-8 bytes.
/// Return an absolute path so `Command` never searches PATH again for a bare name.
pub fn find_gateway_executable() -> anyhow::Result<PathBuf> {
    if let Some(cmd) = env::var_os("WING_GATEWAY_CMD") {
        let path = PathBuf::from(cmd);
        anyhow::ensure!(
            is_executable(&path),
            "$WING_GATEWAY_CMD set to '{}' but not an executable file",
            path.display()
        );
        return Ok(absolute(path)?);
    }

    let root = super::backend_config::wing_root();
    let path = env::var_os("PATH");
    let dirs = [root.join("bin"), root.join("venv/bin")]
        .into_iter()
        .chain(path.iter().flat_map(env::split_paths));
    let mut searched = Vec::new();
    for dir in dirs {
        let candidate = dir.join("wing-gateway");
        if is_executable(&candidate) {
            return Ok(absolute(candidate)?);
        }
        searched.push(candidate.display().to_string());
    }
    anyhow::bail!(
        "wing-gateway not found. Searched for an executable in order:\n  {}\n\n\
         Install the gateway: pip install wing-agent\n\
         Or set WING_GATEWAY_CMD to the executable path.",
        searched.join("\n  ")
    );
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        // A mode bit for a different user does not grant us execute permission.
        path.is_file()
            && CString::new(path.as_os_str().as_bytes()).is_ok_and(|name| {
                // SAFETY: name owns the NUL-terminated buffer for the duration of access.
                unsafe { libc::access(name.as_ptr(), libc::X_OK) == 0 }
            })
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}
