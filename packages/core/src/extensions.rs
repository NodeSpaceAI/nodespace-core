//! What another build adds to core's data (ADR-082 §2, ADR-083 §2).
//!
//! An extension is named by an id: the entry a database lists in its settings
//! node's `required_extensions`, and the bucket its fields take in a core
//! relationship's edge properties.
//!
//! [`DataExtensions`] is what another build adds to a database's node
//! service: a [`NodeBehavior`] for each `extends` subtype of a core type it
//! defines (ADR-082 §2.1), and fields on core relationships (ADR-082 §2.2,
//! [`EdgeFieldDeclaration`]), the author of the writes made to a database
//! ([`WriteAuthor`]), who the current person is ([`CurrentPerson`]) and
//! which comments that person may change ([`CommentEditors`]).
//! [`crate::NodeService::new_with_extensions`] builds a database's node
//! service with it; [`crate::NodeService::new`] adds nothing.
//!
//! An app that embeds core can also switch a shipped Play that ships
//! switched off, such as the issue assignment Play, on once with
//! [`crate::playbook::seeded::switch_seeded_play_on_once`]. It is an ordinary
//! edit of the seeded Play, so a Play the user edited or switched off is left
//! as it is, and the Play stays as the user leaves it across restarts and
//! shipped-change refreshes.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use thiserror::Error;

use crate::behaviors::{BehaviorRegistrationError, NodeBehavior, NodeBehaviorRegistry};

mod edge_fields;
#[cfg(test)]
mod fixture_tests;

pub(crate) use edge_fields::EdgeFieldRegistry;
pub use edge_fields::{EdgeFieldDeclaration, EDGE_FIELD_RELATIONSHIPS};

/// Whether `id` has the form of an extension id: a lowercase ASCII letter,
/// then lowercase ASCII letters, digits, `-` or `_`.
///
/// ```
/// use nodespace_core::extensions::is_extension_id;
///
/// assert!(is_extension_id("fixture"));
/// assert!(!is_extension_id("Fixture"));
/// ```
pub fn is_extension_id(id: &str) -> bool {
    let mut chars = id.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// Who the writes made to a database are by: the hook behind the `created_by`
/// and `modified_by` links.
///
/// Core asks it once for each transaction that creates or updates a node, in
/// that transaction, and links each node it creates to the person returned
/// with `created_by` and `modified_by`, and each node it updates with
/// `modified_by`. An update is any write that changes the node's version, so
/// a move or a reorder moves `modified_by` too. A write made with
/// `WriteContext::skip_author_links` is not asked about. With no hook, or
/// when the hook returns `None`, nothing is recorded: core on its own
/// records no authorship.
///
/// The answer is the id of a person node in that database. An id that names
/// no person node there records nothing, so a person who is deleted leaves
/// later writes unattributed rather than failing them. The hook runs while the
/// database's write lock is held, so it answers from memory: it must not
/// read or write the database.
///
/// ```
/// use std::path::Path;
/// use std::sync::Arc;
/// use nodespace_core::extensions::{DataExtensions, WriteAuthor};
///
/// struct SignedIn(String);
///
/// impl WriteAuthor for SignedIn {
///     fn author(&self, _database: &Path) -> Option<String> {
///         Some(self.0.clone())
///     }
/// }
///
/// let data = DataExtensions::none().write_author(Arc::new(SignedIn("person-id".into())));
/// assert!(data.check().is_ok());
/// ```
pub trait WriteAuthor: Send + Sync {
    /// The person node the writes made to the database at `database` are by,
    /// or `None` to record no author for them. `database` is the file's path
    /// as the database was opened, not canonicalized.
    fn author(&self, database: &Path) -> Option<String>;
}

/// Who the person using a database is: the hook behind
/// [`crate::NodeService::current_person`].
///
/// Everything in core that asks who the user is asks through it: the
/// `current_person` anchor of a relationship filter, the "me" of entity
/// resolution, the current user named to the local agent and the current
/// person an agent on the command line reads. With no hook, or when the hook
/// returns `None` or an id that names no person node in that database, the
/// current person is the local person, the owner of the database
/// ([`crate::NodeService::get_local_person`]).
///
/// The answer is the id of a person node in that database. The hook is asked
/// each time one of those questions is asked, so it answers from memory: it
/// must not read or write the database.
///
/// ```
/// use std::path::Path;
/// use std::sync::Arc;
/// use nodespace_core::extensions::{CurrentPerson, DataExtensions};
///
/// struct SignedIn(String);
///
/// impl CurrentPerson for SignedIn {
///     fn current_person(&self, _database: &Path) -> Option<String> {
///         Some(self.0.clone())
///     }
/// }
///
/// let data = DataExtensions::none().current_person(Arc::new(SignedIn("person-id".into())));
/// assert!(data.check().is_ok());
/// ```
pub trait CurrentPerson: Send + Sync {
    /// The person node of the person using the database at `database`, or
    /// `None` for the local person. `database` is the file's path as the
    /// database was opened, not canonicalized.
    fn current_person(&self, database: &Path) -> Option<String>;
}

/// A comment or a reply a page shows, as [`CommentEditors`] is asked about
/// it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShownComment {
    /// The comment's or the reply's id.
    pub id: String,
    /// The person its `created_by` link names; `None` when it records none.
    pub author_id: Option<String>,
    /// The node its thread is on; for a reply, the node the comment it
    /// replies to is on.
    pub node_id: String,
    /// The comment a reply replies to; `None` for a comment on a node.
    pub reply_to: Option<String>,
}

