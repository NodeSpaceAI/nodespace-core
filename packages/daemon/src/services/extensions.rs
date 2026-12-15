//! What a build composing the daemon adds to it (ADR-082 §5).
//!
//! [`DaemonExtensions`] is the value [`super::build_shared_services`] takes.
//! [`DaemonExtensions::none`] adds nothing, and the daemon then behaves exactly
//! as core's own does. The hooks carry no version of their own (ADR-082 §8).

use std::sync::Arc;

use nodespace_core::behaviors::NodeBehavior;
use nodespace_core::extensions::{
    is_extension_id, CommentEditors, CurrentPerson, DataExtensions, DataExtensionsError,
    EdgeFieldDeclaration, WriteAuthor,
};

/// What a build composing the daemon adds to it. Built once and handed to
/// [`super::build_shared_services`], which checks it before it builds
/// anything; every database the daemon then opens gets the same set.
///
/// ```
/// use nodespace_daemon::DaemonExtensions;
///
/// let extensions = DaemonExtensions::none().supported_extension("fixture");
/// assert_eq!(extensions.supported_extensions(), ["fixture"]);
/// assert!(DaemonExtensions::none().supported_extensions().is_empty());
/// ```
#[derive(Clone, Debug, Default)]
pub struct DaemonExtensions {
    supported_extensions: Vec<String>,
    binary_version: String,
    reserved_client_ids: Vec<String>,
    data: DataExtensions,
}

impl DaemonExtensions {
    /// Nothing added: core's own daemon.
    pub fn none() -> Self {
        Self::default()
    }

    /// Declares `id` an extension this daemon supports, so a database whose
    /// settings node lists it in `required_extensions` opens (ADR-083 §2).
    /// Core supports none: without this a database that lists any id is
    /// refused.
    ///
    /// The id must have the form [`is_extension_id`] describes; any other id
    /// is rejected when the daemon starts (see [`DaemonExtensionsError`]).
    /// Declaring an id twice is the same as declaring it once.
    pub fn supported_extension(mut self, id: impl Into<String>) -> Self {
        let id = id.into();
        if !self.supported_extensions.contains(&id) {
            self.supported_extensions.push(id);
        }
        self
    }

    /// The extension ids this daemon supports, in the order they were
    /// declared. A database that lists any other id is refused when opened.
    pub fn supported_extensions(&self) -> &[String] {
        &self.supported_extensions
    }

    /// Sets the version of the binary that hosts the daemon, which
    /// `GetDaemonVersion` reports as `binary_version` and `nodespace
    /// diagnostics` prints beside the core library version. A build composing
    /// the daemon over core passes its own version (for example
    /// `env!("CARGO_PKG_VERSION")` evaluated in the host crate). Left unset,
    /// the response carries an empty `binary_version`, which readers show as
    /// unknown.
    pub fn binary_version(mut self, version: impl Into<String>) -> Self {
        self.binary_version = version.into();
        self
    }

    /// The hosting binary's version, empty when none was set.
    pub fn host_binary_version(&self) -> &str {
        &self.binary_version
    }

    /// Reserves `id` for the build's own in-process writers: a request to the
    /// daemon's node API that presents it as its `x-ns-client-id` is refused
    /// with `PERMISSION_DENIED`, so no client can tag its writes as theirs.
    /// A writer in the same process tags its writes with the id through
    /// `NodeService::with_client`, and a consumer such as
    /// `NodeService::set_excluded_event_origin` can then rely on every event
    /// carrying it being that writer's. Core reserves none.
    ///
    /// The id must be a value the header can carry: non-empty, printable
    /// ASCII (visible characters and interior spaces), with no leading or
    /// trailing space; any other id is rejected when the daemon starts (see
    /// [`DaemonExtensionsError`]). Reserving an id twice is the same as
    /// reserving it once.
    pub fn reserved_client_id(mut self, id: impl Into<String>) -> Self {
        let id = id.into();
        if !self.reserved_client_ids.contains(&id) {
            self.reserved_client_ids.push(id);
        }
        self
    }

