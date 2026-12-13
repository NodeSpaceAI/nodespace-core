//! A session's write journal, as the daemon reads it.
//!
//! The CLI appends one line to `<state dir>/journals/<session>.jsonl` for each
//! node a command of the session wrote: the node's id, the database it is in
//! and the node's version after the write (`nodespace_cli::journal`). When a
//! terminal chat's session ends, the daemon reads the file of the conversation
//! id the harness's plugin reported and records what the session produced.
//!
//! The file holds ids and versions, never content. A line the reader cannot
//! parse is skipped, so one torn line loses one write and not the list.

use std::path::{Path, PathBuf};

use serde::Deserialize;

/// The extension of a journal file.
pub const EXTENSION: &str = "jsonl";

/// A session id is a file name: only the characters an id is made of.
pub fn is_session_id(session: &str) -> bool {
    !session.is_empty()
        && session.len() <= 128
        && session
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The directory the journals are kept in, beside the daemon's other state.
pub fn journals_dir() -> Option<PathBuf> {
    crate::nodespace_dir().ok().map(|dir| dir.join("journals"))
}

/// The journal of `session` in `dir`, `None` when `session` cannot name a file.
pub fn journal_path(dir: &Path, session: &str) -> Option<PathBuf> {
    is_session_id(session).then(|| dir.join(format!("{session}.{EXTENSION}")))
}

/// A node the session wrote, and whether it created it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionWrite {
    pub node_id: String,
    /// The session wrote the node's first version, so it created the node.
    /// Otherwise it changed a node that already existed.
    pub created: bool,
}

#[derive(Deserialize)]
struct Entry {
    node_id: String,
    database: String,
    version: i64,
}

/// The nodes of `database` the journal at `path` says the session wrote, in the
/// order it first wrote them, once each. A node is created when any of its
/// entries is version 1, and changed otherwise.
///
/// A journal that does not exist is an empty list (a session that wrote nothing
/// has none); one that cannot be read is an error.
pub fn read_writes(path: &Path, database: &str) -> std::io::Result<Vec<SessionWrite>> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut writes: Vec<SessionWrite> = Vec::new();
    for entry in content
        .lines()
        .filter_map(|line| serde_json::from_str::<Entry>(line).ok())
        .filter(|entry| entry.database == database)
    {
        let created = entry.version == 1;
        match writes
            .iter_mut()
            .find(|write| write.node_id == entry.node_id)
        {
            Some(write) => write.created |= created,
            None => writes.push(SessionWrite {
                node_id: entry.node_id,
                created,
            }),
        }
    }
    Ok(writes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn journal(lines: &[&str]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = journal_path(dir.path(), "s-1").unwrap();
        std::fs::write(&path, lines.join("\n")).unwrap();
        (dir, path)
    }

    fn write(node_id: &str, created: bool) -> SessionWrite {
        SessionWrite {
            node_id: node_id.to_string(),
            created,
        }
    }

    #[test]
    fn a_node_written_several_times_is_listed_once() {
        let (_dir, path) = journal(&[
            r#"{"node_id":"a","database":"db","version":1}"#,
            r#"{"node_id":"b","database":"db","version":7}"#,
            r#"{"node_id":"a","database":"db","version":2}"#,
            r#"{"node_id":"b","database":"db","version":8}"#,
        ]);

        assert_eq!(
            read_writes(&path, "db").unwrap(),
            [write("a", true), write("b", false)]
        );
    }

    #[test]
    fn a_node_is_created_when_any_entry_is_its_first_version() {
        let (_dir, path) = journal(&[
            r#"{"node_id":"a","database":"db","version":3}"#,
            r#"{"node_id":"a","database":"db","version":1}"#,
        ]);

        assert_eq!(read_writes(&path, "db").unwrap(), [write("a", true)]);
    }

    #[test]
    fn another_databases_writes_and_torn_lines_are_left_out() {
        let (_dir, path) = journal(&[
            r#"{"node_id":"a","database":"other","version":1}"#,
            r#"not json"#,
            r#"{"node_id":"b","database":"db","version":2}"#,
            r#"{"node_id":"c","database":"db""#,
        ]);

        assert_eq!(read_writes(&path, "db").unwrap(), [write("b", false)]);
    }

    #[test]
    fn a_session_that_wrote_nothing_has_no_journal_and_an_empty_list() {
        let dir = tempfile::tempdir().unwrap();

        let path = journal_path(dir.path(), "s-1").unwrap();

        assert_eq!(read_writes(&path, "db").unwrap(), []);
    }

    #[test]
    fn a_journal_that_cannot_be_read_is_an_error() {
        let dir = tempfile::tempdir().unwrap();

        // A directory where the file would be.
        assert!(read_writes(dir.path(), "db").is_err());
    }

    #[test]
    fn a_session_id_cannot_name_a_path() {
        for id in ["", "../x", "a/b", "a.b", &"x".repeat(129)] {
            assert_eq!(journal_path(Path::new("/j"), id), None, "{id}");
        }
        assert!(journal_path(Path::new("/j"), "0a1b-2c_3d").is_some());
    }
}
