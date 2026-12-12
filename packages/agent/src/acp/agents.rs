//! The agents a session can be opened with: one launch descriptor each, and
//! the private home the agent runs in.
//!
//! A descriptor is data only (program, arguments, environment, the login
//! files the availability check looks for, and where the agent takes a
//! system prompt append), so a further agent is another entry in
//! [`acp_agents`] and no new code.
//!
//! The agent never runs in the person's home. It is given a home of its own,
//! made for the session, holding links to the login files its descriptor
//! names and nothing else, so it does not load the person's plugins, hooks
//! or settings for that agent. The links are removed when the session ends.
//! NodeSpace never opens a login file: the check is whether the path exists.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use super::launch::AcpLaunch;
use super::wire::AcpError;

/// How an ACP agent is started and what it needs from the person's home.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpAgentDescriptor {
    /// The agent's id, as the chat's `agent` field stores it.
    pub id: String,
    pub name: String,
    /// The program's name, resolved on the agent search path to an absolute
    /// path when the session starts; that path is what runs.
    pub binary: String,
    /// Fixed arguments.
    pub args: Vec<String>,
    /// Fixed environment entries.
    pub env: Vec<(String, String)>,
    /// Files, relative to the person's home, the agent's login lives in:
    /// each is linked into the session's home, and the agent is logged in
    /// when every one exists. Never a folder of the agent's own state, so
    /// the agent cannot write its sessions, history or settings into the
    /// person's. Empty for an agent whose login is not kept in a file: its
    /// login is reported as not found.
    pub login: Vec<String>,
    /// The command that logs the agent in, run in a terminal by the person.
    pub login_command: String,
    /// Where under `_meta` the agent takes a system prompt append, or `None`
    /// when it takes none.
    pub system_prompt_meta: Option<Vec<String>>,
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

/// The agents that speak ACP in the vendor's own program.
pub fn acp_agents() -> Vec<AcpAgentDescriptor> {
    vec![
        AcpAgentDescriptor {
            id: "antigravity".into(),
            name: "Antigravity".into(),
            binary: "agy".into(),
            args: strings(&["acp"]),
            env: Vec::new(),
            // Antigravity keeps no login in a file: none of the files in its
            // folders is a login, and its state folder (conversations,
            // history, settings) is never linked. With no login file the
            // availability check reports no login.
            login: Vec::new(),
            login_command: "agy".into(),
            system_prompt_meta: Some(strings(&["antigravity", "systemPrompt", "append"])),
        },
        AcpAgentDescriptor {
            id: "opencode".into(),
            name: "OpenCode".into(),
            binary: "opencode".into(),
            args: strings(&["acp"]),
            env: Vec::new(),
            login: strings(&[".local/share/opencode/auth.json"]),
            login_command: "opencode auth login".into(),
            system_prompt_meta: None,
        },
    ]
}

/// The descriptor for the agent `id`.
pub fn acp_agent(id: &str) -> Option<AcpAgentDescriptor> {
    acp_agents().into_iter().find(|agent| agent.id == id)
}

/// Whether an agent can be started on this machine. Records only whether a
/// login was found, never what it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpAvailability {
    /// The program's absolute path, when it is found.
    pub program: Option<PathBuf>,
    pub login_found: bool,
}

impl AcpAgentDescriptor {
    /// The availability check: the program on `search_path`, and each login
    /// path under `home` (only whether it exists; nothing is read).
    pub fn availability(&self, search_path: &OsString, home: &Path) -> AcpAvailability {
        let program = crate::pty::detection::resolve_binary(&self.binary, search_path)
            .and_then(|path| path.canonicalize().ok());
        let login_found = !self.login.is_empty()
            && self
                .login
                .iter()
                .all(|relative| std::fs::symlink_metadata(home.join(relative)).is_ok());
        AcpAvailability {
            program,
            login_found,
        }
    }

    /// Why the agent cannot start, in words for the person; `None` when it can.
    pub fn not_ready(&self, availability: &AcpAvailability) -> Option<String> {
        if availability.program.is_none() {
            return Some(format!(
                "{} is not installed: `{}` was not found on the search path",
                self.name, self.binary
            ));
        }
        if self.login.is_empty() {
            return Some(format!(
                "{}'s login is not kept in a file NodeSpace can give the session, so it cannot be started here",
                self.name
            ));
        }
        if !availability.login_found {
            return Some(format!(
                "{} is not logged in: run `{}` in a terminal first",
                self.name, self.login_command
            ));
        }
        None
    }

    /// The launch for `program` (from [`Self::availability`]) in
    /// `working_dir`, with `home` as the agent's home.
    pub fn launch(&self, program: &Path, working_dir: PathBuf, home: &AgentHome) -> AcpLaunch {
        AcpLaunch {
            program: program.to_string_lossy().into_owned(),
            args: self.args.clone(),
            literal_env: self.env.clone(),
            working_dir: Some(working_dir),
            home: Some(home.path().to_path_buf()),
            ..AcpLaunch::default()
        }
    }
}

