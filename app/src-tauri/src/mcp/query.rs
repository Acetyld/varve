//! The query tools: `get_project_access` and `run_query`.
//!
//! A call runs only when queries are on (Settings > Local MCP server), the
//! client names a project ([`super::policy::PROJECT_HEADER`]) whose policy
//! the user approved, and that policy covers the connection, the database
//! and the kind of statement:
//!
//! - **Reads** run on a session opened read-only, so the driver and the
//!   server refuse writes too (`default_transaction_read_only` and the
//!   driver's guards), not only the classifier that picked the path.
//! - **Everything else** runs on a writable session, after the user
//!   confirmed it in the client's chat when the policy says `confirm`
//!   (always on production), through [`super::ask`]. The confirmation never
//!   comes from a tool argument.
//!
//! A transaction a statement leaves open is rolled back, so no locks stay
//! behind between calls.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, schemars, tool, tool_router};
use serde::{Deserialize, Serialize};
use varve_core::Engine;
use varve_driver::{
    Dialect, ExecOutput, StatementKind, StatementResult, Value, classify, read_only_violation,
};
use varve_records::{ConnectionProfile, Environment};

use super::ask::{Prompt, ask_user};
use super::policy::{self, Access, Grant, PROJECT_HEADER, ProjectPolicy, Rule};
use super::tools::{VarveTools, failure, outcome};
use crate::commands::{CmdError, Services, run_blocking};
use crate::sessions::SessionError;

/// Rows returned when the call names no limit.
const DEFAULT_ROWS: usize = 100;
/// Most rows a call may ask for.
const MAX_ROWS: usize = 1_000;
/// Characters of one value before it is cut.
const MAX_CELL_CHARS: usize = 2_000;
/// Seconds a statement may run when the call names no limit.
const DEFAULT_TIMEOUT_S: u64 = 60;
/// Longest a call may ask for.
const MAX_TIMEOUT_S: u64 = 600;
/// An MCP session unused this long is closed by the server's sweep.
const IDLE: Duration = Duration::from_secs(10 * 60);

/// Sessions the query tools opened, shared by every MCP client of the
/// server: one per connection, database and mode.
#[derive(Debug, Default)]
pub struct McpSessions {
    open: tokio::sync::Mutex<HashMap<SessionKey, Arc<Slot>>>,
    /// One question at a time per project: calls that arrive together
    /// (a client may run tools in parallel) wait for the first answer
    /// instead of asking again.
    approvals: std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<Answered>>>>,
}

/// The last answer to a project's approval question.
#[derive(Debug, Default)]
struct Answered {
    /// The policy hash the user declined last time, if they declined.
    declined: Option<String>,
}

impl McpSessions {
    fn approval_lock(&self, project: &str) -> Arc<tokio::sync::Mutex<Answered>> {
        let mut approvals = self
            .approvals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(approvals.entry(project.to_string()).or_default())
    }
}

/// One session per project, connection, database and mode: no session
/// state crosses projects.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SessionKey {
    project: String,
    connection_id: String,
    database: Option<String>,
    read_only: bool,
}

/// Arguments of `run_query`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RunQueryParams {
    /// Connection name or id, as `get_project_access` lists it.
    pub connection: String,
    /// Database to run in; leave out for the connection's own.
    #[serde(default)]
    pub database: Option<String>,
    /// The SQL. Several statements run in order.
    pub sql: String,
    /// Rows to return per result, 1 to 1000; default 100.
    #[serde(default)]
    pub max_rows: Option<usize>,
    /// Seconds before the statement is cancelled, 1 to 600; default 60.
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
}

/// One result as the model reads it.
#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum ResultView {
    #[serde(rename_all = "camelCase")]
    Rows {
        columns: Vec<String>,
        types: Vec<String>,
        rows: Vec<Vec<Option<String>>>,
        truncated: bool,
    },
    #[serde(rename_all = "camelCase")]
    Command {
        tag: String,
        rows_affected: Option<u64>,
    },
}

/// What `run_query` returns.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct QueryView {
    connection: String,
    database: Option<String>,
    environment: Environment,
    mode: &'static str,
    results: Vec<ResultView>,
    notices: Vec<String>,
    elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