/// Which comments the person using a database may edit and delete: the hook
/// behind [`crate::models::CommentThread::locked`], so the app offers Edit
/// and Delete only where the change would be kept.
///
/// Core asks it once each time a page's or a node's comments are read, with
/// every comment and reply read, and marks each id it returns as locked.
/// With no hook, nothing is locked: core on its own lets every comment be
/// changed. The hook decides who the person is and what they may do; it may
/// read the database through `service`, which it must not write. It cannot
/// fail a read: a hook that cannot decide returns no id, and a change the
/// build then refuses is refused where the build enforces its rule. Core
/// waits two seconds for the answer; a hook that takes longer, or panics,
/// locks nothing for that read.
///
/// ```
/// use std::collections::HashSet;
/// use std::sync::Arc;
/// use nodespace_core::extensions::{CommentEditors, DataExtensions, ShownComment};
/// use nodespace_core::NodeService;
///
/// /// Only the person `0` names changes a comment, and only their own.
/// struct AuthorsOnly(String);
///
/// #[async_trait::async_trait]
/// impl CommentEditors for AuthorsOnly {
///     async fn locked(&self, _service: &NodeService, comments: &[ShownComment]) -> HashSet<String> {
///         comments
///             .iter()
///             .filter(|c| c.author_id.as_deref() != Some(self.0.as_str()))
///             .map(|c| c.id.clone())
///             .collect()
///     }
/// }
///
/// let data = DataExtensions::none().comment_editors(Arc::new(AuthorsOnly("person-id".into())));
/// assert!(data.check().is_ok());
/// ```
#[async_trait::async_trait]
pub trait CommentEditors: Send + Sync {
    /// The ids, of `comments`, that the person using the database `service`
    /// opens may not edit or delete. An id not in `comments` is ignored.
    async fn locked(
        &self,
        service: &crate::NodeService,
        comments: &[ShownComment],
    ) -> HashSet<String>;
}

