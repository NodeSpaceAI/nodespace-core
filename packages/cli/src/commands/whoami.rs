//! `nodespace whoami` — the current person: the person node of the person
//! using the database, through `NodeService.GetCurrentPerson`.
//!
//! That is the person another build names as current, or else the local
//! person who owns the database. An agent reads it to know whom "me" means:
//! which person to assign work to, and whether a task's assignee is the user
//! or someone else.

use anyhow::Result;
use clap::Args;
use nodespace_daemon::nodespace::Empty;
use nodespace_daemon::NodeData;
use serde_json::{json, Value};

use crate::commands::skill::sanitize_for_terminal;
use crate::NodeClient;

#[derive(Args, Debug)]
pub struct WhoamiArgs {}

pub async fn run(client: &mut NodeClient, _args: WhoamiArgs, json: bool) -> Result<()> {
    let response = client
        .get_current_person(tonic::Request::new(Empty {}))
        .await?
        .into_inner();
    let Some(person) = response.node.and_then(|n| n.node_data) else {
        anyhow::bail!("This database holds no person node, so there is no current person.");
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&person_json(&person))?);
    } else {
        print!("{}", person_text(&person));
    }
    Ok(())
}

/// The person's email, empty when it has none.
fn email(person: &NodeData) -> String {
    serde_json::from_str::<Value>(&person.properties)
        .ok()
        .and_then(|p| {
            p.get("person")
                .and_then(|p| p.get("email"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_default()
}

/// The person's name: its display title, empty when no name is set.
fn name(person: &NodeData) -> String {
    person.title.clone().unwrap_or_default()
}

fn person_json(person: &NodeData) -> Value {
    json!({
        "id": person.id,
        "node_type": person.node_type,
        "name": name(person),
        "email": email(person),
    })
}

fn person_text(person: &NodeData) -> String {
    let show = |s: String| {
        if s.trim().is_empty() {
            "(not set)".to_string()
        } else {
            sanitize_for_terminal(&s)
        }
    };
    format!(
        "id:    {}\nname:  {}\nemail: {}\n",
        person.id,
        show(name(person)),
        show(email(person)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn person(title: Option<&str>, properties: &str) -> NodeData {
        NodeData {
            id: "p-1".into(),
            node_type: "person".into(),
            properties: properties.into(),
            title: title.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn the_text_names_the_id_name_and_email() {
        let p = person(
            Some("Ada Lovelace"),
            r#"{"person":{"email":"ada@example.com"}}"#,
        );
        assert_eq!(
            person_text(&p),
            "id:    p-1\nname:  Ada Lovelace\nemail: ada@example.com\n"
        );
    }

    #[test]
    fn a_person_with_no_name_or_email_still_shows_its_id() {
        let p = person(Some(""), "{}");
        assert_eq!(
            person_text(&p),
            "id:    p-1\nname:  (not set)\nemail: (not set)\n"
        );
    }

    #[test]
    fn the_json_carries_the_id_name_and_email() {
        let p = person(
            Some("Ada Lovelace"),
            r#"{"person":{"email":"ada@example.com"}}"#,
        );
        assert_eq!(
            person_json(&p),
            json!({"id": "p-1", "node_type": "person", "name": "Ada Lovelace", "email": "ada@example.com"})
        );
    }
}