#[tool_router(router = query_router, vis = "pub(super)")]
impl VarveTools {
    #[tool(
        description = "What this project may query: the connections its .varve/mcp.json names, with `read` and `write` (allow, confirm, deny) and the databases each allows. The first call (and the first after the file changed) asks the user to approve the policy with a question in this chat (MCP elicitation) and waits for the answer.",
        annotations(read_only_hint = true)
    )]
    async fn get_project_access(
        &self,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(outcome(
            self.authorize(&ctx).await.map(|grant| grant.policy),
        ))
    }

    #[tool(
        description = "Runs SQL on a PostgreSQL, MySQL or MariaDB connection the project's approved policy names. Reads (SELECT, WITH without writes, EXPLAIN, SHOW) run on a read-only session. Anything else follows the policy's `write`: refused, run, or first confirmed by the user with a question in this chat (always on production; there the user types the connection name); this call waits for that answer. A transaction left open is rolled back. Results are cut at `maxRows` rows and long values at 2000 characters.",
        annotations(destructive_hint = true, open_world_hint = false)
    )]
    async fn run_query(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<RunQueryParams>,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(match self.query(&ctx, p).await {
            Ok(view) => outcome(Ok(view)),
            Err(error) => failure(&error),
        })
    }
}

impl VarveTools {
    /// The approved policy of the client's project; asks the user when the
    /// policy is new or changed.
    async fn authorize(&self, ctx: &RequestContext<RoleServer>) -> Result<Grant, CmdError> {
        let services = Arc::clone(&self.services);
        let settings =
            run_blocking(move || Ok(crate::settings::load_mcp(&services.store)?)).await?;
        if !settings.queries {
            return Err(CmdError::Invalid {
                message: "Queries through MCP are off. The user turns them on in Varve, Settings > Local MCP server."
                    .into(),
            });
        }
        let Some(raw) = header(ctx, PROJECT_HEADER) else {
            return Err(CmdError::Invalid {
                message: "No project: queries need the project folder. Start the bridge with `varve mcp --project <folder>` (or send the x-varve-project header), with a .varve/mcp.json in that folder."
                    .into(),
            });
        };
        let services = Arc::clone(&self.services);
        let (policy, grant) = run_blocking(move || {
            let project = policy::canonical_project(&raw)?;
            let policy = policy::read_policy(&services, &project)?;
            let grant = policy::load_grant(&services.store, &policy.project)?;
            Ok((policy, grant))
        })
        .await?;
        if let Some(grant) = grant
            && grant.covers(&policy)
        {
            return Ok(grant);
        }
        let declined = || CmdError::Invalid {
            message: format!("The user did not approve the policy of {}.", policy.project),
        };
        // Wait for a question about this project that is already open, then
        // use its answer rather than asking again.
        let lock = self.sessions.approval_lock(&policy.project);
        let mut answered = if let Ok(free) = lock.try_lock() {
            free
        } else {
            let answered = lock.lock().await;
            if answered.declined.as_deref() == Some(policy.hash.as_str()) {
                return Err(declined());
            }
            let services = Arc::clone(&self.services);
            let project = policy.project.clone();
            let grant =
                run_blocking(move || Ok(policy::load_grant(&services.store, &project)?)).await?;
            if let Some(grant) = grant
                && grant.covers(&policy)
            {
                return Ok(grant);
            }
            answered
        };
        let approved = ask_user(
            &ctx.peer,
            &Prompt::Project {
                policy: policy.clone(),
            },
        )
        .await;
        answered.declined = matches!(approved, Ok(false)).then(|| policy.hash.clone());
        if !approved? {
            return Err(declined());
        }
        let grant = Grant {
            policy,
            approved_at: now_ms(),
        };
        let services = Arc::clone(&self.services);
        let stored = grant.clone();
        run_blocking(move || policy::save_grant(&services.store, &stored)).await?;
        self.host.settings_changed();
        Ok(grant)
    }

