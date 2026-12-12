//! What it takes to start an ACP agent: a descriptor with no shell syntax in it.

use std::path::PathBuf;
use std::sync::Arc;

use nodespace_core::secrets::ApprovalKey;
use nodespace_core::services::NodeService;
use nodespace_types::{EnvSecret, ToolCliFields, ToolMcpFields};

use super::wire::AcpError;
use crate::local_agent::remote_tools::{assess_stored, starts_a_program, RemoteToolKind};

/// Most arguments, environment entries and credential references one launch has.
const MAX_ENTRIES: usize = 64;
/// Longest program path, argument or environment value.
const MAX_FIELD_BYTES: usize = 8192;

/// How an ACP agent is started. The program is run directly (never through a
/// shell). Its environment is not inherited: it is the base variables of the
/// shared process helper, the declared literal entries, the named daemon
/// variables that are set, and the declared credentials.
#[derive(Debug, Clone, Default)]
pub struct AcpLaunch {
    /// The program: an absolute path, or a name found on the daemon's `PATH`.
    pub program: String,
    pub args: Vec<String>,
    /// Environment entries with fixed values.
    pub literal_env: Vec<(String, String)>,
    /// Names of daemon variables passed through when set (beyond the base set).
    /// Like a credential, only for a launch that carries an [`AcpApproval`].
    pub daemon_env: Vec<String>,
    /// Environment entries whose values are credentials, read from the secret
    /// store inside the startup time limit, and only for a launch that carries
    /// an [`AcpApproval`] covering this program, its arguments and every one
    /// of them, and that sets no environment entry of its own: any other is
    /// refused before any credential is read.
    pub secrets: Vec<EnvSecret>,
    /// What the person confirmed at the screen for this program, with the
    /// program file's content pinned. Required when `secrets` or `daemon_env`
    /// names any.
    pub approval: Option<AcpApproval>,
    /// The directory the agent runs in: an absolute path to an existing
    /// directory. A fresh private one, removed afterwards, when `None`.
    pub working_dir: Option<PathBuf>,
    /// The agent's `HOME`, in place of the daemon's: an absolute path to an
    /// existing directory. The daemon's `HOME` when `None`.
    pub home: Option<PathBuf>,
}

/// The confirmation a launch that is given anything of the daemon's (a
/// credential, a daemon variable) needs: the same one a remote tool has.
///
/// Only [`AcpApproval::confirmed`] makes one, and only for a remote tool the
/// offering gate admits (`local_agent::remote_tools::assess_stored`): one the
/// person approved at the screen (`local_agent::tool_approval`), whose approval
/// record is in effect, and which carries the SHA-256 of the program file that
/// record pinned. It holds what the person was shown: the program, its
/// arguments and the credentials. A launch must run exactly that program with
/// exactly those arguments, with no environment entries of its own, and may be
/// given only those credentials. Right before any credential is read the gate
/// is run again ([`AcpApproval::recheck`]), so a tool turned off, edited or
/// whose approval ended since stands for nothing; right before the program
/// starts its file is checked against the pin
/// (`local_agent::process::check_program_file`), so a file replaced since the
/// confirmation (an update included) is not started and gets nothing.
#[derive(Clone)]
pub struct AcpApproval {
    node_service: Arc<NodeService>,
    key: Arc<ApprovalKey>,
    /// The approved tool node.
    node_id: String,
    /// The approval tag that verified (`approved_binding`).
    approval_tag: String,
    /// The program's full path, as the approval wrote it.
    program: String,
    /// SHA-256 of the program file, as the approval recorded it.
    program_sha256: String,
    /// The arguments the person was shown.
    args: Vec<String>,
    /// The credentials the person was shown.
    secrets: Vec<EnvSecret>,
}

impl std::fmt::Debug for AcpApproval {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpApproval")
            .field("node_id", &self.node_id)
            .field("program", &self.program)
            .field("program_sha256", &self.program_sha256)
            .field("args", &self.args)
            .field("secrets", &self.secrets)
            .finish_non_exhaustive()
    }
}