    /// The client ids this daemon refuses from a request, in the order they
    /// were reserved. Empty for core's own daemon.
    pub fn reserved_client_ids(&self) -> &[String] {
        &self.reserved_client_ids
    }

    /// Adds the behaviour of an `extends` subtype of a core type (ADR-082
    /// §2.1). Every database the daemon opens registers it in its own
    /// behaviour registry, so the daemon validates the subtype on every write
    /// through its node API. See [`DataExtensions::behavior`] for what a
    /// behaviour decides and what is rejected at startup.
    pub fn behavior(mut self, behavior: Arc<dyn NodeBehavior>) -> Self {
        self.data = self.data.behavior(behavior);
        self
    }

    /// Adds fields to a core relationship (ADR-082 §2.2), stored in the
    /// extension's bucket of each edge's properties. Every database the
    /// daemon opens validates that bucket on every edge write through its
    /// node API; a bucket nobody registered is left alone. See
    /// [`DataExtensions::edge_fields`] for what is rejected at startup.
    pub fn edge_fields(mut self, declaration: EdgeFieldDeclaration) -> Self {
        self.data = self.data.edge_fields(declaration);
        self
    }

    /// Sets who the writes made to each database the daemon opens are by,
    /// so each node a write creates or updates is linked `created_by` and
    /// `modified_by` to that person. Core sets none and records no author.
    /// See [`WriteAuthor`] for when the hook is asked and what it answers.
    pub fn write_author(mut self, author: Arc<dyn WriteAuthor>) -> Self {
        self.data = self.data.write_author(author);
        self
    }

    /// Sets who the person using each database the daemon opens is: the
    /// person the `current_person` query anchor, the local agent's current
    /// user and the `GetCurrentPerson` call resolve to. Core sets none, so
    /// the current person is the local person. See [`CurrentPerson`] for when
    /// the hook is asked and what it answers.
    pub fn current_person(mut self, person: Arc<dyn CurrentPerson>) -> Self {
        self.data = self.data.current_person(person);
        self
    }

    /// Sets which comments the person using each database the daemon opens
    /// may edit and delete: the ids `GetComments` and `GetRootComments` mark
    /// as locked, on which the app offers neither. Core sets none, so every
    /// comment may be changed. See [`CommentEditors`] for when the hook is
    /// asked and what it answers.
    pub fn comment_editors(mut self, editors: Arc<dyn CommentEditors>) -> Self {
        self.data = self.data.comment_editors(editors);
        self
    }

    /// What this value adds to each database's data model: the subtype
    /// behaviours, the edge fields, the author of its writes, the current
    /// person and which comments that person may change.
    pub fn data(&self) -> &DataExtensions {
        &self.data
    }

    /// Checks everything this value adds, as the daemon does at startup.
    ///
    /// # Errors
    ///
    /// The first problem found; see [`DaemonExtensionsError`].
    pub fn check(&self) -> Result<(), DaemonExtensionsError> {
        if let Some(id) = self
            .supported_extensions
            .iter()
            .find(|id| !is_extension_id(id))
        {
            return Err(DaemonExtensionsError::InvalidExtensionId(id.clone()));
        }
        if let Some(id) = self
            .reserved_client_ids
            .iter()
            .find(|id| !is_header_client_id(id))
        {
            return Err(DaemonExtensionsError::InvalidReservedClientId(id.clone()));
        }
        self.data.check().map_err(DaemonExtensionsError::Data)
    }
}

/// Whether `id` is a value the `x-ns-client-id` header can carry, and so one
/// a request could present: non-empty, and visible ASCII or spaces, with no
/// leading or trailing space.
fn is_header_client_id(id: &str) -> bool {
    !id.is_empty()
        && id.bytes().all(|b| b == b' ' || b.is_ascii_graphic())
        && !id.starts_with(' ')
        && !id.ends_with(' ')
}