    async fn query(
        &self,
        ctx: &RequestContext<RoleServer>,
        p: RunQueryParams,
    ) -> Result<QueryView, CmdError> {
        if p.sql.trim().is_empty() {
            return Err(CmdError::Invalid {
                message: "Give the SQL to run.".into(),
            });
        }
        let grant = self.authorize(ctx).await?;
        let rule = find_rule(&grant.policy, &p.connection)?.clone();
        let services = Arc::clone(&self.services);
        let id = rule.connection_id.clone();
        let profile = run_blocking(move || Ok(services.records.connection(&id)?)).await?;
        if profile.environment != rule.environment || profile.name != rule.connection_name {
            return Err(CmdError::Invalid {
                message: format!(
                    "{} changed since the policy was approved. Call get_project_access so the user can approve it again.",
                    rule.connection_name
                ),
            });
        }
        let database = pick_database(&rule, &profile, p.database.as_deref())?;
        let dialect = match profile.engine {
            Engine::Postgres => Dialect::Postgres,
            Engine::Mysql | Engine::Mariadb => Dialect::Mysql,
            Engine::Redis => {
                return Err(CmdError::Invalid {
                    message: "MCP queries do not support Redis connections.".into(),
                });
            }
        };
        // A read changes nothing, leaves read-only mode alone and sets no
        // session state (`SET`, `USE`, `RESET` follow the write rule, so they
        // cannot switch databases or roles quietly). It still runs on a
        // read-only session: the classifier picks the path, the session and
        // the server enforce it.
        let kinds = classify(&p.sql, dialect);
        let read = !kinds.is_empty()
            && kinds
                .iter()
                .all(|kind| !kind.writes() && *kind != StatementKind::Session)
            && read_only_violation(&p.sql, dialect).is_none();
        let destructive: Vec<String> = kinds
            .iter()
            .filter(|kind| kind.is_destructive())
            .map(|kind| format!("{kind:?}"))
            .collect();
        let access = if read { rule.read } else { rule.write };
        let reason = if read { "read" } else { "write" };
        if access == Access::Deny {
            return Err(CmdError::ReadOnly {
                message: format!(
                    "The policy of {} does not allow {reason}s on {}.",
                    grant.policy.project, rule.connection_name
                ),
            });
        }
        let statement = |destructive: Vec<String>, why: &str| Prompt::Statement {
            project: grant.policy.project.clone(),
            connection_name: profile.name.clone(),
            environment: profile.environment,
            database: database.clone().or_else(|| profile.database.clone()),
            sql: p.sql.clone(),
            reason: why.to_string(),
            destructive,
        };
        let mut confirmed = false;
        if access == Access::Confirm {
            let why = format!("The project policy asks you to confirm {reason}s.");
            if !ask_user(&ctx.peer, &statement(destructive.clone(), &why)).await? {
                return Err(declined());
            }
            confirmed = true;
        }
        let max_rows = p.max_rows.unwrap_or(DEFAULT_ROWS).clamp(1, MAX_ROWS);
        let timeout = Duration::from_secs(
            p.timeout_seconds
                .unwrap_or(DEFAULT_TIMEOUT_S)
                .clamp(1, MAX_TIMEOUT_S),
        );
        let key = SessionKey {
            project: grant.policy.project.clone(),
            connection_id: profile.id.clone(),
            database: database.clone(),
            read_only: read,
        };
        let slot = self.slot(&profile, &key).await?;
        // One call at a time per session, from the statement to the
        // rollback: another call cannot run inside this one's transaction.
        let _busy = slot.busy.lock().await;
        let mut run = self
            .execute(&slot.id, &p.sql, confirmed, max_rows, timeout)
            .await;
        if let Err(Failed::Cmd(CmdError::Session {
            error: SessionError::ConfirmationRequired { statements, .. },
        })) = &run
        {
            let why = "It contains destructive statements, and the connection confirms those.";
            let asked = ask_user(&ctx.peer, &statement(statements.clone(), why)).await;
            if matches!(asked, Ok(true)) {
                run = self
                    .execute(&slot.id, &p.sql, true, max_rows, timeout)
                    .await;
            } else {
                run = Err(Failed::Cmd(asked.err().unwrap_or_else(declined)));
            }
        }
        // Always: a failed script inside `BEGIN` leaves an aborted
        // transaction that holds its locks.
        let (note, healthy) = match &run {
            Err(Failed::TimedOut(_)) => (None, false),
            Err(Failed::Cmd(CmdError::Session {
                error: SessionError::NotFound { .. },
            })) => (None, false),
            _ => self.roll_back_open(&slot.id).await,
        };
        if !healthy {
            self.sessions.discard(&self.services, &key, &slot.id).await;
        }
        let output = run.map_err(Failed::into_error)?;
        Ok(QueryView {
            connection: profile.name.clone(),
            database: database.or(profile.database),
            environment: profile.environment,
            mode: if read { "read-only" } else { "read-write" },
            results: output.results.into_iter().map(view).collect(),
            notices: output
                .notices
                .into_iter()
                .map(|n| format!("{}: {}", n.severity, n.message))
                .collect(),
            elapsed_ms: output.elapsed_ms,
            note,
        })
    }