impl AcpApproval {
    /// The confirmation the tool `node_id` of `node_service`'s database holds
    /// for the program it starts, under `key`, the daemon's approval key: the
    /// offering gate is run on the node as stored now. Refused for a node that
    /// is not a remote tool the gate admits (not approved, turned off, edited
    /// since, its approval not in effect), a tool that starts no program or
    /// has no pinned content, or one whose binding cannot be read.
    pub async fn confirmed(
        node_service: &Arc<NodeService>,
        key: &Arc<ApprovalKey>,
        node_id: &str,
    ) -> Result<Self, AcpError> {
        let refused = |why: String| {
            AcpError::NotApproved(format!(
                "the tool `{node_id}` cannot stand for the agent: {why}"
            ))
        };
        let node = node_service
            .get_node(node_id)
            .await
            .map_err(|e| refused(format!("it cannot be read ({e})")))?
            .ok_or_else(|| refused("it does not exist".to_string()))?;
        let chain = node_service
            .resolve_type_chain(&node.node_type)
            .await
            .map_err(|_| refused("it is not a remote tool".to_string()))?;
        let tool = assess_stored(node_service, &node, &chain, Some(key)).map_err(|why| {
            refused(format!(
                "it is not approved on this device with its approval in effect ({why:?})"
            ))
        })?;
        let Some(program_sha256) = tool.program_sha256.clone() else {
            return Err(refused(
                "no program content is pinned by its approval".to_string(),
            ));
        };
        if !starts_a_program(tool.kind, tool.binding()) {
            return Err(refused("it starts no program".to_string()));
        }
        let (program, args, secrets) = match tool.kind {
            RemoteToolKind::Cli => ToolCliFields::from_bucket(tool.binding())
                .map(|f| (f.program, f.args, f.env))
                .map_err(|e| e.0),
            RemoteToolKind::Mcp => ToolMcpFields::from_bucket(tool.binding())
                .map(|f| (f.command, f.args, f.env))
                .map_err(|e| e.0),
            RemoteToolKind::Rest => return Err(refused("it starts no program".to_string())),
        }
        .map_err(|why| refused(format!("its binding is not valid ({why})")))?;
        let Some(program) = program else {
            return Err(refused("its binding names no program".to_string()));
        };
        Ok(Self {
            node_service: Arc::clone(node_service),
            key: Arc::clone(key),
            node_id: tool.node_id,
            approval_tag: tool.approval_tag,
            program,
            program_sha256,
            args: args.unwrap_or_default(),
            secrets: secrets.unwrap_or_default(),
        })
    }

    /// The approved tool node.
    #[cfg(test)]
    pub(crate) fn node_id(&self) -> &str {
        &self.node_id
    }

    /// Runs the gate again on the tool as stored now and returns the pin it
    /// carries: refused when the tool was turned off, edited or its approval
    /// ended since this confirmation was taken, or it no longer holds what
    /// was confirmed.
    pub(crate) async fn recheck(&self) -> Result<String, AcpError> {
        let now = Self::confirmed(&self.node_service, &self.key, &self.node_id)
            .await
            .map_err(|e| match e {
                AcpError::NotApproved(why) => AcpError::NotApproved(format!(
                    "the confirmation no longer holds: {why}; no credential was read"
                )),
                other => other,
            })?;
        let same = now.approval_tag == self.approval_tag
            && now.program == self.program
            && now.program_sha256 == self.program_sha256
            && now.args == self.args
            && now.secrets == self.secrets;
        if !same {
            return Err(AcpError::NotApproved(
                "the tool changed since it was confirmed; no credential was read".to_string(),
            ));
        }
        Ok(now.program_sha256)
    }
}

fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && name.len() <= 128
}