/// Why the daemon refused a [`DaemonExtensions`] at startup.
///
/// `non_exhaustive`: a new hook adds the ways it can be refused, and a build
/// that matches on these must keep compiling when one is added.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DaemonExtensionsError {
    /// A declared extension id does not have the form
    /// [`DaemonExtensions::supported_extension`] requires.
    InvalidExtensionId(String),
    /// A reserved client id is not a value the `x-ns-client-id` header can
    /// carry (see [`DaemonExtensions::reserved_client_id`]).
    InvalidReservedClientId(String),
    /// A behaviour or an edge-field declaration was refused (see
    /// [`DataExtensions::check`]).
    Data(DataExtensionsError),
}

impl std::fmt::Display for DaemonExtensionsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidExtensionId(id) => write!(
                f,
                "'{id}' is not a valid extension id: use a lowercase letter followed by \
                 lowercase letters, digits, '-' or '_'"
            ),
            Self::InvalidReservedClientId(id) => write!(
                f,
                "'{id}' cannot be reserved as a client id: use non-empty printable ASCII \
                 with no leading or trailing space"
            ),
            Self::Data(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for DaemonExtensionsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidExtensionId(_) | Self::InvalidReservedClientId(_) => None,
            Self::Data(err) => err.source(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_binary_version_is_empty_until_the_host_sets_it() {
        assert_eq!(DaemonExtensions::none().host_binary_version(), "");
        assert_eq!(
            DaemonExtensions::none()
                .binary_version("0.1.9")
                .host_binary_version(),
            "0.1.9"
        );
    }

    #[test]
    fn declaring_an_id_twice_declares_it_once() {
        assert_eq!(
            DaemonExtensions::none()
                .supported_extension("fixture")
                .supported_extension("other")
                .supported_extension("fixture")
                .supported_extensions(),
            ["fixture", "other"]
        );
    }

    #[test]
    fn check_rejects_the_first_invalid_supported_id() {
        assert_eq!(DaemonExtensions::none().check(), Ok(()));
        assert_eq!(
            DaemonExtensions::none()
                .supported_extension("fixture")
                .supported_extension("fixture")
                .check(),
            Ok(())
        );
        assert_eq!(
            DaemonExtensions::none()
                .supported_extension("fixture")
                .supported_extension("Bad")
                .supported_extension("")
                .check(),
            Err(DaemonExtensionsError::InvalidExtensionId("Bad".to_string()))
        );
    }

    #[test]
    fn reserving_a_client_id_twice_reserves_it_once() {
        assert!(DaemonExtensions::none().reserved_client_ids().is_empty());
        assert_eq!(
            DaemonExtensions::none()
                .reserved_client_id("apply")
                .reserved_client_id("other")
                .reserved_client_id("apply")
                .reserved_client_ids(),
            ["apply", "other"]
        );
    }

    #[test]
    fn check_rejects_the_first_reserved_client_id_a_header_cannot_carry() {
        assert_eq!(
            DaemonExtensions::none()
                .reserved_client_id("apply-service")
                .reserved_client_id("a b")
                .check(),
            Ok(())
        );
        for bad in ["", " lead", "trail ", "tab\there", "caf\u{e9}"] {
            assert_eq!(
                DaemonExtensions::none()
                    .reserved_client_id("apply-service")
                    .reserved_client_id(bad)
                    .reserved_client_id("")
                    .check(),
                Err(DaemonExtensionsError::InvalidReservedClientId(
                    bad.to_string()
                )),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn check_rejects_a_refused_behaviour() {
        use nodespace_core::behaviors::{BehaviorRegistrationError, CustomNodeBehavior};

        assert_eq!(
            DaemonExtensions::none()
                .behavior(Arc::new(CustomNodeBehavior::new("team")))
                .check(),
            Ok(())
        );
        assert_eq!(
            DaemonExtensions::none()
                .behavior(Arc::new(CustomNodeBehavior::new("collection")))
                .check(),
            Err(DaemonExtensionsError::Data(DataExtensionsError::Behavior(
                BehaviorRegistrationError::CoreType("collection".to_string())
            )))
        );
    }
}