/// What another build adds to core's data model (ADR-082 §2): the behaviours
/// of the `extends` subtypes of core types it defines, the fields it adds to
/// core relationships, who the writes are by, who the current person is and
/// which comments that person may change.
///
/// Built once and shared by every database: each database's node service
/// registers the same behaviours in its own [`NodeBehaviorRegistry`] and
/// validates the same edge fields. [`DataExtensions::none`] adds nothing.
///
/// ```
/// use std::sync::Arc;
/// use nodespace_core::behaviors::CustomNodeBehavior;
/// use nodespace_core::extensions::DataExtensions;
///
/// let data = DataExtensions::none().behavior(Arc::new(CustomNodeBehavior::new("team")));
/// assert!(data.check().is_ok());
/// assert!(data.behavior_registry().unwrap().get("team").is_some());
///
/// // `collection` is a core type: its behaviour cannot be replaced.
/// let core = DataExtensions::none().behavior(Arc::new(CustomNodeBehavior::new("collection")));
/// assert!(core.check().is_err());
/// ```
#[derive(Clone, Default)]
pub struct DataExtensions {
    behaviors: Vec<Arc<dyn NodeBehavior>>,
    edge_fields: Vec<EdgeFieldDeclaration>,
    write_author: Option<Arc<dyn WriteAuthor>>,
    current_person: Option<Arc<dyn CurrentPerson>>,
    comment_editors: Option<Arc<dyn CommentEditors>>,
}

impl DataExtensions {
    /// Nothing added: core's own data model.
    pub fn none() -> Self {
        Self::default()
    }

    /// Adds the behaviour of an `extends` subtype of a core type (ADR-082
    /// §2.1), keyed by its `type_name()`.
    ///
    /// The behaviour adds to the rules of the types its type extends: a node
    /// is validated by every behaviour in its type's chain, base first, so a
    /// subtype can reject more and never less. The nearest behaviour in the
    /// chain also decides embedding, markdown and content rules.
    ///
    /// The type is the subtype's schema id. The build creates that schema, with
    /// `extends`, in each database it uses; without it a node of the type is
    /// refused as an unknown type.
    ///
    /// Rejected by [`Self::check`]: a behaviour for a core type, a second
    /// behaviour for one type, and a type that is not a schema id
    /// `create_schema` can store.
    pub fn behavior(mut self, behavior: Arc<dyn NodeBehavior>) -> Self {
        self.behaviors.push(behavior);
        self
    }

    /// Adds fields to a core relationship (ADR-082 §2.2), stored in the
    /// declaring extension's bucket of each edge's properties,
    /// `properties.<extension id>`. A database's node service validates that
    /// bucket on every edge write it is handed: through `create_relationship`,
    /// the transactional relationship writes and `update_relationship_properties`.
    /// Another bucket on the edge, registered by nobody, is left as it is.
    ///
    /// Rejected by [`Self::check`]: a relationship other than those in
    /// [`EDGE_FIELD_RELATIONSHIPS`], an extension id that is not one or names
    /// a key core stores on its edges (`order`), a second declaration for one
    /// relationship and id, and a declaration without fields or with a field
    /// that is unnamed, repeated, not a scalar type, an enum without values or
    /// with a value listed twice, a non-enum with values, or one that carries a
    /// default, an index or a target type.
    pub fn edge_fields(mut self, declaration: EdgeFieldDeclaration) -> Self {
        self.edge_fields.push(declaration);
        self
    }

    /// Sets who the writes made to each database are by (see
    /// [`WriteAuthor`]). Core sets none, so it records no author. A second
    /// call replaces the first.
    pub fn write_author(mut self, author: Arc<dyn WriteAuthor>) -> Self {
        self.write_author = Some(author);
        self
    }

    /// The hook set by [`Self::write_author`], if any.
    pub(crate) fn write_author_hook(&self) -> Option<Arc<dyn WriteAuthor>> {
        self.write_author.clone()
    }

    /// Sets who the person using each database is (see [`CurrentPerson`]).
    /// Core sets none, so the current person is the local person. A second
    /// call replaces the first.
    pub fn current_person(mut self, person: Arc<dyn CurrentPerson>) -> Self {
        self.current_person = Some(person);
        self
    }

