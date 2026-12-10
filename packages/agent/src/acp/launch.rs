//! What it takes to start an ACP agent: a descriptor with no shell syntax in it.

use nodespace_types::{EnvSecret, ToolCliFields, ToolMcpFields};

use super::wire::AcpError;
use crate::local_agent::remote_tools::{starts_a_program, RemoteTool, RemoteToolKind};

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
    pub daemon_env: Vec<String>,
    /// Environment entries whose values are credentials, read from the secret
    /// store inside the startup time limit, and only for a launch that carries
    /// an [`AcpApproval`] covering this program and every one of them: one
    /// without is refused before any credential is read.
    pub secrets: Vec<EnvSecret>,
    /// What the person confirmed at the screen for this program, with the
    /// program file's content pinned. Required when `secrets` names any.
    pub approval: Option<AcpApproval>,
}

/// The confirmation a launch that is given credentials needs: the same one a
/// remote tool has. It is taken from a remote tool the offering gate admitted
/// (`local_agent::remote_tools::assess_stored`): one the person approved at the
/// screen (`local_agent::tool_approval`), whose approval record is still in
/// effect, and which carries the SHA-256 of the program file that record
/// pinned. The launch must run exactly the program that tool runs, and may be
/// given only credentials that tool lists; the file's content is checked again
/// right before the program starts (`local_agent::process::check_program_file`),
/// so a file replaced since the confirmation (an update included) is not
/// started and gets nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpApproval {
    /// The program's full path, as the approval wrote it.
    program: String,
    /// SHA-256 of the program file, as the approval recorded it.
    program_sha256: String,
    /// The credentials the person was shown.
    secrets: Vec<EnvSecret>,
}

impl AcpApproval {
    /// The confirmation `tool` holds for the program it starts. Refused for a
    /// tool that starts no program, has no pinned content (a tool that did not
    /// come through the gate with its approval record in effect) or whose
    /// binding cannot be read.
    pub fn from_approved_tool(tool: &RemoteTool) -> Result<Self, AcpError> {
        let refused = |why: &str| {
            AcpError::NotApproved(format!(
                "the tool `{}` cannot stand for the agent: {why}",
                tool.name
            ))
        };
        let Some(program_sha256) = tool.program_sha256.clone() else {
            return Err(refused(
                "no program content is pinned by an approval in effect",
            ));
        };
        if !starts_a_program(tool.kind, tool.binding()) {
            return Err(refused("it starts no program"));
        }
        let (program, secrets) = match tool.kind {
            RemoteToolKind::Cli => ToolCliFields::from_bucket(tool.binding())
                .map(|f| (f.program, f.env))
                .map_err(|e| e.0),
            RemoteToolKind::Mcp => ToolMcpFields::from_bucket(tool.binding())
                .map(|f| (f.command, f.env))
                .map_err(|e| e.0),
            RemoteToolKind::Rest => return Err(refused("it starts no program")),
        }
        .map_err(|why| refused(&format!("its binding is not valid ({why})")))?;
        let Some(program) = program else {
            return Err(refused("its binding names no program"));
        };
        Ok(Self {
            program,
            program_sha256,
            secrets: secrets.unwrap_or_default(),
        })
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
        Ok(())
    }

    /// The program content the person confirmed, when the launch is given
    /// credentials (`None` when it is given none): refused, before any
    /// credential is read, when nobody confirmed this program at the screen,
    /// when the confirmation was for another program, or when it did not show
    /// a credential the launch asks for.
    pub(crate) fn confirmed_pin(&self) -> Result<Option<&str>, AcpError> {
        if self.secrets.is_empty() {
            return Ok(None);
        }
        let Some(approval) = &self.approval else {
            return Err(AcpError::NotApproved(
                "the agent's launch asks for credentials, and nobody has confirmed this \
                 program at the screen: approve it as a tool with `nodespace tool approve` \
                 first; no credential was read"
                    .to_string(),
            ));
        };
        if approval.program != self.program {
            return Err(AcpError::NotApproved(format!(
                "the agent's launch runs `{}`, but the program confirmed at the screen is `{}`; \
                 no credential was read",
                self.program, approval.program
            )));
        }
        if let Some(extra) = self.secrets.iter().find(|s| !approval.secrets.contains(s)) {
            return Err(AcpError::NotApproved(format!(
                "the agent's launch asks for the credential `{}` for `{}`, which was not \
                 confirmed at the screen with the program; no credential was read",
                extra.secret, extra.name
            )));
        }
        Ok(Some(&approval.program_sha256))
    }
}
