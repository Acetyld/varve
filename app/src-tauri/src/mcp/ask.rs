//! Questions the query tools put to the user in the MCP client's chat
//! (MCP elicitation, form mode): approving a project policy, and confirming
//! a statement.
//!
//! The client shows the form to the person and sends back what they
//! filled in; the model cannot answer it, and no tool argument can confirm.
//! A client without form elicitation gets a refusal: approvals and
//! confirmed statements need someone to ask.

use std::time::Duration;

use rmcp::RoleServer;
use rmcp::model::{ElicitRequestParams, ElicitationAction, ElicitationSchema};
use rmcp::service::{ElicitationMode, Peer};
use serde::{Deserialize, Serialize};
use varve_records::Environment;

use super::policy::{Access, ProjectPolicy};
use crate::commands::CmdError;

/// The protocol versions Varve's servers (the app's and the bridge's)
/// offer: those with a session, up to 2025-11-25. From 2026-07-28 on a
/// server may not ask the client anything during a call (it would have to
/// end the call with `input_required` and be called again), so a client
/// that probes with `server/discover` and sees no newer version starts a
/// session instead, in which these questions work.
#[must_use]
pub fn session_protocols() -> std::borrow::Cow<'static, [rmcp::model::ProtocolVersion]> {
    std::borrow::Cow::Borrowed(rmcp::model::ProtocolVersion::known_up_to(
        &rmcp::model::ProtocolVersion::LATEST_WITH_INITIALIZE,
    ))
}

/// How long a tool waits for the answer before it counts as a no.
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// What the user is asked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Prompt {
    /// Approve a project's policy.
    #[serde(rename_all = "camelCase")]
    Project {
        /// The policy as the file says now.
        policy: ProjectPolicy,
    },
    /// Run a statement.
    #[serde(rename_all = "camelCase")]
    Statement {
        /// Project folder.
        project: String,
        /// Connection name.
        connection_name: String,
        /// Environment of the connection.
        environment: Environment,
        /// Database it runs in, when known.
        database: Option<String>,
        /// The SQL, exactly as it will run.
        sql: String,
        /// Why it needs a confirmation.
        reason: String,
        /// Destructive statements the classifier found.
        destructive: Vec<String>,
    },
}

impl Prompt {
    /// The field the user fills in, and the answer that counts as yes.
    /// A production statement needs the connection name typed; everything
    /// else is a yes/no box that must be ticked.
    fn answer_field(&self) -> (&'static str, Expected<'_>) {
        match self {
            Prompt::Statement {
                environment: Environment::Production,
                connection_name,
                ..
            } => ("connection", Expected::Text(connection_name)),
            Prompt::Statement { .. } => ("run", Expected::Yes),
            Prompt::Project { .. } => ("approve", Expected::Yes),
        }
    }

    /// The text shown above the form.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Prompt::Project { policy } => {
                let mut text = format!(
                    "Varve: let this project query your databases?\n\nProject: {}\n",
                    policy.project
                );
                if let Some(description) = &policy.description {
                    text.push_str(&format!("{description}\n"));
                }
                text.push('\n');
                for rule in &policy.rules {
                    text.push_str(&format!(
                        "- {} ({}): reads {}, writes {}{}\n",
                        rule.connection_name,
                        environment_label(rule.environment),
                        access_label(rule.read),
                        access_label(rule.write),
                        rule.databases
                            .as_ref()
                            .map(|d| format!(", databases {}", d.join(", ")))
                            .unwrap_or_default()
                    ));
                }
                text.push_str(
                    "\nFrom .varve/mcp.json. You are asked again when that file changes.",
                );
                text
            }
            Prompt::Statement {
                project,
                connection_name,
                environment,
                database,
                sql,
                reason,
                destructive,
            } => {
                let mut text = format!(
                    "Varve: run this on {connection_name} ({})?\n\n",
                    environment_label(*environment).to_uppercase()
                );
                if let Some(database) = database {
                    text.push_str(&format!("Database: {database}\n"));
                }
                text.push_str(&format!("Project: {project}\n{reason}\n"));
                if !destructive.is_empty() {
                    text.push_str(&format!("Destructive: {}\n", destructive.join(", ")));
                }
                text.push_str(&format!("\n{sql}\n"));
                if *environment == Environment::Production {
                    text.push_str(&format!(
                        "\nThis is production: type {connection_name} to run it."
                    ));
                }
                text
            }
        }
    }

    fn schema(&self) -> Result<ElicitationSchema, CmdError> {
        let (field, expected) = self.answer_field();
        let schema = match expected {
            Expected::Text(name) => {
                ElicitationSchema::builder().required_string_property(field, |s| {
                    s.title("Connection name")
                        .description(format!("Type {name} to run the statement"))
                })
            }
            Expected::Yes => ElicitationSchema::builder().required_bool(field),
        };
        schema.build().map_err(|error| CmdError::Internal {
            message: format!("Could not build the question: {error}"),
        })
    }

    /// Whether `content` (what the user sent back) says yes.
    #[must_use]
    pub fn accepted_by(&self, content: Option<&serde_json::Value>) -> bool {
        let (field, expected) = self.answer_field();
        let Some(value) = content.and_then(|c| c.get(field)) else {
            return false;
        };
        match expected {
            Expected::Text(name) => value.as_str().is_some_and(|typed| typed.trim() == name),
            Expected::Yes => value.as_bool() == Some(true),
        }
    }
}