    /// The hook set by [`Self::current_person`], if any.
    pub(crate) fn current_person_hook(&self) -> Option<Arc<dyn CurrentPerson>> {
        self.current_person.clone()
    }

    /// Sets which comments the person using each database may edit and
    /// delete (see [`CommentEditors`]). Core sets none, so every comment may
    /// be changed. A second call replaces the first.
    pub fn comment_editors(mut self, editors: Arc<dyn CommentEditors>) -> Self {
        self.comment_editors = Some(editors);
        self
    }

    /// The hook set by [`Self::comment_editors`], if any.
    pub(crate) fn comment_editors_hook(&self) -> Option<Arc<dyn CommentEditors>> {
        self.comment_editors.clone()
    }

    /// The behaviour registry a database's node service validates with:
    /// core's behaviours and every behaviour added here.
    ///
    /// # Errors
    ///
    /// What [`Self::check`] reports.
    pub fn behavior_registry(&self) -> Result<NodeBehaviorRegistry, DataExtensionsError> {
        let mut registry = NodeBehaviorRegistry::new();
        for behavior in &self.behaviors {
            let type_name = behavior.type_name();
            // A core type is refused as one first: its id is kebab-case too,
            // but `create_schema` refuses a name that derives it.
            registry.register(behavior.clone())?;
            if type_name.is_empty()
                || crate::services::node_service::normalize_schema_id(type_name) != type_name
            {
                return Err(DataExtensionsError::NotASchemaId(type_name.to_string()));
            }
        }
        Ok(registry)
    }

    /// The edge-field declarations a database's node service validates with.
    pub(crate) fn edge_field_registry(&self) -> Result<EdgeFieldRegistry, DataExtensionsError> {
        for (i, declaration) in self.edge_fields.iter().enumerate() {
            let refused = |reason: String| DataExtensionsError::EdgeFields {
                relationship: declaration.relationship().to_string(),
                extension_id: declaration.extension_id().to_string(),
                reason,
            };
            if let Some(problem) = declaration.problem() {
                return Err(refused(problem));
            }
            if self.edge_fields[..i].iter().any(|earlier| {
                earlier.relationship() == declaration.relationship()
                    && earlier.extension_id() == declaration.extension_id()
            }) {
                return Err(refused("they are declared twice".to_string()));
            }
        }
        Ok(EdgeFieldRegistry::new(self.edge_fields.clone()))
    }

    /// Checks everything this value adds, as a daemon does at startup.
    ///
    /// # Errors
    ///
    /// The first problem found; see [`DataExtensionsError`].
    pub fn check(&self) -> Result<(), DataExtensionsError> {
        self.behavior_registry()?;
        self.edge_field_registry().map(|_| ())
    }
}

impl std::fmt::Debug for DataExtensions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DataExtensions")
            .field(
                "behaviors",
                &self
                    .behaviors
                    .iter()
                    .map(|b| b.type_name())
                    .collect::<Vec<_>>(),
            )
            .field("edge_fields", &self.edge_fields)
            .field("write_author", &self.write_author.is_some())
            .field("current_person", &self.current_person.is_some())
            .field("comment_editors", &self.comment_editors.is_some())
            .finish()
    }
}