    /// The session for `key`, opening one when needed.
    async fn slot(
        &self,
        profile: &ConnectionProfile,
        key: &SessionKey,
    ) -> Result<Arc<Slot>, CmdError> {
        let mut open = self.sessions.open.lock().await;
        if let Some(slot) = open.get(key)
            && self.services.sessions.info(&slot.id).is_ok()
        {
            slot.touch();
            return Ok(Arc::clone(slot));
        }
        let mut profile = profile.clone();
        if let Some(database) = &key.database {
            profile.database = Some(database.clone());
        }
        if key.read_only {
            profile.options.read_only = true;
        }
        let info = self
            .services
            .open_profile_session(&profile, None, None, None)
            .await
            .map_err(|error| match error {
                CmdError::SecretRequired { secret } => CmdError::Invalid {
                    message: format!(
                        "Varve has no saved {secret:?} for {}. The user connects to it once in Varve and saves the password; then call again.",
                        profile.name
                    ),
                },
                other => other,
            })?;
        let slot = Arc::new(Slot::new(info.id));
        open.insert(key.clone(), Arc::clone(&slot));
        Ok(slot)
    }

    async fn execute(
        &self,
        session_id: &str,
        sql: &str,
        confirmed: bool,
        max_rows: usize,
        timeout: Duration,
    ) -> Result<ExecOutput, Failed> {
        match tokio::time::timeout(
            timeout,
            self.services
                .execute(session_id, sql, confirmed, Some(max_rows)),
        )
        .await
        {
            Ok(result) => result.map_err(Failed::Cmd),
            Err(_) => {
                if let Err(error) = self.services.cancel(session_id).await {
                    tracing::debug!(%error, "cancelling an MCP statement after its timeout");
                }
                Err(Failed::TimedOut(timeout))
            }
        }
    }

    /// Rolls back a transaction the call left open. Returns a note for the
    /// client, and whether the session can be used again.
    async fn roll_back_open(&self, session_id: &str) -> (Option<String>, bool) {
        match self.services.sessions.in_transaction_now(session_id).await {
            Some(false) => (None, true),
            state => match self
                .services
                .execute(session_id, "ROLLBACK", true, Some(1))
                .await
            {
                Ok(_) if state == Some(true) => (
                    Some("The call left a transaction open; it was rolled back. Commit inside the same call.".into()),
                    true,
                ),
                Ok(_) => (None, true),
                Err(error) => {
                    tracing::warn!(%error, "rolling back after an MCP call failed; closing its session");
                    (None, false)
                }
            },
        }
    }
}

/// How a statement run failed.
enum Failed {
    /// The command failed.
    Cmd(CmdError),
    /// It ran too long and was cancelled.
    TimedOut(Duration),
}

impl Failed {
    fn into_error(self) -> CmdError {
        match self {
            Failed::Cmd(error) => error,
            Failed::TimedOut(timeout) => CmdError::Invalid {
                message: format!(
                    "The statement ran longer than {} seconds and was cancelled; its session was closed, which rolled back what it had not committed.",
                    timeout.as_secs()
                ),
            },
        }
    }
}

/// An open MCP session.
#[derive(Debug)]
struct Slot {
    id: String,
    used: std::sync::Mutex<Instant>,
    busy: tokio::sync::Mutex<()>,
}

impl Slot {
    fn new(id: String) -> Self {
        Self {
            id,
            used: std::sync::Mutex::new(Instant::now()),
            busy: tokio::sync::Mutex::new(()),
        }
    }

    fn touch(&self) {
        if let Ok(mut used) = self.used.lock() {
            *used = Instant::now();
        }
    }

    fn idle_for(&self, now: Instant) -> Duration {
        self.used
            .lock()
            .map_or(Duration::ZERO, |used| now.duration_since(*used))
    }
}

