//! Project policies: which connections an MCP client working in a project
//! may query, and how.
//!
//! A project (a folder, usually a repository) names its connections in
//! [`POLICY_FILE`]: per connection whether reads and writes are allowed,
//! need a confirmation in Varve's window, or are refused. The client says
//! which project it works in with [`PROJECT_HEADER`]; `varve mcp --project
//! <dir>` sends it.
//!
//! The file grants nothing on its own. It sits in a folder the client can
//! write to, and the client picks the header itself, so a policy only takes
//! effect once the user approved it, answering a question in the client's
//! chat ([`super::ask`], stored as a [`Grant`]). The approval
//! is bound to the canonical folder, the SHA-256 of the file and the
//! connection ids the names resolved to: an edited file, or a name that now
//! points at another connection, asks again. The user lists and revokes
//! approvals in Settings.
//!
//! A policy can never be looser than the profile: writes to a read-only
//! profile are refused, and writes to a production profile always need a
//! confirmation.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use varve_core::Engine;
use varve_records::{ConnectionProfile, Environment, PERSONAL_WORKSPACE};
use varve_store::{Store, StoreError};

use crate::commands::{CmdError, Services};

/// The policy file, relative to the project folder.
pub const POLICY_FILE: &str = ".varve/mcp.json";

/// HTTP header that names the project folder (an absolute path).
pub const PROJECT_HEADER: &str = "x-varve-project";

/// `core_meta` key prefix of approved projects; the canonical folder
/// follows.
const GRANT_PREFIX: &str = "mcp.project:";

/// Largest policy file read.
const MAX_POLICY_BYTES: u64 = 64 * 1024;

/// What a rule lets the client do with one kind of statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Access {
    /// Refused.
    Deny,
    /// Runs after the user confirms it in Varve's window.
    Confirm,
    /// Runs without asking (destructive statements on a profile that
    /// confirms them still ask).
    Allow,
}

/// The policy file as written.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PolicyFile {
    /// A line for the approval dialog.
    #[serde(default)]
    description: Option<String>,
    connections: Vec<RuleFile>,
}

/// One connection in the policy file.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RuleFile {
    /// Connection name as shown in Varve, or its id.
    connection: String,
    /// Databases the client may use; leave out for any.
    #[serde(default)]
    databases: Option<Vec<String>>,
    /// Statements that only read (`SELECT`, `WITH` without writes,
    /// `EXPLAIN`, `SHOW`).
    #[serde(default = "default_read")]
    read: Access,
    /// Everything else: `INSERT`, `UPDATE`, `DELETE`, structure changes.
    #[serde(default = "default_write")]
    write: Access,
}

fn default_read() -> Access {
    Access::Allow
}

fn default_write() -> Access {
    Access::Deny
}

/// A rule after its connection was looked up and the profile's limits
/// applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Rule {
    /// Connection profile id.
    pub connection_id: String,
    /// Its name when the rule was resolved.
    pub connection_name: String,
    /// Its environment when the rule was resolved.
    pub environment: Environment,
    /// Databases the client may use; `None` for any.
    pub databases: Option<Vec<String>>,
    /// Statements that only read.
    pub read: Access,
    /// Everything else.
    pub write: Access,
}

/// A project's policy as the file says now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectPolicy {
    /// Canonical project folder.
    pub project: String,
    /// SHA-256 of the policy file, hex.
    pub hash: String,
    /// The file's description line.
    pub description: Option<String>,
    /// One rule per connection.
    pub rules: Vec<Rule>,
}

/// A policy the user approved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Grant {
    /// The approved policy.
    #[serde(flatten)]
    pub policy: ProjectPolicy,
    /// When the user approved it, in milliseconds since the epoch.
    pub approved_at: i64,
}

impl Grant {
    /// Whether this approval covers `policy` exactly.
    #[must_use]
    pub fn covers(&self, policy: &ProjectPolicy) -> bool {
        self.policy == *policy
    }
}

/// The canonical folder of a project path the client sent.
///
/// # Errors
/// A relative path, or a folder that does not exist.
pub fn canonical_project(raw: &str) -> Result<PathBuf, CmdError> {
    let path = Path::new(raw.trim());
    if !path.is_absolute() {
        return Err(CmdError::Invalid {
            message: format!(
                "The project must be an absolute folder path, not `{raw}`. Start the bridge with `varve mcp --project <folder>`."
            ),
        });
    }
    let canonical = path.canonicalize().map_err(|error| CmdError::NotFound {
        message: format!("The project folder {raw} cannot be opened: {error}."),
    })?;
    if !canonical.is_dir() {
        return Err(CmdError::Invalid {
            message: format!("The project {raw} is not a folder."),
        });
    }
    Ok(canonical)
}