impl AcpLaunch {
    /// Refuses a descriptor that could not be run as written.
    pub(crate) fn validate(&self) -> Result<(), AcpError> {
        let bad = |m: &str| Err(AcpError::Launch(m.to_string()));
        if self.program.is_empty() || self.program.contains('\0') {
            return bad("the program is empty or has a NUL byte");
        }
        if self.program.len() > MAX_FIELD_BYTES
            || self.args.len() > MAX_ENTRIES
            || self.literal_env.len() > MAX_ENTRIES
            || self.daemon_env.len() > MAX_ENTRIES
            || self.secrets.len() > MAX_ENTRIES
        {
            return bad("the launch descriptor is too large");
        }
        if self
            .args
            .iter()
            .any(|a| a.contains('\0') || a.len() > MAX_FIELD_BYTES)
        {
            return bad("an argument is too long or has a NUL byte");
        }
        let names = self
            .literal_env
            .iter()
            .map(|(n, _)| n.as_str())
            .chain(self.daemon_env.iter().map(String::as_str))
            .chain(self.secrets.iter().map(|s| s.name.as_str()));
        let mut seen = std::collections::HashSet::new();
        for name in names {
            if !valid_env_name(name) {
                return bad("an environment name is not valid");
            }
            if crate::local_agent::process::BASE_ENV.contains(&name) || !seen.insert(name) {
                return bad("an environment name is repeated or is one of the base variables");
            }
        }
        if self
            .literal_env
            .iter()
            .any(|(_, v)| v.contains('\0') || v.len() > MAX_FIELD_BYTES)
        {
            return bad("an environment value is too long or has a NUL byte");
        }
        for (what, dir) in [
            ("working directory", &self.working_dir),
            ("home", &self.home),
        ] {
            if let Some(dir) = dir {
                if !dir.is_absolute() || !dir.is_dir() {
                    return Err(AcpError::Launch(format!(
                        "the {what} `{}` is not an absolute path to a directory",
                        dir.display()
                    )));
                }
            }
        }
        Ok(())
    }

    /// Whether the launch is given anything of the daemon's beyond the base
    /// variables: a credential or a daemon variable.
    fn takes_from_the_daemon(&self) -> bool {
        !self.secrets.is_empty() || !self.daemon_env.is_empty()
    }

    /// The program content the person confirmed, when the launch is given a
    /// credential or a daemon variable, or carries a confirmation (`None`
    /// otherwise). Refused, before any credential is read, when nobody
    /// confirmed this program at the screen; when the confirmation was for
    /// another program or other arguments; when the launch sets environment
    /// entries of its own (one such as `NODE_OPTIONS` or `BASH_ENV` would run
    /// other code in the confirmed program), or passes daemon variables next
    /// to credentials; when the confirmation did not show a credential the
    /// launch asks for; or when the gate, run again now, no longer admits the
    /// tool as it was confirmed.
    pub(crate) async fn confirmed_pin(&self) -> Result<Option<String>, AcpError> {
        if !self.takes_from_the_daemon() && self.approval.is_none() {
            return Ok(None);
        }
        let refused = |why: String| {
            Err(AcpError::NotApproved(format!(
                "{why}; no credential was read"
            )))
        };
        let Some(approval) = &self.approval else {
            let what = if self.secrets.is_empty() {
                "daemon variables"
            } else {
                "credentials"
            };
            return refused(format!(
                "the agent's launch asks for {what}, and nobody has confirmed this program at \
                 the screen: approve it as a tool with `nodespace tool approve` first"
            ));
        };
        if approval.program != self.program {
            return refused(format!(
                "the agent's launch runs `{}`, but the program confirmed at the screen is `{}`",
                self.program, approval.program
            ));
        }
        if approval.args != self.args {
            return refused(
                "the agent's launch runs the confirmed program with other arguments than the \
                 ones confirmed at the screen"
                    .to_string(),
            );
        }
        if let Some((name, _)) = self.literal_env.first() {
            return refused(format!(
                "the agent's launch sets the environment entry `{name}` of its own, which was \
                 not confirmed at the screen"
            ));
        }
        if !self.secrets.is_empty() {
            if let Some(name) = self.daemon_env.first() {
                return refused(format!(
                    "the agent's launch passes the daemon variable `{name}` next to its \
                     credentials, which was not confirmed at the screen"
                ));
            }
        }
        if let Some(extra) = self.secrets.iter().find(|s| !approval.secrets.contains(s)) {
            return refused(format!(
                "the agent's launch asks for the credential `{}` for `{}`, which was not \
                 confirmed at the screen with the program",
                extra.secret, extra.name
            ));
        }
        approval.recheck().await.map(Some)
    }
}
