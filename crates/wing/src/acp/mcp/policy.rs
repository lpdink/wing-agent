//! Process-local grants. Only a validated local manifest may supply a command to spawn.

use std::collections::HashSet;
use std::fs::OpenOptions;
use std::path::Path;
use std::sync::Arc;

use agent_client_protocol::Error;
use serde::Deserialize;
use serde_json::{Value, json};

use super::super::AcpArgs;

pub(in crate::acp) struct Policy {
    t3: bool,
    programs: Vec<Arc<Program>>,
}

pub(in crate::acp) enum Server {
    T3,
    Stdio(Arc<Program>),
}

#[derive(Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(in crate::acp) struct Program {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub(super) env: Vec<Variable>,
}

#[derive(Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Variable {
    pub name: String,
    pub value: String,
}

#[cfg(unix)]
fn private_manifest(mode: u32, owner: u32, user: u32) -> bool {
    mode & 0o077 == 0 && (owner == user || owner == 0)
}

fn read_programs(path: &Path) -> anyhow::Result<Vec<Arc<Program>>> {
    anyhow::ensure!(
        path.is_absolute(),
        "MCP trust file requires an absolute path"
    );
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    anyhow::ensure!(meta.is_file(), "Expected a regular MCP trust file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no preconditions.
        let uid = unsafe { libc::geteuid() };
        anyhow::ensure!(
            private_manifest(meta.mode(), meta.uid(), uid),
            "Use a private MCP trust file (owner or root, chmod 600)"
        );
    }
    let programs: Vec<Program> = serde_json::from_reader(file).map_err(|_| {
        anyhow::anyhow!(
            "Invalid MCP trust file. Expected a JSON array of name, command, args and env entries."
        )
    })?;
    let mut names = HashSet::new();
    for program in &programs {
        let mut variables = HashSet::new();
        anyhow::ensure!(
            !program.name.trim().is_empty()
                && !program.name.contains(char::is_control)
                && names.insert(&program.name)
                && Path::new(&program.command).is_absolute()
                && !program.command.contains('\0')
                && !program.args.iter().any(|s| s.contains('\0'))
                && program.env.iter().all(|var| !var.name.is_empty()
                    && !var.name.contains(['=', '\0'])
                    && !var.value.contains('\0')
                    && variables.insert(&var.name)),
            "Expected unique MCP names and variables, an absolute executable, and valid arguments"
        );
    }
    Ok(programs.into_iter().map(Arc::new).collect())
}

impl Policy {
    pub fn load(args: &AcpArgs) -> anyhow::Result<Self> {
        Ok(Self {
            t3: args.trust_mcp_acp.as_deref() == Some("t3-code"),
            programs: args
                .trust_mcp_stdio
                .as_deref()
                .map(read_programs)
                .transpose()?
                .unwrap_or_default(),
        })
    }

    pub fn enabled(&self) -> bool {
        self.t3 || !self.programs.is_empty()
    }

    pub fn servers(&self, params: &Value, v2: bool) -> Result<Vec<Server>, Error> {
        let Some(raw) = params.get("mcpServers") else {
            return Ok(Vec::new());
        };
        let entries = raw
            .as_array()
            .ok_or_else(|| Error::new(-32602, "mcpServers must be an array of MCP servers."))?;
        let mut names = HashSet::new();
        let mut servers = Vec::new();
        for entry in entries {
            let invalid = || {
                Error::new(
                    -32602,
                    "Unsupported or unauthorized MCP server in mcpServers. For stdio, check --trust-mcp-stdio and the exact launch specification.",
                )
            };
            let name = entry["name"].as_str().ok_or_else(invalid)?;
            if !names.insert(name) {
                return Err(Error::new(
                    -32602,
                    "Duplicate MCP server name in mcpServers.",
                ));
            }
            if v2 && entry == &json!({"type":"acp","name":"t3-code","serverId":"t3-code"}) {
                if !self.t3 {
                    return Err(Error::new(
                        -32602,
                        "MCP access denied for t3-code in mcpServers. Trust this T3 client explicitly with --trust-mcp-acp t3-code.",
                    ));
                }
                servers.push(Server::T3);
                continue;
            }
            let mut value = entry.clone();
            if v2
                && value.as_object_mut().and_then(|obj| obj.remove("type")) != Some(json!("stdio"))
            {
                return Err(invalid());
            }
            let requested: Program = serde_json::from_value(value).map_err(|_| invalid())?;
            let grant = self
                .programs
                .iter()
                .find(|grant| grant.as_ref() == &requested)
                .ok_or_else(invalid)?;
            servers.push(Server::Stdio(Arc::clone(grant)));
        }
        Ok(servers)
    }
}

#[cfg(all(test, unix))]
#[test]
fn trust_requires_a_private_manifest_owned_by_root_or_the_caller() {
    assert!(private_manifest(0o600, 42, 42));
    assert!(private_manifest(0o400, 0, 42));
    assert!(!private_manifest(0o600, 43, 42));
    assert!(!private_manifest(0o640, 0, 42));
    assert!(!private_manifest(0o601, 42, 42));
}