/// Reads and resolves the policy of `project` (a canonical folder).
///
/// # Errors
/// A missing or invalid file, or a connection it names that does not exist,
/// is ambiguous, or cannot be queried.
pub fn read_policy(services: &Services, project: &Path) -> Result<ProjectPolicy, CmdError> {
    let path = project.join(POLICY_FILE);
    let not_found = || CmdError::NotFound {
        message: format!(
            "{} has no {POLICY_FILE}. Add one that names the connections this project may query.",
            project.display()
        ),
    };
    let meta = std::fs::metadata(&path).map_err(|_| not_found())?;
    if !meta.is_file() {
        return Err(not_found());
    }
    if meta.len() > MAX_POLICY_BYTES {
        return Err(CmdError::Invalid {
            message: format!("{POLICY_FILE} is larger than 64 KiB."),
        });
    }
    let bytes = std::fs::read(&path).map_err(|_| not_found())?;
    let hash = hex(&Sha256::digest(&bytes));
    let file: PolicyFile = serde_json::from_slice(&bytes).map_err(|error| CmdError::Invalid {
        message: format!("{POLICY_FILE} is not a valid policy: {error}."),
    })?;
    let profiles = services.records.connections(PERSONAL_WORKSPACE)?;
    let mut rules: Vec<Rule> = Vec::with_capacity(file.connections.len());
    for entry in file.connections {
        let profile = find_profile(&profiles, &entry.connection)?;
        if rules.iter().any(|r| r.connection_id == profile.id) {
            return Err(CmdError::Invalid {
                message: format!("{POLICY_FILE} names the connection {} twice.", profile.name),
            });
        }
        rules.push(resolve(profile, entry)?);
    }
    Ok(ProjectPolicy {
        project: project.to_string_lossy().into_owned(),
        hash,
        description: file
            .description
            .map(|d| d.trim().to_string())
            .filter(|d| !d.is_empty()),
        rules,
    })
}

/// The profile a policy names, by id or by exact name.
fn find_profile<'p>(
    profiles: &'p [ConnectionProfile],
    wanted: &str,
) -> Result<&'p ConnectionProfile, CmdError> {
    let wanted = wanted.trim();
    if let Some(profile) = profiles.iter().find(|p| p.id == wanted) {
        return Ok(profile);
    }
    let mut named = profiles.iter().filter(|p| p.name == wanted);
    match (named.next(), named.next()) {
        (Some(profile), None) => Ok(profile),
        (Some(_), Some(_)) => Err(CmdError::Invalid {
            message: format!(
                "More than one connection is called {wanted}. Name it by id in {POLICY_FILE}, or rename one in Varve."
            ),
        }),
        (None, _) => Err(CmdError::NotFound {
            message: format!(
                "{POLICY_FILE} names the connection {wanted}, which Varve does not have."
            ),
        }),
    }
}

/// A rule with the profile's limits applied: no writes on a read-only
/// profile, and writes to production always confirmed.
fn resolve(profile: &ConnectionProfile, entry: RuleFile) -> Result<Rule, CmdError> {
    if profile.engine == Engine::Redis {
        return Err(CmdError::Invalid {
            message: format!(
                "{} is a Redis connection; MCP queries support PostgreSQL, MySQL and MariaDB.",
                profile.name
            ),
        });
    }
    let mut write = entry.write;
    if profile.options.read_only {
        write = Access::Deny;
    } else if profile.environment == Environment::Production {
        write = write.min(Access::Confirm);
    }
    let databases = entry.databases.map(|list| {
        let mut list: Vec<String> = list
            .into_iter()
            .map(|d| d.trim().to_string())
            .filter(|d| !d.is_empty())
            .collect();
        list.dedup();
        list
    });
    Ok(Rule {
        connection_id: profile.id.clone(),
        connection_name: profile.name.clone(),
        environment: profile.environment,
        databases,
        read: entry.read,
        write,
    })
}

