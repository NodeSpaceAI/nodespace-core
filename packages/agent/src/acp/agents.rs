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
//!
//! An agent whose login is kept in the macOS login keychain finds it through
//! the keychain search list, which `/usr/bin/security` reads from the home's
//! `Library/Preferences/com.apple.security.plist`. Its home gets that
//! preference, naming the person's login keychain by its absolute path, and
//! nothing else of the person's: no keychain file and no state folder is
//! linked, and NodeSpace reads no keychain item; the agent reads its own
//! ([A keychain login is reached through the home's search list](nodespace://6afc1f03-f305-431b-88ef-40ba3e71b3c4)).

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
    /// person's.
    pub login: Vec<String>,
    /// Whether the agent's login is kept in the person's macOS login
    /// keychain. The session's home then names that keychain in its search
    /// list, and the agent is taken as logged in when the keychain exists;
    /// whether it holds the agent's item is known only when a session
    /// starts, from the agent's answer.
    pub keychain_login: bool,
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
            // Antigravity keeps its login in the keychain, through
            // `/usr/bin/security`; none of the files in its folders is a
            // login, and its state folder (conversations, history,
            // settings) is never linked.
            login: Vec::new(),
            keychain_login: true,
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
            keychain_login: false,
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
    /// path under `home`, and the login keychain when the login is kept
    /// there (only whether each exists; nothing is read).
    pub fn availability(&self, search_path: &OsString, home: &Path) -> AcpAvailability {
        let program = crate::pty::detection::resolve_binary(&self.binary, search_path)
            .and_then(|path| path.canonicalize().ok());
        let keychain_found =
            !self.keychain_login || login_keychain(home).is_some_and(|keychain| keychain.exists());
        let login_found = (self.keychain_login || !self.login.is_empty())
            && keychain_found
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
        if self.keychain_login && login_keychain(Path::new("")).is_none() {
            return Some(format!(
                "{}'s login is kept in the system keychain, which NodeSpace gives a session only on macOS, so it cannot be started here",
                self.name
            ));
        }
        if self.login.is_empty() && !self.keychain_login {
            return Some(format!(
                "{}'s login is not kept anywhere NodeSpace can give the session, so it cannot be started here",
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
    /// that does not exist is not linked. With `keychain_login`, the home's
    /// keychain search list and default keychain name the person's login
    /// keychain.
    pub fn prepare(
        root: &Path,
        key: &str,
        person_home: &Path,
        login: &[String],
        keychain_login: bool,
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
        if keychain_login {
            let keychain = login_keychain(person_home).ok_or_else(|| {
                AcpError::Launch("the system keychain is given to a session only on macOS".into())
            })?;
            // Named by its real path: the system tells keychains apart by
            // path, so one reached through a link is another keychain to it.
            let keychain = keychain
                .canonicalize()
                .map_err(|e| fail("given the login keychain", e))?;
            name_login_keychain(&home.path, &keychain)?;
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

/// The person's login keychain under `person_home`, on macOS.
fn login_keychain(person_home: &Path) -> Option<PathBuf> {
    cfg!(target_os = "macos").then(|| person_home.join("Library/Keychains/login.keychain-db"))
}

/// Names `keychain` as the keychain search list and the default keychain of
/// `home`, as `/usr/bin/security` records them in the home's preferences, so
/// an agent that reads its login through `security` (and writes a refreshed
/// one to the default keychain) finds the person's. The preference holds the
/// keychain's path only; it stays with the home, since it grants nothing the
/// person's own programs do not have.
fn name_login_keychain(home: &Path, keychain: &Path) -> Result<(), AcpError> {
    let fail = |what: String| {
        AcpError::Launch(format!(
            "the agent's home could not be given the login keychain: {what}"
        ))
    };
    std::fs::create_dir_all(home.join("Library/Preferences"))
        .map_err(|e| fail(e.kind().to_string()))?;
    for setting in ["list-keychains", "default-keychain"] {
        let status = std::process::Command::new("/usr/bin/security")
            .args([setting, "-d", "user", "-s"])
            .arg(keychain)
            .env("HOME", home)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map_err(|e| fail(e.kind().to_string()))?;
        if !status.success() {
            return Err(fail(format!("`security {setting}` failed ({status})")));
        }
    }
    Ok(())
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
        let home =
            AgentHome::prepare(root.path(), "s1", person.path(), &agent.login, false).unwrap();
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
        let again =
            AgentHome::prepare(root.path(), "s1", person.path(), &agent.login, false).unwrap();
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
            false,
        )
        .unwrap();
        assert!(!home.path().join(".fake").exists());
    }

    #[test]
    fn a_login_file_written_in_place_of_its_link_is_removed() {
        let person = person_home();
        let root = tempfile::tempdir().unwrap();
        let agent = acp_agent("opencode").unwrap();
        let home =
            AgentHome::prepare(root.path(), "s4", person.path(), &agent.login, false).unwrap();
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
        let home =
            AgentHome::prepare(root.path(), "s5", person.path(), &agent.login, false).unwrap();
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
                AgentHome::prepare(root.path(), "s3", person.path(), &[bad.to_string()], false)
                    .is_err(),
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
        assert!(antigravity.keychain_login);
        assert!(!acp_agent("opencode").unwrap().keychain_login);
    }

    /// A person's home with a login keychain file (never opened).
    fn person_home_with_keychain() -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("Library/Keychains")).unwrap();
        std::fs::write(home.path().join("Library/Keychains/login.keychain-db"), "").unwrap();
        std::fs::create_dir_all(home.path().join(".gemini/antigravity-cli")).unwrap();
        home
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_keychain_login_is_found_when_the_login_keychain_exists() {
        let antigravity = acp_agent("antigravity").unwrap();
        let path = OsString::new();
        let person = person_home_with_keychain();
        assert!(antigravity.availability(&path, person.path()).login_found);
        let empty = tempfile::tempdir().unwrap();
        assert!(!antigravity.availability(&path, empty.path()).login_found);
        let ready = AcpAvailability {
            program: Some("/bin/agy".into()),
            login_found: true,
        };
        assert_eq!(antigravity.not_ready(&ready), None);
        let why = antigravity
            .not_ready(&AcpAvailability {
                login_found: false,
                ..ready
            })
            .unwrap();
        assert!(why.contains("run `agy`"), "{why}");
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn a_keychain_login_is_refused_off_macos() {
        let antigravity = acp_agent("antigravity").unwrap();
        let person = person_home_with_keychain();
        assert!(
            !antigravity
                .availability(&OsString::new(), person.path())
                .login_found
        );
        let why = antigravity
            .not_ready(&AcpAvailability {
                program: Some("/bin/agy".into()),
                login_found: true,
            })
            .unwrap();
        assert!(why.contains("only on macOS"), "{why}");
    }

    /// The keychains `security` finds for a process whose home is `home`.
    #[cfg(target_os = "macos")]
    fn keychains_seen_from(home: &Path, setting: &str) -> String {
        let out = std::process::Command::new("/usr/bin/security")
            .args([setting, "-d", "user"])
            .env("HOME", home)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_keychain_home_names_the_persons_login_keychain_and_links_nothing() {
        let person = person_home_with_keychain();
        let root = tempfile::tempdir().unwrap();
        let antigravity = acp_agent("antigravity").unwrap();
        let home = AgentHome::prepare(
            root.path(),
            "k1",
            person.path(),
            &antigravity.login,
            antigravity.keychain_login,
        )
        .unwrap();
        let keychain = person
            .path()
            .join("Library/Keychains/login.keychain-db")
            .canonicalize()
            .unwrap();
        let keychain = keychain.to_string_lossy();
        for setting in ["list-keychains", "default-keychain"] {
            let seen = keychains_seen_from(home.path(), setting);
            assert!(seen.contains(keychain.as_ref()), "{setting}: {seen}");
        }
        let mut entries: Vec<String> = walk(home.path());
        entries.sort();
        assert_eq!(
            entries,
            [
                "Library",
                "Library/Preferences",
                "Library/Preferences/com.apple.security.plist"
            ],
            "only the search-list preference: no keychain file, no state folder"
        );
        let path = home.path().to_path_buf();
        home.release();
        // Preparing it again for the next session keeps it naming the same
        // keychain.
        let again = AgentHome::prepare(root.path(), "k1", person.path(), &[], true).unwrap();
        assert_eq!(again.path(), path);
        assert!(keychains_seen_from(again.path(), "list-keychains").contains(keychain.as_ref()));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_login_keychain_reached_through_a_link_is_named_by_its_real_path() {
        let real = person_home_with_keychain();
        let person = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(person.path().join("Library/Keychains")).unwrap();
        symlink(
            &real.path().join("Library/Keychains/login.keychain-db"),
            &person.path().join("Library/Keychains/login.keychain-db"),
        )
        .unwrap();
        let root = tempfile::tempdir().unwrap();
        let home = AgentHome::prepare(root.path(), "k2", person.path(), &[], true).unwrap();
        let real_path = real
            .path()
            .join("Library/Keychains/login.keychain-db")
            .canonicalize()
            .unwrap();
        let seen = keychains_seen_from(home.path(), "list-keychains");
        assert!(
            seen.contains(real_path.to_string_lossy().as_ref()),
            "{seen}"
        );
        assert!(
            !seen.contains(person.path().to_string_lossy().as_ref()),
            "{seen}"
        );
    }

    #[cfg(target_os = "macos")]
    fn walk(dir: &Path) -> Vec<String> {
        let mut found = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(next) = stack.pop() {
            for entry in std::fs::read_dir(&next).unwrap().flatten() {
                let path = entry.path();
                found.push(
                    path.strip_prefix(dir)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                );
                if entry.file_type().unwrap().is_dir() {
                    stack.push(path);
                }
            }
        }
        found
    }
}