impl McpSessions {
    /// Closes the session of `key` when it is still `id`.
    async fn discard(&self, services: &Services, key: &SessionKey, id: &str) {
        {
            let mut open = self.open.lock().await;
            if open.get(key).is_some_and(|slot| slot.id == id) {
                open.remove(key);
            }
        }
        if let Err(error) = services.close_session(id).await {
            tracing::debug!(%error, "closing an MCP session");
        }
    }

    /// Closes sessions unused for ten minutes and not running anything.
    pub async fn close_idle(&self, services: &Services) {
        let now = Instant::now();
        let stale: Vec<Arc<Slot>> = {
            let mut open = self.open.lock().await;
            let keys: Vec<SessionKey> = open
                .iter()
                .filter(|(_, slot)| slot.idle_for(now) > IDLE && slot.busy.try_lock().is_ok())
                .map(|(key, _)| key.clone())
                .collect();
            keys.iter().filter_map(|key| open.remove(key)).collect()
        };
        for slot in stale {
            if let Err(error) = services.close_session(&slot.id).await {
                tracing::debug!(%error, "closing an idle MCP session");
            }
        }
    }

    /// Closes every session (the server stops).
    pub async fn close_all(&self, services: &Services) {
        let all: Vec<Arc<Slot>> = self
            .open
            .lock()
            .await
            .drain()
            .map(|(_, slot)| slot)
            .collect();
        for slot in all {
            if let Err(error) = services.close_session(&slot.id).await {
                tracing::debug!(%error, "closing an MCP session");
            }
        }
    }
}

fn find_rule<'p>(policy: &'p ProjectPolicy, wanted: &str) -> Result<&'p Rule, CmdError> {
    let wanted = wanted.trim();
    policy
        .rules
        .iter()
        .find(|r| r.connection_id == wanted || r.connection_name == wanted)
        .ok_or_else(|| CmdError::NotFound {
            message: format!(
                "The policy of {} does not name the connection {wanted}. Call get_project_access for the list.",
                policy.project
            ),
        })
}

/// The database to open: the one asked for, or the profile's own; either
/// must be in the rule's list when it has one.
fn pick_database(
    rule: &Rule,
    profile: &ConnectionProfile,
    asked: Option<&str>,
) -> Result<Option<String>, CmdError> {
    let asked = asked.map(str::trim).filter(|d| !d.is_empty());
    let Some(allowed) = &rule.databases else {
        return Ok(asked.map(str::to_string));
    };
    let effective = asked.or(profile.database.as_deref());
    match effective {
        Some(db) if allowed.iter().any(|a| a == db) => Ok(asked.map(str::to_string)),
        Some(db) => Err(CmdError::ReadOnly {
            message: format!(
                "The policy allows the databases {} on {}, not {db}.",
                allowed.join(", "),
                rule.connection_name
            ),
        }),
        None => Err(CmdError::Invalid {
            message: format!(
                "Name the database: the policy allows {} on {}.",
                allowed.join(", "),
                rule.connection_name
            ),
        }),
    }
}

fn view(result: StatementResult) -> ResultView {
    match result {
        StatementResult::Rows {
            columns,
            rows,
            truncated,
        } => ResultView::Rows {
            types: columns.iter().map(|c| c.type_name.clone()).collect(),
            columns: columns.into_iter().map(|c| c.name).collect(),
            rows: rows
                .into_iter()
                .map(|row| row.iter().map(cell).collect())
                .collect(),
            truncated,
        },
        StatementResult::Command { tag, rows_affected } => {
            ResultView::Command { tag, rows_affected }
        }
    }
}

fn cell(value: &Value) -> Option<String> {
    let text = value.to_plain_text()?;
    if text.chars().count() <= MAX_CELL_CHARS {
        return Some(text);
    }
    let mut cut: String = text.chars().take(MAX_CELL_CHARS).collect();
    cut.push_str("… (cut)");
    Some(cut)
}

fn declined() -> CmdError {
    CmdError::Invalid {
        message: "The user did not confirm the statement; it did not run.".into(),
    }
}

/// A request header of the call, as text.
fn header(ctx: &RequestContext<RoleServer>, name: &str) -> Option<String> {
    let parts = ctx.extensions.get::<hyper::http::request::Parts>()?;
    let value = parts.headers.get(name)?;
    let text = String::from_utf8(value.as_bytes().to_vec()).ok()?;
    let text = text.trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}