/// A chat's home for its agent: a private directory kept from one session of
/// the chat to the next, so the agent finds there the sessions it stored and
/// can reopen them. It holds links to the agent's login files only while a
/// session runs: [`AgentHome::release`], or dropping it, removes them and
/// keeps the directory.
#[derive(Debug)]
pub struct AgentHome {
    path: PathBuf,
    links: Vec<PathBuf>,
}

impl AgentHome {
    /// Makes `<root>/<key>` (owner-only) unless it is there already, and
    /// links each of `login` (relative to `person_home`) into it at the same
    /// relative path. Whatever stands at a login path already (a link a
    /// session left when its daemon stopped) is removed first; a login file
    /// that does not exist is not linked.
    pub fn prepare(
        root: &Path,
        key: &str,
        person_home: &Path,
        login: &[String],
    ) -> Result<Self, AcpError> {
        let fail = |what: &str, e: std::io::Error| {
            AcpError::Launch(format!(
                "the agent's home could not be {what}: {}",
                e.kind()
            ))
        };
        if key.is_empty() || key.contains(['/', '\\']) || key.starts_with('.') {
            return Err(AcpError::Launch("the agent's home key is not valid".into()));
        }
        std::fs::create_dir_all(root).map_err(|e| fail("made", e))?;
        let path = root.join(key);
        match private_dir(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let is_dir = std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir());
                if !is_dir {
                    return Err(fail("made", e));
                }
            }
            Err(e) => return Err(fail("made", e)),
        }
        let mut home = Self {
            path,
            links: Vec::new(),
        };
        for relative in login {
            let relative = plain_relative(relative)?;
            let link = home.path.join(relative);
            remove_login_path(&link).map_err(|e| fail("cleared of an old login link", e))?;
            let target = person_home.join(relative);
            if std::fs::symlink_metadata(&target).is_err() {
                continue;
            }
            if let Some(parent) = link.parent() {
                std::fs::create_dir_all(parent).map_err(|e| fail("made", e))?;
            }
            symlink(&target, &link).map_err(|e| fail("linked to its login", e))?;
            home.links.push(link);
        }
        Ok(home)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Removes the login links (never what they point to), and keeps the
    /// directory with what the agent stored in it.
    pub fn release(mut self) {
        self.clean();
    }

    /// Removes the login links, or a file an agent wrote in place of one.
    fn clean(&mut self) {
        for link in self.links.drain(..) {
            if let Err(e) = remove_login_path(&link) {
                tracing::warn!(link = %link.display(), error = %e.kind(), "a login link of an agent's home could not be removed");
            }
        }
    }

    /// Removes the login paths from every home under `root`: a session whose
    /// daemon stopped left its links there. Run before any session starts.
    pub fn remove_leftover_logins(root: &Path, login: &[String]) {
        let Ok(entries) = std::fs::read_dir(root) else {
            return;
        };
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            for relative in login {
                let Ok(relative) = plain_relative(relative) else {
                    continue;
                };
                let path = entry.path().join(relative);
                if let Err(e) = remove_login_path(&path) {
                    tracing::warn!(path = %path.display(), error = %e.kind(), "a leftover login link could not be removed");
                }
            }
        }
    }
}

/// `relative` when it stays under the directory it is joined to.
fn plain_relative(relative: &str) -> Result<&Path, AcpError> {
    let path = Path::new(relative);
    if path.is_absolute()
        || path
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return Err(AcpError::Launch(format!(
            "the login path `{relative}` is not a plain path under the home"
        )));
    }
    Ok(path)
}

/// Removes what stands at a login path without following it: the link, or a
/// file or directory the agent put in its place.
fn remove_login_path(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
    }
}

impl Drop for AgentHome {
    fn drop(&mut self) {
        self.clean();
    }
}

#[cfg(unix)]
fn private_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().mode(0o700).create(path)
}

#[cfg(not(unix))]
fn private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir(path)
}

