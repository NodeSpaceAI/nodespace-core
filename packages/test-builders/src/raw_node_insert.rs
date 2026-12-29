use serde_json::{json, Value};

/// One row of the `node` table, written with raw SQL: for a test that needs a
/// row the store's own create path would not write (a hand-made timestamp, a
/// version, a type the store would refuse) or that must exist before the store
/// opens. It names every column, so the statement is the one place a test
/// states the table's columns.
#[derive(Debug, Clone)]
pub struct RawNodeInsert {
    id: String,
    node_type: String,
    content: String,
    properties: Value,
    title: Option<String>,
    lifecycle: String,
    version: i64,
    created_at: String,
    modified_at: String,
    or_replace: bool,
}

/// How many rows [`RawNodeInsert::execute_all`] puts in one statement: nine
/// values each, kept under SQLite's limit on bound values.
pub const ROWS_PER_STATEMENT: usize = 3_000;

/// The timestamp a row gets unless a test sets one.
pub const DEFAULT_TIMESTAMP: &str = "2026-01-01T00:00:00Z";

impl RawNodeInsert {
    pub fn new(id: impl Into<String>, node_type: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            node_type: node_type.into(),
            content: String::new(),
            properties: json!({}),
            title: None,
            lifecycle: "active".to_string(),
            version: 1,
            created_at: DEFAULT_TIMESTAMP.to_string(),
            modified_at: DEFAULT_TIMESTAMP.to_string(),
            or_replace: false,
        }
    }

    pub fn content(mut self, content: impl Into<String>) -> Self {
        self.content = content.into();
        self
    }

    pub fn properties(mut self, properties: Value) -> Self {
        self.properties = properties;
        self
    }

    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    pub fn lifecycle_status(mut self, status: impl Into<String>) -> Self {
        self.lifecycle = status.into();
        self
    }

    pub fn version(mut self, version: i64) -> Self {
        self.version = version;
        self
    }

    /// Sets both timestamps, RFC 3339 text.
    pub fn timestamps(mut self, at: impl Into<String>) -> Self {
        let at = at.into();
        self.created_at = at.clone();
        self.modified_at = at;
        self
    }

    pub fn modified_at(mut self, at: impl Into<String>) -> Self {
        self.modified_at = at.into();
        self
    }

    /// Replaces a row of the same id instead of failing on it.
    pub fn or_replace(mut self) -> Self {
        self.or_replace = true;
        self
    }

    /// The statement, with the nine values as `?1` to `?9`.
    pub fn sql(&self) -> &'static str {
        if self.or_replace {
            "INSERT OR REPLACE INTO node (id, node_type, content, properties, title, lifecycle_status, version, created_at, modified_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)"
        } else {
            "INSERT INTO node (id, node_type, content, properties, title, lifecycle_status, version, created_at, modified_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)"
        }
    }

    /// The values for [`Self::sql`], in column order.
    pub fn values(&self) -> Vec<libsql::Value> {
        vec![
            libsql::Value::Text(self.id.clone()),
            libsql::Value::Text(self.node_type.clone()),
            libsql::Value::Text(self.content.clone()),
            libsql::Value::Text(self.properties.to_string()),
            match &self.title {
                Some(title) => libsql::Value::Text(title.clone()),
                None => libsql::Value::Null,
            },
            libsql::Value::Text(self.lifecycle.clone()),
            libsql::Value::Integer(self.version),
            libsql::Value::Text(self.created_at.clone()),
            libsql::Value::Text(self.modified_at.clone()),
        ]
    }

    /// Inserts all of `rows` with multi-row statements, `ROWS_PER_STATEMENT`
    /// rows at a time, for a test that seeds thousands of rows and cannot pay
    /// one round trip each. Every row is plain (a row built with
    /// [`Self::or_replace`] is refused); panics with the database's message on
    /// failure.
    pub async fn execute_all(conn: &libsql::Connection, rows: &[RawNodeInsert]) {
        const COLUMNS: usize = 9;
        for chunk in rows.chunks(ROWS_PER_STATEMENT) {
            assert!(
                chunk.iter().all(|r| !r.or_replace),
                "execute_all inserts plain rows only"
            );
            let tuples: Vec<String> = (0..chunk.len())
                .map(|row| {
                    let marks: Vec<String> = (1..=COLUMNS)
                        .map(|col| format!("?{}", row * COLUMNS + col))
                        .collect();
                    format!("({})", marks.join(", "))
                })
                .collect();
            let sql = format!(
                "INSERT INTO node (id, node_type, content, properties, title, lifecycle_status, version, created_at, modified_at) VALUES {}",
                tuples.join(", ")
            );
            let values: Vec<libsql::Value> = chunk.iter().flat_map(|r| r.values()).collect();
            conn.execute(&sql, values)
                .await
                .unwrap_or_else(|e| panic!("raw node inserts failed: {e}"));
        }
    }

    /// Runs the insert on `conn`; panics with the database's message on
    /// failure, since a test that cannot seed its row cannot go on.
    pub async fn execute(&self, conn: &libsql::Connection) {
        conn.execute(self.sql(), self.values())
            .await
            .unwrap_or_else(|e| panic!("raw node insert failed: {e}"));
    }
}
