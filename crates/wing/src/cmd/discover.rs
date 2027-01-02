//! Gateway executable discovery — search in known locations.

use std::path::{Path, PathBuf};

/// Find the `wing-gateway` executable.
///
/// Search order:
/// 1. `$WING_GATEWAY_CMD` environment variable. On Unix it must be an absolute
///    path or a relative path with a directory, such as `./wing-gateway`.
/// 2. `~/.wing/venv/bin/wing-gateway`
/// 3. `$PATH`
pub fn find_gateway_executable() -> anyhow::Result<PathBuf> {
    // 1. Environment override.
    if let Some(cmd) = std::env::var_os("WING_GATEWAY_CMD") {
        if cmd.is_empty() {
            anyhow::bail!("$WING_GATEWAY_CMD is empty; set it to an executable file path");
        }
        #[cfg(unix)]
        if !cmd.as_encoded_bytes().contains(&b'/') {
            anyhow::bail!(
                "WING_GATEWAY_CMD requires a path with a directory. \
                 Use a relative path such as ./wing-gateway or an absolute path."
            );
        }
        let path = PathBuf::from(cmd);
        if is_executable(&path) {
            return Ok(path);
        }
        anyhow::bail!("$WING_GATEWAY_CMD set to {path:?} but not an executable file");
    }

    // 2. Standard install path.
    let venv_path = super::backend_config::wing_root()
        .join("venv")
        .join("bin")
        .join("wing-gateway");
    if is_executable(&venv_path) {
        return Ok(venv_path);
    }

    // 3. Search $PATH.
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            // An empty PATH item selects the current directory. Keep it explicit for Command.
            #[cfg(unix)]
            let dir = if dir.as_os_str().is_empty() {
                PathBuf::from(".")
            } else {
                dir
            };
            let candidate = dir.join("wing-gateway");
            if is_executable(&candidate) {
                return Ok(candidate);
            }
        }
    }

    anyhow::bail!(
        "wing-gateway not found. Searched:\n  \
         1. $WING_GATEWAY_CMD (not set)\n  \
         2. ~/.wing/venv/bin/wing-gateway (not found)\n  \
         3. $PATH (not found)\n\
         \n\
         Install the gateway: pip install wing-agent\n\
         Or set WING_GATEWAY_CMD to the executable path."
    );
}

/// Check if a path is a regular file with execute permission.
fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.is_file()
            && path
                .metadata()
                .map(|m| m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
    }

    #[cfg(not(unix))]
    {
        path.is_file()
    }
}