enum Expected<'a> {
    Text(&'a str),
    Yes,
}

/// Asks the person behind `peer` and waits: `Ok(true)` only for an accepted
/// form that says yes.
///
/// # Errors
/// The client cannot show forms (no form elicitation), or the question
/// failed to reach it.
pub async fn ask_user(peer: &Peer<RoleServer>, prompt: &Prompt) -> Result<bool, CmdError> {
    if !peer
        .supported_elicitation_modes()
        .contains(&ElicitationMode::Form)
    {
        return Err(CmdError::Invalid {
            message: "This MCP client cannot ask you a question in its chat (MCP elicitation, form mode), so Varve cannot get your approval or confirmation. Use a client that supports it, such as Claude Code; reads that need no confirmation still work once the project is approved."
                .into(),
        });
    }
    let answer = peer
        .create_elicitation_with_timeout(
            ElicitRequestParams::FormElicitationParams {
                meta: None,
                message: prompt.message(),
                requested_schema: prompt.schema()?,
            },
            Some(ANSWER_TIMEOUT),
        )
        .await
        .map_err(|error| CmdError::Invalid {
            message: format!("Could not ask you in the chat: {error}"),
        })?;
    Ok(answer.action == ElicitationAction::Accept && prompt.accepted_by(answer.content.as_ref()))
}

fn environment_label(environment: Environment) -> &'static str {
    match environment {
        Environment::Development => "development",
        Environment::Test => "test",
        Environment::Staging => "staging",
        Environment::Production => "production",
    }
}

fn access_label(access: Access) -> &'static str {
    match access {
        Access::Allow => "allowed",
        Access::Confirm => "ask first",
        Access::Deny => "refused",
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn statement(environment: Environment) -> Prompt {
        Prompt::Statement {
            project: "/code/shop".into(),
            connection_name: "Shop".into(),
            environment,
            database: Some("shop".into()),
            sql: "DELETE FROM carts".into(),
            reason: "The project policy asks you to confirm writes.".into(),
            destructive: vec!["DeleteAll".into()],
        }
    }

    #[test]
    fn production_needs_the_name_typed() {
        let prompt = statement(Environment::Production);
        assert!(prompt.accepted_by(Some(&json!({ "connection": "Shop" }))));
        assert!(prompt.accepted_by(Some(&json!({ "connection": " Shop " }))));
        assert!(!prompt.accepted_by(Some(&json!({ "connection": "shop" }))));
        assert!(!prompt.accepted_by(Some(&json!({ "run": true }))));
        assert!(!prompt.accepted_by(None));
        assert!(prompt.message().contains("type Shop to run it"));
    }

    #[test]
    fn elsewhere_the_box_must_be_ticked() {
        let prompt = statement(Environment::Development);
        assert!(prompt.accepted_by(Some(&json!({ "run": true }))));
        assert!(!prompt.accepted_by(Some(&json!({ "run": false }))));
        assert!(!prompt.accepted_by(Some(&json!({ "run": "true" }))));
    }

    #[test]
    fn only_session_protocols_are_offered() {
        let versions = session_protocols();
        assert!(versions.contains(&rmcp::model::ProtocolVersion::V_2025_11_25));
        assert!(
            versions
                .iter()
                .all(rmcp::model::ProtocolVersion::has_initialize)
        );
    }

    #[test]
    fn the_message_shows_the_exact_sql_and_what_is_destructive() {
        let text = statement(Environment::Development).message();
        assert!(text.contains("DELETE FROM carts"));
        assert!(text.contains("Destructive: DeleteAll"));
        assert!(text.contains("Database: shop"));
    }
}