/// The approval of `project`, if any.
///
/// # Errors
/// Storage errors.
pub fn load_grant(store: &Store, project: &str) -> Result<Option<Grant>, StoreError> {
    let key = format!("{GRANT_PREFIX}{project}");
    store.with_conn(|c| {
        let mut stmt = c.prepare("SELECT value FROM core_meta WHERE key = ?1")?;
        let mut rows = stmt.query([&key])?;
        Ok(match rows.next()? {
            // A row that does not parse is no approval: the user is asked.
            Some(row) => serde_json::from_str(&row.get::<_, String>(0)?).ok(),
            None => None,
        })
    })
}

/// Stores the approval of a policy, replacing an earlier one.
///
/// # Errors
/// Storage errors.
pub fn save_grant(store: &Store, grant: &Grant) -> Result<(), CmdError> {
    let key = format!("{GRANT_PREFIX}{}", grant.policy.project);
    let value = serde_json::to_string(grant).map_err(|error| CmdError::Internal {
        message: error.to_string(),
    })?;
    store.with_conn(|c| {
        c.execute(
            "INSERT INTO core_meta (key, value) VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            [&key, &value],
        )?;
        Ok(())
    })?;
    Ok(())
}

/// Every approved project, by folder.
///
/// # Errors
/// Storage errors.
pub fn list_grants(store: &Store) -> Result<Vec<Grant>, StoreError> {
    store.with_conn(|c| {
        let mut stmt = c.prepare(
            "SELECT value FROM core_meta WHERE substr(key, 1, length(?1)) = ?1 ORDER BY key",
        )?;
        let rows = stmt.query_map([GRANT_PREFIX], |row| row.get::<_, String>(0))?;
        let mut grants = Vec::new();
        for row in rows {
            if let Ok(grant) = serde_json::from_str::<Grant>(&row?) {
                grants.push(grant);
            }
        }
        Ok(grants)
    })
}

/// Removes the approval of `project`. Returns whether there was one.
///
/// # Errors
/// Storage errors.
pub fn revoke_grant(store: &Store, project: &str) -> Result<bool, StoreError> {
    let key = format!("{GRANT_PREFIX}{project}");
    store.with_conn(|c| Ok(c.execute("DELETE FROM core_meta WHERE key = ?1", [&key])? > 0))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(json: &str) -> RuleFile {
        serde_json::from_str(json).unwrap_or_else(|e| panic!("{e}"))
    }

    fn profile(environment: Environment, read_only: bool) -> ConnectionProfile {
        let mut profile: ConnectionProfile = serde_json::from_value(serde_json::json!({
            "id": "c1", "workspaceId": "personal", "folderId": null, "name": "Prod",
            "engine": "postgres", "host": "db", "port": 5432, "database": null,
            "username": "u", "environment": "development", "color": null,
            "tls": { "mode": "prefer", "caPath": null, "clientCertPath": null, "clientKeyPath": null },
            "ssh": { "enabled": false, "host": "", "port": 22, "username": "", "auth": "password", "keyPath": null },
            "options": { "readOnly": false, "confirmDestructive": true, "statementTimeoutMs": null,
                         "keepaliveS": null, "initSql": null, "showSystemObjects": false, "redisDb": 0 },
            "savedSecrets": [], "sortOrder": 0, "version": 1, "createdAt": 0, "updatedAt": 0
        }))
        .unwrap_or_else(|e| panic!("{e}"));
        profile.environment = environment;
        profile.options.read_only = read_only;
        profile
    }

    #[test]
    fn defaults_read_allow_and_write_deny() {
        let rule = resolve(
            &profile(Environment::Development, false),
            entry(r#"{"connection":"Prod"}"#),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!((rule.read, rule.write), (Access::Allow, Access::Deny));
    }

    #[test]
    fn production_writes_always_confirm() {
        let rule = resolve(
            &profile(Environment::Production, false),
            entry(r#"{"connection":"Prod","write":"allow"}"#),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(rule.write, Access::Confirm);
    }

    #[test]
    fn read_only_profiles_refuse_writes() {
        let rule = resolve(
            &profile(Environment::Development, true),
            entry(r#"{"connection":"Prod","write":"allow"}"#),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(rule.write, Access::Deny);
    }

    #[test]
    fn unknown_fields_are_refused() {
        assert!(
            serde_json::from_str::<RuleFile>(r#"{"connection":"x","writes":"allow"}"#).is_err()
        );
    }

    #[test]
    fn names_must_be_unique() {
        let a = profile(Environment::Development, false);
        let mut b = a.clone();
        b.id = "c2".into();
        let profiles = [a, b];
        assert!(find_profile(&profiles, "Prod").is_err());
        assert!(find_profile(&profiles, "c2").is_ok());
    }
}