#[cfg(unix)]
fn symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    if target.is_dir() {
        std::os::windows::fs::symlink_dir(target, link)
    } else {
        std::os::windows::fs::symlink_file(target, link)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn person_home() -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".local/share/opencode")).unwrap();
        std::fs::write(home.path().join(".local/share/opencode/auth.json"), "{}").unwrap();
        std::fs::create_dir_all(home.path().join(".config/opencode/plugins")).unwrap();
        home
    }

    #[test]
    fn a_home_holds_only_the_login_links_and_keeps_the_agents_files_when_released() {
        let person = person_home();
        let root = tempfile::tempdir().unwrap();
        let agent = acp_agent("opencode").unwrap();
        let home = AgentHome::prepare(root.path(), "s1", person.path(), &agent.login).unwrap();
        let link = home.path().join(".local/share/opencode/auth.json");
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(
            !home.path().join(".config").exists(),
            "the person's settings stay out"
        );
        let path = home.path().to_path_buf();
        std::fs::write(path.join(".local/share/opencode/session.json"), "{}").unwrap();
        home.release();
        assert!(
            std::fs::symlink_metadata(&link).is_err(),
            "the link is gone"
        );
        assert!(
            path.join(".local/share/opencode/session.json").exists(),
            "what the agent stored is kept for the next session"
        );
        let again = AgentHome::prepare(root.path(), "s1", person.path(), &agent.login).unwrap();
        assert_eq!(again.path(), path);
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        drop(again);
        assert!(
            std::fs::symlink_metadata(&link).is_err(),
            "dropping releases it too"
        );
        assert!(
            person
                .path()
                .join(".local/share/opencode/auth.json")
                .exists(),
            "the login itself is untouched"
        );
    }

    #[test]
    fn a_missing_login_is_not_linked() {
        let person = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let home = AgentHome::prepare(
            root.path(),
            "s2",
            person.path(),
            &[".fake/login.json".to_string()],
        )
        .unwrap();
        assert!(!home.path().join(".fake").exists());
    }

    #[test]
    fn a_login_file_written_in_place_of_its_link_is_removed() {
        let person = person_home();
        let root = tempfile::tempdir().unwrap();
        let agent = acp_agent("opencode").unwrap();
        let home = AgentHome::prepare(root.path(), "s4", person.path(), &agent.login).unwrap();
        let link = home.path().join(".local/share/opencode/auth.json");
        // An agent that refreshes its token by writing a new file and
        // renaming it over the old one replaces the link with a copy.
        std::fs::remove_file(&link).unwrap();
        std::fs::write(&link, "copy").unwrap();
        home.release();
        assert!(std::fs::symlink_metadata(&link).is_err());
        assert_eq!(
            std::fs::read_to_string(person.path().join(".local/share/opencode/auth.json")).unwrap(),
            "{}"
        );
    }

    #[test]
    fn leftover_login_links_are_removed_and_the_homes_kept() {
        let person = person_home();
        let root = tempfile::tempdir().unwrap();
        let agent = acp_agent("opencode").unwrap();
        let home = AgentHome::prepare(root.path(), "s5", person.path(), &agent.login).unwrap();
        let path = home.path().to_path_buf();
        // The daemon stopped with the session running: nothing released it.
        std::mem::forget(home);
        let link = path.join(".local/share/opencode/auth.json");
        assert!(std::fs::symlink_metadata(&link).is_ok());
        AgentHome::remove_leftover_logins(root.path(), &agent.login);
        assert!(std::fs::symlink_metadata(&link).is_err());
        assert!(path.exists());
        assert!(person
            .path()
            .join(".local/share/opencode/auth.json")
            .exists());
    }

    #[test]
    fn a_login_path_that_leaves_the_home_is_refused() {
        let person = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        for bad in ["../x", "/etc/passwd", "a/../../b"] {
            assert!(
                AgentHome::prepare(root.path(), "s3", person.path(), &[bad.to_string()]).is_err(),
                "{bad}"
            );
            let _ = std::fs::remove_dir_all(root.path().join("s3"));
        }
    }

    #[test]
    fn availability_says_whether_a_login_exists_without_reading_it() {
        let person = person_home();
        let agent = acp_agent("opencode").unwrap();
        let path = std::env::var_os("PATH").unwrap_or_default();
        let found = agent.availability(&path, person.path());
        assert!(found.login_found);
        let empty = tempfile::tempdir().unwrap();
        let missing = agent.availability(&path, empty.path());
        assert!(!missing.login_found);
        let not_ready = agent
            .not_ready(&AcpAvailability {
                program: Some("/bin/opencode".into()),
                login_found: false,
            })
            .unwrap();
        assert!(not_ready.contains("not logged in"), "{not_ready}");
        assert!(not_ready.contains("opencode auth login"), "{not_ready}");
    }

    #[test]
    fn the_two_native_agents_are_descriptors_with_fixed_arguments() {
        let ids: Vec<String> = acp_agents().into_iter().map(|a| a.id).collect();
        assert_eq!(ids, ["antigravity", "opencode"]);
        for agent in acp_agents() {
            assert_eq!(agent.args, ["acp"]);
        }
        assert_eq!(
            acp_agent("opencode").unwrap().login,
            [".local/share/opencode/auth.json"]
        );
        let antigravity = acp_agent("antigravity").unwrap();
        assert!(antigravity.login.is_empty(), "no state folder is linked");
        let home = tempfile::tempdir().unwrap();
        let availability = antigravity.availability(&OsString::new(), home.path());
        assert!(!availability.login_found);
        let why = antigravity
            .not_ready(&AcpAvailability {
                program: Some("/bin/agy".into()),
                login_found: false,
            })
            .unwrap();
        assert!(why.contains("not kept in a file"), "{why}");
    }
}