/// Why a [`DataExtensions`] was refused.
///
/// `non_exhaustive`: a new hook adds the ways it can be refused, and a build
/// that matches on these must keep compiling when one is added.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum DataExtensionsError {
    /// A behaviour names a core type, or a type that already has one.
    #[error(transparent)]
    Behavior(#[from] BehaviorRegistrationError),
    /// A behaviour's type is not a schema id `create_schema` can store, so no
    /// node would ever have it.
    #[error(
        "'{0}' is not a schema id: a type id is kebab-case, lowercase words joined by '-' \
         (e.g. 'customer-profile')"
    )]
    NotASchemaId(String),
    /// An edge-field declaration was refused (see
    /// [`DataExtensions::edge_fields`]).
    #[error("the fields '{extension_id}' adds to '{relationship}' edges: {reason}")]
    EdgeFields {
        relationship: String,
        extension_id: String,
        reason: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::behaviors::CustomNodeBehavior;
    use crate::models::schema::{EdgeField, EnumValue, SchemaFieldType};
    use crate::models::CoreNodeType;

    #[test]
    fn an_extension_id_is_a_lowercase_letter_then_letters_digits_dashes_or_underscores() {
        for valid in ["fixture", "ext", "a", "x2", "my-ext", "my_ext"] {
            assert!(is_extension_id(valid), "{valid:?} is an extension id");
        }
        for invalid in ["", "Ext", "2x", "-x", "_x", "my ext", "my.ext", "é"] {
            assert!(
                !is_extension_id(invalid),
                "{invalid:?} is not an extension id"
            );
        }
    }

    fn behavior(type_name: &str) -> Arc<dyn NodeBehavior> {
        Arc::new(CustomNodeBehavior::new(type_name))
    }

    #[test]
    fn no_extension_gives_exactly_the_core_registry() {
        let mut registered = DataExtensions::none()
            .behavior_registry()
            .unwrap()
            .get_all_types();
        registered.sort();
        let mut core: Vec<String> = CoreNodeType::ALL
            .iter()
            .map(|t| t.as_str().to_string())
            .collect();
        core.sort();
        assert_eq!(registered, core);
    }

    #[test]
    fn a_behaviour_for_a_core_type_or_a_second_one_for_a_type_is_rejected() {
        assert_eq!(
            DataExtensions::none()
                .behavior(behavior("collection"))
                .check(),
            Err(DataExtensionsError::Behavior(
                BehaviorRegistrationError::CoreType("collection".to_string())
            ))
        );
        assert_eq!(
            DataExtensions::none()
                .behavior(behavior("team"))
                .behavior(behavior("team"))
                .check(),
            Err(DataExtensionsError::Behavior(
                BehaviorRegistrationError::AlreadyRegistered("team".to_string())
            ))
        );
    }

    fn field(name: &str, field_type: SchemaFieldType) -> EdgeField {
        EdgeField {
            name: name.to_string(),
            field_type,
            core_values: (field_type == SchemaFieldType::Enum)
                .then(|| vec![EnumValue::new("a", "A")]),
            indexed: None,
            required: None,
            default: None,
            target_type: None,
            description: None,
        }
    }

    fn refusal(declaration: EdgeFieldDeclaration) -> Option<String> {
        match DataExtensions::none().edge_fields(declaration).check() {
            Ok(()) => None,
            Err(DataExtensionsError::EdgeFields { reason, .. }) => Some(reason),
            Err(other) => panic!("not an edge-field refusal: {other}"),
        }
    }

    #[test]
    fn an_edge_field_declaration_on_member_of_or_has_role_is_accepted() {
        for &relationship in EDGE_FIELD_RELATIONSHIPS {
            let fields = SchemaFieldType::ALL
                .into_iter()
                .filter(|t| {
                    !matches!(
                        t,
                        SchemaFieldType::Array | SchemaFieldType::Object | SchemaFieldType::Link
                    )
                })
                .map(|t| field(t.as_str(), t))
                .collect();
            assert_eq!(
                refusal(EdgeFieldDeclaration::new(relationship, "fixture", fields)),
                None,
                "{relationship}"
            );
        }
    }

    #[test]
    fn a_malformed_edge_field_declaration_is_rejected() {
        let ok = || vec![field("note", SchemaFieldType::Text)];
        let with = |change: fn(&mut EdgeField)| {
            let mut f = field("note", SchemaFieldType::Text);
            change(&mut f);
            EdgeFieldDeclaration::new("member_of", "fixture", vec![f])
        };
        let cases: Vec<(EdgeFieldDeclaration, &str)> = vec![
            (
                EdgeFieldDeclaration::new("has_child", "fixture", ok()),
                "only to member_of and has_role",
            ),
            (
                EdgeFieldDeclaration::new("mentions", "fixture", ok()),
                "only to member_of and has_role",
            ),
            (
                EdgeFieldDeclaration::new("member_of", "Fixture", ok()),
                "must be a lowercase letter",
            ),
            (
                EdgeFieldDeclaration::new("member_of", "order", ok()),
                "a key core stores on its edges",
            ),
            (
                EdgeFieldDeclaration::new("member_of", "fixture", vec![]),
                "no fields are declared",
            ),
            (
                EdgeFieldDeclaration::new(
                    "member_of",
                    "fixture",
                    vec![
                        field("note", SchemaFieldType::Text),
                        field("note", SchemaFieldType::Number),
                    ],
                ),
                "declared twice",
            ),
            (with(|f| f.name.clear()), "a field needs a name"),
            (
                with(|f| f.field_type = SchemaFieldType::Object),
                "cannot be of type 'object'",
            ),
            (
                with(|f| f.field_type = SchemaFieldType::Enum),
                "an enum field needs its values",
            ),
            (
                with(|f| {
                    f.field_type = SchemaFieldType::Enum;
                    f.core_values =
                        Some(vec![EnumValue::new("a", "A"), EnumValue::new("a", "Again")]);
                }),
                "the value 'a' is listed twice",
            ),
            (
                with(|f| f.core_values = Some(vec![EnumValue::new("a", "A")])),
                "only an enum field takes values",
            ),
            (
                with(|f| f.default = Some(serde_json::json!("x"))),
                "takes no default",
            ),
            (with(|f| f.indexed = Some(true)), "not indexed"),
            (
                with(|f| f.target_type = Some("person".to_string())),
                "takes no target type",
            ),
        ];
        for (declaration, expected) in cases {
            let described = format!("{declaration:?}");
            let reason = refusal(declaration).unwrap_or_else(|| panic!("accepted: {described}"));
            assert!(reason.contains(expected), "{described}: {reason}");
        }

        let twice = DataExtensions::none()
            .edge_fields(EdgeFieldDeclaration::new("member_of", "fixture", ok()))
            .edge_fields(EdgeFieldDeclaration::new("member_of", "fixture", ok()));
        assert!(matches!(
            twice.check(),
            Err(DataExtensionsError::EdgeFields { ref reason, .. }) if reason.contains("declared twice")
        ));
        let elsewhere = DataExtensions::none()
            .edge_fields(EdgeFieldDeclaration::new("member_of", "fixture", ok()))
            .edge_fields(EdgeFieldDeclaration::new("has_role", "fixture", ok()))
            .edge_fields(EdgeFieldDeclaration::new("member_of", "other", ok()));
        assert_eq!(elsewhere.check(), Ok(()));
    }

    #[test]
    fn a_behaviour_whose_type_is_not_a_schema_id_is_rejected() {
        assert_eq!(
            DataExtensions::none()
                .behavior(behavior("code-block"))
                .check(),
            Err(DataExtensionsError::Behavior(
                BehaviorRegistrationError::CoreType("code-block".to_string())
            )),
            "a core type is reported as one"
        );
        for type_name in [
            "team_space",
            "Team",
            "team space",
            "-team",
            "team--space",
            "",
        ] {
            assert_eq!(
                DataExtensions::none().behavior(behavior(type_name)).check(),
                Err(DataExtensionsError::NotASchemaId(type_name.to_string())),
            );
        }
        let message = DataExtensionsError::NotASchemaId("team_space".to_string()).to_string();
        assert!(message.contains("kebab-case"), "{message}");
        assert_eq!(
            DataExtensions::none()
                .behavior(behavior("fixture-collection"))
                .check(),
            Ok(())
        );
    }
}
