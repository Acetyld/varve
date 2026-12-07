//! Questions an MCP tool puts to the user in Varve's window: approving a
//! project policy, and confirming a statement. The answer comes only from
//! the window ([`Prompts::answer`], an IPC command); no tool argument can
//! give it.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use varve_records::Environment;

use super::policy::ProjectPolicy;

/// Event the window gets when a question is waiting; it then reads
/// [`Prompts::pending`].
pub const PROMPT_EVENT: &str = "varve://mcp-prompt";

/// How long a tool waits for the user before it gives up.
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// What the user is asked.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Prompt {
    /// Approve a project's policy.
    #[serde(rename_all = "camelCase")]
    Project {
        /// The MCP client, as it introduced itself.
        client: String,
        /// The policy as the file says now.
        policy: ProjectPolicy,
    },
    /// Run a statement.
    #[serde(rename_all = "camelCase")]
    Statement {
        /// The MCP client, as it introduced itself.
        client: String,
        /// Project folder.
        project: String,
        /// Connection profile id.
        connection_id: String,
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

/// A question waiting for its answer.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingPrompt {
    /// Id the answer names.
    pub id: String,
    /// The question.
    pub prompt: Prompt,
}

/// The waiting questions of the running app.
#[derive(Default)]
pub struct Prompts {
    next: AtomicU64,
    pending: Mutex<HashMap<String, (PendingPrompt, oneshot::Sender<bool>)>>,
}

impl std::fmt::Debug for Prompts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Prompts").finish_non_exhaustive()
    }
}

/// Removes its question when the asking tool stops waiting (answered,
/// timed out, or the client went away).
struct Waiting<'p> {
    prompts: &'p Prompts,
    id: String,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if let Ok(mut pending) = self.prompts.pending.lock() {
            pending.remove(&self.id);
        }
    }
}

impl Prompts {
    /// Queues `prompt`, calls `notify` so the window shows it, and waits for
    /// the answer: `true` only when the user said yes. No answer within
    /// [`ANSWER_TIMEOUT`] is a no.
    pub async fn ask(&self, prompt: Prompt, notify: impl FnOnce()) -> bool {
        let id = format!("p{}", self.next.fetch_add(1, Ordering::SeqCst) + 1);
        let (tx, rx) = oneshot::channel();
        {
            let Ok(mut pending) = self.pending.lock() else {
                return false;
            };
            pending.insert(
                id.clone(),
                (
                    PendingPrompt {
                        id: id.clone(),
                        prompt,
                    },
                    tx,
                ),
            );
        }
        let _waiting = Waiting { prompts: self, id };
        notify();
        matches!(tokio::time::timeout(ANSWER_TIMEOUT, rx).await, Ok(Ok(true)))
    }

    /// The questions waiting now, oldest first.
    #[must_use]
    pub fn pending(&self) -> Vec<PendingPrompt> {
        let Ok(pending) = self.pending.lock() else {
            return Vec::new();
        };
        let mut list: Vec<PendingPrompt> = pending.values().map(|(p, _)| p.clone()).collect();
        list.sort_by_key(|p| p.id.trim_start_matches('p').parse::<u64>().unwrap_or(0));
        list
    }

    /// The user's answer to question `id`. Returns whether it was still
    /// waiting.
    pub fn answer(&self, id: &str, approved: bool) -> bool {
        let entry = self.pending.lock().ok().and_then(|mut p| p.remove(id));
        match entry {
            Some((_, tx)) => tx.send(approved).is_ok(),
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn prompt() -> Prompt {
        Prompt::Statement {
            client: "test".into(),
            project: "/p".into(),
            connection_id: "c".into(),
            connection_name: "C".into(),
            environment: Environment::Development,
            database: None,
            sql: "DELETE FROM t".into(),
            reason: "write".into(),
            destructive: vec![],
        }
    }

    #[tokio::test]
    async fn only_the_answer_says_yes() {
        let prompts = Arc::new(Prompts::default());
        let asking = {
            let prompts = Arc::clone(&prompts);
            tokio::spawn(async move { prompts.ask(prompt(), || {}).await })
        };
        let id = loop {
            if let Some(p) = prompts.pending().first() {
                break p.id.clone();
            }
            tokio::task::yield_now().await;
        };
        assert!(prompts.answer(&id, true));
        assert!(asking.await.unwrap_or(false));
        assert!(prompts.pending().is_empty());
    }

    #[tokio::test]
    async fn a_dropped_question_disappears() {
        let prompts = Arc::new(Prompts::default());
        let asking = {
            let prompts = Arc::clone(&prompts);
            tokio::spawn(async move { prompts.ask(prompt(), || {}).await })
        };
        while prompts.pending().is_empty() {
            tokio::task::yield_now().await;
        }
        asking.abort();
        let _ = asking.await;
        assert!(prompts.pending().is_empty());
        assert!(!prompts.answer("p1", true));
    }
}
