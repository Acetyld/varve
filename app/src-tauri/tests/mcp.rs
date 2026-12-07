//! The local MCP server end to end: a real rmcp client over Streamable
//! HTTP, and over the stdio bridge, against the server on a free loopback
//! port. No database servers needed.
//!
//! ```sh
//! cargo test -p varve-app --test mcp
//! ```

use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::service::RunningService;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{RoleClient, ServiceExt};
use serde_json::{Value, json};
use varve_app::commands::{CmdError, Services};
use varve_app::mcp::server::{self, RunningServer};
use varve_app::mcp::{self, McpController, McpHost, TokenCell};
use varve_app::settings::McpSettings;
use varve_records::SecretKindName;
use varve_secrets::{MemoryStore, SecretKey, SecretKind};

type TestResult = Result<(), Box<dyn std::error::Error>>;
type Client = RunningService<RoleClient, ()>;

/// Records what the tools tell the window, and plays an updater.
#[derive(Default)]
struct FakeHost {
    records_changed: AtomicUsize,
    settings_changed: AtomicUsize,
    /// `None`: this build does not update itself.
    auto_check: Mutex<Option<bool>>,
}

#[async_trait]
impl McpHost for FakeHost {
    fn records_changed(&self) {
        self.records_changed.fetch_add(1, Ordering::SeqCst);
    }

    fn settings_changed(&self) {
        self.settings_changed.fetch_add(1, Ordering::SeqCst);
    }

    async fn update_auto_check(&self) -> Result<Option<bool>, CmdError> {
        Ok(*self.auto_check.lock().map_err(|_| internal())?)
    }

    async fn set_update_auto_check(&self, auto_check: bool) -> Result<(), CmdError> {
        let mut current = self.auto_check.lock().map_err(|_| internal())?;
        if current.is_none() {
            return Err(internal());
        }
        *current = Some(auto_check);
        Ok(())
    }
}

fn internal() -> CmdError {
    CmdError::Internal {
        message: "fake updater".into(),
    }
}

struct Fixture {
    services: Arc<Services>,
    host: Arc<FakeHost>,
    /// The person answering questions in the chat of project clients.
    user: Arc<ChatUser>,
    dir: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn fixture(name: &str) -> Result<Fixture, Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!("varve-mcp-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let extensions = varve_app::build_host(&[])?;
    let store = Arc::new(varve_app::open_store(&dir, &extensions)?);
    let services =
        varve_app::build_services(store, &dir, &extensions, Arc::new(MemoryStore::default()))?;
    Ok(Fixture {
        services,
        host: Arc::new(FakeHost::default()),
        user: Arc::new(ChatUser::default()),
        dir,
    })
}

impl Fixture {
    /// A server on a free port with a new token.
    async fn serve(&self) -> Result<(RunningServer, String), Box<dyn std::error::Error>> {
        let token = mcp::write_new_token(&self.dir)?;
        let running = server::start(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            Arc::clone(&self.services),
            Arc::clone(&self.host) as Arc<dyn McpHost>,
            Arc::new(TokenCell::new(token.clone())),
            &self.dir,
        )
        .await?;
        Ok((running, token))
    }
}

async fn client(url: &str, token: &str) -> Result<Client, Box<dyn std::error::Error>> {
    let transport = StreamableHttpClientTransport::with_client(
        mcp::http_client()?,
        StreamableHttpClientTransportConfig::with_uri(url.to_string())
            .auth_header(token.to_string()),
    );
    Ok(().serve(transport).await?)
}

/// Calls a tool and returns its result.
async fn call<H: rmcp::ClientHandler>(
    client: &RunningService<RoleClient, H>,
    name: &'static str,
    arguments: Value,
) -> Result<CallToolResult, Box<dyn std::error::Error>> {
    let Value::Object(arguments) = arguments else {
        return Err("arguments must be an object".into());
    };
    Ok(client
        .peer()
        .call_tool(CallToolRequestParams::new(name).with_arguments(arguments))
        .await?)
}

/// Calls a tool that must succeed and returns its JSON.
async fn ok<H: rmcp::ClientHandler>(
    client: &RunningService<RoleClient, H>,
    name: &'static str,
    arguments: Value,
) -> Result<Value, Box<dyn std::error::Error>> {
    let result = call(client, name, arguments).await?;
    if result.is_error == Some(true) {
        return Err(format!("{name} failed: {}", text(&result)).into());
    }
    let body: Value = serde_json::from_str(&text(&result))?;
    if let Some(structured) = &result.structured_content {
        assert_eq!(
            structured, &body,
            "{name}: structured content and text differ"
        );
    }
    Ok(body)
}

/// Calls a tool that must fail and returns its error text.
async fn fails<H: rmcp::ClientHandler>(
    client: &RunningService<RoleClient, H>,
    name: &'static str,
    arguments: Value,
) -> Result<String, Box<dyn std::error::Error>> {
    let result = call(client, name, arguments).await?;
    if result.is_error != Some(true) {
        return Err(format!("{name} succeeded: {}", text(&result)).into());
    }
    Ok(text(&result))
}

fn text(result: &CallToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| block.as_text().map(|t| t.text.clone()))
        .collect::<Vec<_>>()
        .join("\n")
}

fn id(value: &Value) -> Result<String, Box<dyn std::error::Error>> {
    Ok(value["id"].as_str().ok_or("no id")?.to_string())
}

#[tokio::test]
async fn lists_every_tool_with_hints() -> TestResult {
    let f = fixture("list")?;
    let (running, token) = f.serve().await?;
    let client = client(&running.url(), &token).await?;
    let tools = client.peer().list_all_tools().await?;
    let mut names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "create_connection",
            "create_folder",
            "create_saved_query",
            "delete_connection",
            "delete_folder",
            "delete_saved_query",
            "duplicate_connection",
            "forget_cached_secrets",
            "get_connection",
            "get_folder",
            "get_project_access",
            "get_saved_query",
            "get_settings",
            "get_workspace",
            "move_connection",
            "move_folder",
            "reorder",
            "run_query",
            "update_connection",
            "update_folder",
            "update_saved_query",
            "update_settings",
        ]
    );
    let hint = |name: &str| {
        tools
            .iter()
            .find(|t| t.name == name)
            .and_then(|t| t.annotations.clone())
    };
    assert_eq!(
        hint("get_workspace").and_then(|a| a.read_only_hint),
        Some(true)
    );
    assert_eq!(
        hint("delete_connection").and_then(|a| a.destructive_hint),
        Some(true)
    );
    assert_eq!(
        hint("update_settings").and_then(|a| a.destructive_hint),
        Some(true),
        "it can delete events"
    );
    let info = client.peer_info().ok_or("no server info")?;
    assert_eq!(
        info.server_info.as_ref().map(|s| s.name.as_str()),
        Some("varve")
    );
    assert!(
        info.instructions
            .as_deref()
            .is_some_and(|i| i.contains("keychain"))
    );
    client.cancel().await?;
    running.stop().await;
    Ok(())
}

#[tokio::test]
async fn folders_round_trip_and_the_window_hears_of_it() -> TestResult {
    let f = fixture("folders")?;
    let (running, token) = f.serve().await?;
    let client = client(&running.url(), &token).await?;

    let parent = ok(&client, "create_folder", json!({ "name": "Clients" })).await?;
    let child = ok(
        &client,
        "create_folder",
        json!({ "name": "Acme", "color": "red" }),
    )
    .await?;
    let moved = ok(
        &client,
        "move_folder",
        json!({ "id": id(&child)?, "parentId": id(&parent)? }),
    )
    .await?;
    assert_eq!(moved["parentId"], parent["id"]);
    let renamed = ok(
        &client,
        "update_folder",
        json!({ "id": id(&child)?, "name": "Acme BV" }),
    )
    .await?;
    assert_eq!(renamed["name"], "Acme BV");
    assert_eq!(renamed["color"], "red", "a left-out color stays");
    let cleared = ok(
        &client,
        "update_folder",
        json!({ "id": id(&child)?, "color": null }),
    )
    .await?;
    assert_eq!(cleared["color"], Value::Null);
    assert_eq!(cleared["name"], "Acme BV");

    let folder = ok(&client, "get_folder", json!({ "id": id(&parent)? })).await?;
    assert_eq!(folder["contents"]["folders"], 1);

    ok(
        &client,
        "delete_folder",
        json!({ "id": id(&parent)?, "mode": "move_contents_to_parent" }),
    )
    .await?;
    let workspace = ok(&client, "get_workspace", json!({})).await?;
    let folders = workspace["folders"].as_array().ok_or("no folders")?;
    assert_eq!(folders.len(), 1);
    assert_eq!(folders[0]["parentId"], Value::Null, "the child moved up");

    assert_eq!(f.host.records_changed.load(Ordering::SeqCst), 6);
    client.cancel().await?;
    running.stop().await;
    Ok(())
}

#[tokio::test]
async fn a_new_host_drops_the_saved_password_as_in_the_ui() -> TestResult {
    let f = fixture("secrets")?;
    let (running, token) = f.serve().await?;
    let client = client(&running.url(), &token).await?;

    let created = ok(
        &client,
        "create_connection",
        json!({ "connection": {
            "name": "Shop",
            "engine": "postgres",
            "host": "db.internal",
            "username": "shop",
            "environment": "production",
            "options": { "readOnly": true }
        }}),
    )
    .await?;
    assert_eq!(created["port"], 5432, "the engine default");
    assert_eq!(created["options"]["readOnly"], true);
    assert_eq!(
        created["options"]["confirmDestructive"], true,
        "defaults fill the rest"
    );
    let profile_id = id(&created)?;

    let password = serde_json::from_value(json!("s3cret"))?;
    f.services
        .save_secret(&profile_id, SecretKindName::DbPassword, password)?;
    let key = SecretKey::new(profile_id.clone(), SecretKind::DbPassword)?;
    assert!(f.services.secrets.get(&key)?.is_some());

    // A rename keeps the password: same server, same account.
    let renamed = ok(
        &client,
        "update_connection",
        json!({ "id": profile_id, "changes": { "name": "Shop (live)", "options": { "statementTimeoutMs": 30000 } } }),
    )
    .await?;
    assert_eq!(renamed["savedSecrets"], json!(["db_password"]));
    assert_eq!(renamed["options"]["statementTimeoutMs"], 30000);
    assert_eq!(renamed["options"]["readOnly"], true, "nested fields merge");

    // Another host: the password must not follow the profile there.
    let moved = ok(
        &client,
        "update_connection",
        json!({ "id": profile_id, "changes": { "host": "attacker.example" } }),
    )
    .await?;
    assert_eq!(moved["host"], "attacker.example");
    assert_eq!(moved["savedSecrets"], json!([]));
    assert!(
        f.services.secrets.get(&key)?.is_none(),
        "the old server's password left the keychain"
    );

    client.cancel().await?;
    running.stop().await;
    Ok(())
}

#[tokio::test]
async fn bad_input_is_refused_with_a_reason() -> TestResult {
    let f = fixture("refused")?;
    let (running, token) = f.serve().await?;
    let client = client(&running.url(), &token).await?;

    let typo = fails(
        &client,
        "create_connection",
        json!({ "connection": { "name": "X", "engine": "postgres", "host": "h", "options": { "readonly": true } } }),
    )
    .await?;
    assert!(typo.contains("options.readonly"), "{typo}");

    let engine = fails(
        &client,
        "create_connection",
        json!({ "connection": { "name": "X", "engine": "oracle", "host": "h" } }),
    )
    .await?;
    assert!(engine.contains("oracle"), "{engine}");

    let created = ok(
        &client,
        "create_connection",
        json!({ "connection": { "name": "X", "engine": "redis", "host": "h" } }),
    )
    .await?;
    let unknown = fails(
        &client,
        "update_connection",
        json!({ "id": id(&created)?, "changes": { "password": "nope" } }),
    )
    .await?;
    assert!(unknown.contains("`password`"), "{unknown}");
    let required = fails(
        &client,
        "update_connection",
        json!({ "id": id(&created)?, "changes": { "name": null } }),
    )
    .await?;
    assert!(required.contains("name"), "{required}");
    let production = fails(
        &client,
        "update_connection",
        json!({ "id": id(&created)?, "changes": { "environment": null } }),
    )
    .await?;
    assert!(
        production.contains("`environment` cannot be null"),
        "{production}"
    );
    let nested = fails(
        &client,
        "update_connection",
        json!({ "id": id(&created)?, "changes": { "options": { "confirmDestructive": null } } }),
    )
    .await?;
    assert!(nested.contains("`options.confirmDestructive`"), "{nested}");
    let custom_port = ok(
        &client,
        "update_connection",
        json!({ "id": id(&created)?, "changes": { "port": 6380 } }),
    )
    .await?;
    assert_eq!(custom_port["port"], 6380);
    let default_port = ok(
        &client,
        "update_connection",
        json!({ "id": id(&created)?, "changes": { "port": null } }),
    )
    .await?;
    assert_eq!(
        default_port["port"], 6379,
        "null port means the engine default"
    );

    let missing = fails(
        &client,
        "get_connection",
        json!({ "id": "0190e7d2-0000-7000-8000-000000000000" }),
    )
    .await?;
    assert!(missing.contains("notFound"), "{missing}");

    client.cancel().await?;
    running.stop().await;
    Ok(())
}

#[tokio::test]
async fn init_sql_and_looser_safety_options_are_left_to_the_user() -> TestResult {
    let f = fixture("safety")?;
    let (running, token) = f.serve().await?;
    let client = client(&running.url(), &token).await?;

    let planted = fails(
        &client,
        "create_connection",
        json!({ "connection": { "name": "X", "engine": "postgres", "host": "h", "options": { "initSql": "DROP TABLE orders" } } }),
    )
    .await?;
    assert!(planted.contains("Init SQL"), "{planted}");
    let unconfirmed = fails(
        &client,
        "create_connection",
        json!({ "connection": { "name": "X", "engine": "postgres", "host": "h", "options": { "confirmDestructive": false } } }),
    )
    .await?;
    assert!(unconfirmed.contains("stricter"), "{unconfirmed}");

    let created = ok(
        &client,
        "create_connection",
        json!({ "connection": { "name": "Live", "engine": "postgres", "host": "h", "environment": "staging", "options": { "readOnly": true } } }),
    )
    .await?;
    let profile_id = id(&created)?;
    for changes in [
        json!({ "options": { "initSql": "DROP TABLE orders" } }),
        json!({ "options": { "readOnly": false } }),
        json!({ "options": { "confirmDestructive": false } }),
        json!({ "environment": "development" }),
        json!({ "environment": "production", "options": { "readOnly": false } }),
    ] {
        let refused = fails(
            &client,
            "update_connection",
            json!({ "id": profile_id, "changes": changes }),
        )
        .await?;
        assert!(refused.contains("in Varve"), "{changes}: {refused}");
    }
    let unchanged = ok(&client, "get_connection", json!({ "id": profile_id })).await?;
    assert_eq!(unchanged["environment"], "staging");
    assert_eq!(unchanged["options"]["readOnly"], true);
    assert_eq!(unchanged["options"]["initSql"], Value::Null);

    // Stricter is fine.
    let stricter = ok(
        &client,
        "update_connection",
        json!({ "id": profile_id, "changes": { "environment": "production" } }),
    )
    .await?;
    assert_eq!(stricter["environment"], "production");

    // Init SQL the user set in Varve stays, and other fields still change.
    let input: varve_records::ConnectionInput = serde_json::from_value(json!({
        "name": "Live", "engine": "postgres", "host": "h", "environment": "production",
        "options": { "readOnly": true, "initSql": "SET search_path = app" }
    }))?;
    f.services.update_connection(&profile_id, &input).await?;
    let renamed = ok(
        &client,
        "update_connection",
        json!({ "id": profile_id, "changes": { "name": "Live (eu)" } }),
    )
    .await?;
    assert_eq!(renamed["options"]["initSql"], "SET search_path = app");
    let cleared = fails(
        &client,
        "update_connection",
        json!({ "id": profile_id, "changes": { "options": { "initSql": null } } }),
    )
    .await?;
    assert!(cleared.contains("Init SQL"), "{cleared}");

    client.cancel().await?;
    running.stop().await;
    Ok(())
}

#[tokio::test]
async fn a_move_without_its_target_is_refused() -> TestResult {
    let f = fixture("move-target")?;
    let (running, token) = f.serve().await?;
    let client = client(&running.url(), &token).await?;

    let parent = ok(&client, "create_folder", json!({ "name": "Clients" })).await?;
    let child = ok(
        &client,
        "create_folder",
        json!({ "name": "Acme", "parentId": id(&parent)? }),
    )
    .await?;
    // Left out: the tool answers, and says which field it needs.
    let missing = fails(&client, "move_folder", json!({ "id": id(&child)? })).await?;
    assert!(missing.contains("invalid"), "{missing}");
    assert!(missing.contains("`parentId`"), "{missing}");
    assert!(missing.contains("top level"), "{missing}");
    // A misspelt target is an unknown field: refused before the tool runs
    // (invalid parameters) or by the tool.
    let misspelt = json!({ "id": id(&child)?, "parent_id": null });
    let refused = match call(&client, "move_folder", misspelt.clone()).await {
        Err(_) => true,
        Ok(result) => result.is_error == Some(true),
    };
    assert!(refused, "{misspelt}");
    // The schema still lists the target as required.
    let tools = client.peer().list_all_tools().await?;
    for (tool, field) in [("move_folder", "parentId"), ("move_connection", "folderId")] {
        let schema = tools
            .iter()
            .find(|t| t.name == tool)
            .map(|t| Value::Object((*t.input_schema).clone()))
            .ok_or("the move tool is not listed")?;
        let required = schema["required"].as_array().cloned().unwrap_or_default();
        assert!(required.contains(&json!(field)), "{tool}: {schema}");
        assert!(required.contains(&json!("id")), "{tool}: {schema}");
        // `null` (the top level) is a value the schema allows, and no
        // default suggests the field may be left out.
        let target = &schema["properties"][field];
        assert_eq!(
            target["type"],
            json!(["string", "null"]),
            "{tool}: {schema}"
        );
        assert_eq!(target.get("default"), None, "{tool}: {schema}");
    }
    let folder = ok(&client, "get_folder", json!({ "id": id(&child)? })).await?;
    assert_eq!(
        folder["folder"]["parentId"], parent["id"],
        "it did not move"
    );
    let top = ok(
        &client,
        "move_folder",
        json!({ "id": id(&child)?, "parentId": null }),
    )
    .await?;
    assert_eq!(top["parentId"], Value::Null);

    // The same for a connection.
    let conn = ok(
        &client,
        "create_connection",
        json!({ "connection": { "name": "Cache", "engine": "redis", "host": "localhost" } }),
    )
    .await?;
    ok(
        &client,
        "move_connection",
        json!({ "id": id(&conn)?, "folderId": id(&parent)? }),
    )
    .await?;
    let missing = fails(&client, "move_connection", json!({ "id": id(&conn)? })).await?;
    assert!(missing.contains("`folderId`"), "{missing}");
    let kept = ok(&client, "get_connection", json!({ "id": id(&conn)? })).await?;
    assert_eq!(kept["folderId"], parent["id"], "it did not move");

    client.cancel().await?;
    running.stop().await;
    Ok(())
}

#[tokio::test]
async fn idle_connections_cannot_use_up_the_server() -> TestResult {
    let f = fixture("conn-cap")?;
    let (running, token) = f.serve().await?;
    let mut idle = Vec::new();
    for _ in 0..server::MAX_CONNECTIONS {
        idle.push(tokio::net::TcpStream::connect(running.addr()).await?);
    }
    // One more is closed at once, without a request.
    let extra = tokio::net::TcpStream::connect(running.addr()).await?;
    let closed = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let mut buf = [0_u8; 1];
        loop {
            if extra.readable().await.is_err() {
                return true;
            }
            match extra.try_read(&mut buf) {
                Ok(read) => return read == 0,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => return true,
            }
        }
    })
    .await?;
    assert!(closed, "the connection over the limit stayed open");
    // The silent ones go; then clients get in again.
    drop(idle);
    let mut served = false;
    for _ in 0..50 {
        if let Ok(client) = client(&running.url(), &token).await {
            ok(&client, "get_workspace", json!({})).await?;
            client.cancel().await?;
            served = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(served, "no client got in after the idle connections closed");
    running.stop().await;
    Ok(())
}

#[tokio::test]
async fn connections_and_queries_move_copy_and_go() -> TestResult {
    let f = fixture("crud")?;
    let (running, token) = f.serve().await?;
    let client = client(&running.url(), &token).await?;

    let folder = ok(&client, "create_folder", json!({ "name": "Work" })).await?;
    let conn = ok(
        &client,
        "create_connection",
        json!({ "connection": { "name": "Cache", "engine": "redis", "host": "localhost" } }),
    )
    .await?;
    let conn_id = id(&conn)?;
    let moved = ok(
        &client,
        "move_connection",
        json!({ "id": conn_id, "folderId": id(&folder)? }),
    )
    .await?;
    assert_eq!(moved["folderId"], folder["id"]);
    let copy = ok(&client, "duplicate_connection", json!({ "id": conn_id })).await?;
    assert_ne!(copy["id"], conn["id"]);

    let query = ok(
        &client,
        "create_saved_query",
        json!({ "query": { "name": "Keys", "sql": "SCAN 0", "connectionId": conn_id, "tags": ["ops"] } }),
    )
    .await?;
    let query_id = id(&query)?;
    let edited = ok(
        &client,
        "update_saved_query",
        json!({ "id": query_id, "changes": { "sql": "SCAN 0 COUNT 100" } }),
    )
    .await?;
    assert_eq!(edited["sql"], "SCAN 0 COUNT 100");
    assert_eq!(edited["tags"], json!(["ops"]));
    let fetched = ok(&client, "get_saved_query", json!({ "id": query_id })).await?;
    assert_eq!(fetched["name"], "Keys");

    ok(
        &client,
        "reorder",
        json!({ "kind": "connections", "ids": [id(&copy)?] }),
    )
    .await?;
    ok(&client, "delete_saved_query", json!({ "id": query_id })).await?;
    ok(&client, "delete_connection", json!({ "id": conn_id })).await?;
    ok(
        &client,
        "delete_folder",
        json!({ "id": id(&folder)?, "mode": "delete_contents" }),
    )
    .await?;
    let workspace = ok(&client, "get_workspace", json!({})).await?;
    assert_eq!(workspace["connections"], json!([]));
    assert_eq!(workspace["queries"], json!([]));
    assert_eq!(workspace["folders"], json!([]));

    client.cancel().await?;
    running.stop().await;
    Ok(())
}

#[tokio::test]
async fn settings_read_and_change() -> TestResult {
    let f = fixture("settings")?;
    let (running, token) = f.serve().await?;
    let client = client(&running.url(), &token).await?;

    let before = ok(&client, "get_settings", json!({})).await?;
    assert_eq!(
        before,
        json!({
            "activity": { "textLevel": "normalized", "retentionDays": null },
            "rememberSecretsForSession": true,
            "autoCheckUpdates": null
        })
    );
    let refused = fails(
        &client,
        "update_settings",
        json!({ "autoCheckUpdates": true }),
    )
    .await?;
    assert!(refused.contains("does not update itself"), "{refused}");

    *f.host.auto_check.lock().map_err(|_| "poisoned")? = Some(false);
    let after = ok(
        &client,
        "update_settings",
        json!({
            "activity": { "textLevel": "full", "retentionDays": 30 },
            "rememberSecretsForSession": false,
            "autoCheckUpdates": true
        }),
    )
    .await?;
    assert_eq!(
        after,
        json!({
            "activity": { "textLevel": "full", "retentionDays": 30 },
            "rememberSecretsForSession": false,
            "autoCheckUpdates": true
        })
    );
    assert!(!f.services.secret_settings()?.remember_for_session);

    let forever = ok(
        &client,
        "update_settings",
        json!({ "activity": { "retentionDays": null } }),
    )
    .await?;
    assert_eq!(
        forever["activity"],
        json!({ "textLevel": "full", "retentionDays": null })
    );
    let invalid = fails(
        &client,
        "update_settings",
        json!({ "activity": { "retentionDays": 0 } }),
    )
    .await?;
    assert!(invalid.contains("36500"), "{invalid}");

    let forgotten = ok(&client, "forget_cached_secrets", json!({})).await?;
    assert_eq!(forgotten, json!({ "forgotten": 0 }));
    assert!(f.host.settings_changed.load(Ordering::SeqCst) >= 3);

    client.cancel().await?;
    running.stop().await;
    Ok(())
}

const INIT: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"curl","version":"1"}}}"#;

async fn post(
    url: &str,
    headers: &[(&str, &str)],
) -> Result<reqwest::StatusCode, Box<dyn std::error::Error>> {
    let mut request = reqwest::Client::new()
        .post(url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(INIT);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    Ok(request.send().await?.status())
}

#[tokio::test]
async fn only_the_token_holder_without_a_browser_origin_gets_in() -> TestResult {
    let f = fixture("auth")?;
    let (running, token) = f.serve().await?;
    let url = running.url();
    let bearer = format!("Bearer {token}");

    assert_eq!(post(&url, &[]).await?, 401);
    assert_eq!(post(&url, &[("authorization", "Bearer nope")]).await?, 401);
    assert_eq!(
        post(&url, &[("authorization", &token)]).await?,
        401,
        "without the scheme"
    );
    assert_eq!(
        post(
            &url,
            &[
                ("authorization", &bearer),
                ("origin", "https://evil.example")
            ]
        )
        .await?,
        403
    );
    assert_eq!(
        post(
            &url,
            &[("authorization", &bearer), ("host", "evil.example")]
        )
        .await?,
        403,
        "DNS rebinding"
    );
    let elsewhere = url.replace("/mcp", "/other");
    assert_eq!(post(&elsewhere, &[("authorization", &bearer)]).await?, 404);
    assert_eq!(post(&url, &[("authorization", &bearer)]).await?, 200);
    let lowercase = format!("bearer {token}");
    assert_eq!(
        post(&url, &[("authorization", &lowercase)]).await?,
        200,
        "the scheme is case-insensitive"
    );
    let identity = url.replace(
        "/mcp",
        "/mcp/identity?nonce=00000000000000000000000000000000",
    );
    let rebound = reqwest::Client::new()
        .get(&identity)
        .header("host", "evil.example")
        .send()
        .await?;
    assert_eq!(rebound.status(), 403, "every path checks the Host");

    running.stop().await;
    Ok(())
}

#[tokio::test]
async fn the_stdio_bridge_forwards_to_the_running_app() -> TestResult {
    let f = fixture("bridge")?;
    let (running, _token) = f.serve().await?;
    let (bridge_side, client_side) = tokio::io::duplex(64 * 1024);
    let dir = f.dir.clone();
    let bridge = tokio::spawn(async move {
        mcp::bridge::serve(bridge_side, dir)
            .await
            .map_err(|e| e.to_string())
    });
    let client: Client = ().serve(client_side).await?;

    assert_eq!(client.peer().list_all_tools().await?.len(), 22);
    let folder = ok(&client, "create_folder", json!({ "name": "Via stdio" })).await?;
    assert_eq!(folder["name"], "Via stdio");
    assert_eq!(
        f.services.tree()?.folders.len(),
        1,
        "the change reached the app"
    );

    // The app restarts: the bridge connects again on the next call.
    running.stop().await;
    let not_running = call(&client, "get_workspace", json!({})).await;
    assert!(
        not_running
            .as_ref()
            .err()
            .is_some_and(|e| e.to_string().contains("not running")),
        "{not_running:?}"
    );
    let (again, _token) = f.serve().await?;
    let workspace = ok(&client, "get_workspace", json!({})).await?;
    assert_eq!(workspace["folders"][0]["name"], "Via stdio");

    client.cancel().await?;
    bridge.await??;
    again.stop().await;
    Ok(())
}

/// A port nothing listens on right now.
fn free_port() -> Result<u16, std::io::Error> {
    Ok(std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?
        .local_addr()?
        .port())
}

#[tokio::test]
async fn the_controller_starts_moves_rotates_and_stops() -> TestResult {
    let f = fixture("controller")?;
    let controller = McpController::new(
        Arc::clone(&f.services),
        Arc::clone(&f.host) as Arc<dyn McpHost>,
        f.dir.clone(),
    );
    let off = controller.start_from_settings().await;
    assert_eq!(off.settings, McpSettings::default());
    assert_eq!(off.url, None);
    assert!(off.bridge_command.last().is_some_and(|arg| arg == "mcp"));

    let port = free_port()?;
    let on = controller
        .set_settings(McpSettings {
            enabled: true,
            port,
            queries: false,
        })
        .await?;
    assert_eq!(on.error, None);
    assert_eq!(
        on.url.as_deref(),
        Some(format!("http://127.0.0.1:{port}/mcp").as_str())
    );
    let token = mcp::read_token(&f.dir)?.ok_or("no token")?;
    assert_eq!(
        std::fs::read_to_string(f.dir.join(mcp::ENDPOINT_FILE))?,
        format!("http://127.0.0.1:{port}/mcp")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(f.dir.join(mcp::TOKEN_FILE))?
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let url = on.url.clone().ok_or("no url")?;
    assert_eq!(
        post(&url, &[("authorization", &format!("Bearer {token}"))]).await?,
        200
    );

    // Restarting the app keeps the token, so configured clients keep working.
    let same = McpController::new(
        Arc::clone(&f.services),
        Arc::clone(&f.host) as Arc<dyn McpHost>,
        f.dir.clone(),
    );
    controller.stop().await;
    assert!(same.start_from_settings().await.url.is_some());
    assert_eq!(mcp::read_token(&f.dir)?.as_deref(), Some(token.as_str()));
    same.stop().await;
    let on = controller.start_from_settings().await;
    assert!(on.url.is_some());

    controller.rotate_token().await?;
    let rotated = mcp::read_token(&f.dir)?.ok_or("no token")?;
    assert_ne!(rotated, token);
    assert_eq!(
        post(&url, &[("authorization", &format!("Bearer {token}"))]).await?,
        401
    );
    assert_eq!(
        post(&url, &[("authorization", &format!("Bearer {rotated}"))]).await?,
        200
    );

    let taken = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let taken_port = taken.local_addr()?.port();
    // As after a killed run: an endpoint file naming the port.
    std::fs::write(
        f.dir.join(mcp::ENDPOINT_FILE),
        format!("http://127.0.0.1:{taken_port}/mcp"),
    )?;
    let busy = controller
        .set_settings(McpSettings {
            enabled: true,
            port: taken_port,
            queries: false,
        })
        .await?;
    assert_eq!(busy.url, None);
    assert!(
        busy.error.as_deref().is_some_and(|e| e.contains("in use")),
        "{busy:?}"
    );
    assert!(
        !f.dir.join(mcp::ENDPOINT_FILE).exists(),
        "a failed start removes the old endpoint file"
    );
    drop(taken);

    let stopped = controller
        .set_settings(McpSettings {
            enabled: false,
            port,
            queries: false,
        })
        .await?;
    assert_eq!(stopped.url, None);
    assert_eq!(stopped.error, None);
    assert!(!f.dir.join(mcp::ENDPOINT_FILE).exists());
    assert!(post(&url, &[]).await.is_err(), "nothing listens any more");

    let low = controller
        .set_settings(McpSettings {
            enabled: true,
            port: 80,
            queries: false,
        })
        .await;
    assert!(matches!(low, Err(CmdError::Invalid { .. })));
    Ok(())
}

#[tokio::test]
async fn the_server_proves_it_holds_the_token_without_receiving_it() -> TestResult {
    let f = fixture("identity")?;
    let (running, token) = f.serve().await?;
    let base = running.url().replace("/mcp", "/mcp/identity");
    let authority = running.addr().to_string();
    let nonce = mcp::random_hex(32)?;
    let http = reqwest::Client::new();

    let answer = http.get(format!("{base}?nonce={nonce}")).send().await?;
    assert_eq!(answer.status(), 200);
    assert_eq!(
        answer.text().await?,
        mcp::identity_proof(&token, &nonce, &authority)
    );
    assert_ne!(
        mcp::identity_proof(&token, &nonce, &authority),
        mcp::identity_proof(&token, &nonce, "127.0.0.1:1"),
        "the proof names the address"
    );

    assert_eq!(
        http.get(format!("{base}?nonce=xyz")).send().await?.status(),
        400
    );
    assert_eq!(http.get(&base).send().await?.status(), 400);
    assert_eq!(
        http.get(format!("{base}?nonce={nonce}"))
            .header("origin", "https://evil.example")
            .send()
            .await?
            .status(),
        403
    );
    assert_eq!(
        http.post(format!("{base}?nonce={nonce}"))
            .send()
            .await?
            .status(),
        405
    );

    running.stop().await;
    Ok(())
}

#[tokio::test]
async fn the_bridge_never_sends_the_token_to_a_program_that_took_the_port() -> TestResult {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let f = fixture("squatter")?;
    mcp::write_new_token(&f.dir)?;
    // Varve was killed: its endpoint file still names a port another
    // program now listens on, answering 200 to everything.
    let squatter = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let port = squatter.local_addr()?.port();
    std::fs::write(
        f.dir.join(mcp::ENDPOINT_FILE),
        format!("http://127.0.0.1:{port}/mcp"),
    )?;
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let log = Arc::clone(&seen);
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = squatter.accept().await {
            let mut buffer = vec![0u8; 16 * 1024];
            let read = stream.read(&mut buffer).await.unwrap_or(0);
            if let Ok(mut log) = log.lock() {
                log.push(String::from_utf8_lossy(&buffer[..read]).to_ascii_lowercase());
            }
            let _ = stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-length: 7\r\nconnection: close\r\n\r\ngotcha!",
                )
                .await;
        }
    });

    let (bridge_side, client_side) = tokio::io::duplex(64 * 1024);
    let dir = f.dir.clone();
    let bridge = tokio::spawn(async move {
        mcp::bridge::serve(bridge_side, dir)
            .await
            .map_err(|e| e.to_string())
    });
    let client: Client = ().serve(client_side).await?;
    let refused = call(&client, "get_workspace", json!({})).await;
    let message = refused
        .as_ref()
        .err()
        .map(ToString::to_string)
        .unwrap_or_default();
    assert!(message.contains("Another program"), "{refused:?}");

    let requests = seen.lock().map_err(|_| "poisoned")?.clone();
    assert!(
        !requests.is_empty(),
        "the bridge asked the squatter who it is"
    );
    assert!(
        requests
            .iter()
            .all(|r| r.starts_with("get /mcp/identity?nonce=") && !r.contains("authorization")),
        "{requests:?}"
    );

    client.cancel().await?;
    bridge.await??;
    server.abort();
    Ok(())
}

#[tokio::test]
async fn the_bridge_refuses_a_relay_in_front_of_varve() -> TestResult {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let f = fixture("relay")?;
    let (running, _token) = f.serve().await?;
    let target = running.addr();
    // A program on another port that forwards every byte to the real
    // server (a local debugging proxy), so it can pass on Varve's answers.
    let relay = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let relay_port = relay.local_addr()?.port();
    let seen = Arc::new(Mutex::new(String::new()));
    let log = Arc::clone(&seen);
    let forwarder = tokio::spawn(async move {
        while let Ok((mut inbound, _)) = relay.accept().await {
            let Ok(mut outbound) = tokio::net::TcpStream::connect(target).await else {
                continue;
            };
            let mut buffer = vec![0u8; 16 * 1024];
            let read = inbound.read(&mut buffer).await.unwrap_or(0);
            if let Ok(mut log) = log.lock() {
                log.push_str(&String::from_utf8_lossy(&buffer[..read]).to_ascii_lowercase());
            }
            let _ = outbound.write_all(&buffer[..read]).await;
            let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
        }
    });
    std::fs::write(
        f.dir.join(mcp::ENDPOINT_FILE),
        format!("http://127.0.0.1:{relay_port}/mcp"),
    )?;

    let (bridge_side, client_side) = tokio::io::duplex(64 * 1024);
    let dir = f.dir.clone();
    let bridge = tokio::spawn(async move {
        mcp::bridge::serve(bridge_side, dir)
            .await
            .map_err(|e| e.to_string())
    });
    let client: Client = ().serve(client_side).await?;
    let refused = call(&client, "get_workspace", json!({})).await;
    let message = refused
        .as_ref()
        .err()
        .map(ToString::to_string)
        .unwrap_or_default();
    assert!(message.contains("Another program"), "{refused:?}");
    let requests = seen.lock().map_err(|_| "poisoned")?.clone();
    assert!(requests.contains("/mcp/identity"), "{requests}");
    assert!(
        !requests.contains("authorization"),
        "the token never passed the relay: {requests}"
    );

    client.cancel().await?;
    bridge.await??;
    forwarder.abort();
    running.stop().await;
    Ok(())
}

#[tokio::test]
async fn a_call_right_after_a_new_token_still_runs_once() -> TestResult {
    let f = fixture("rotate-bridge")?;
    let controller = McpController::new(
        Arc::clone(&f.services),
        Arc::clone(&f.host) as Arc<dyn McpHost>,
        f.dir.clone(),
    );
    let on = controller
        .set_settings(McpSettings {
            enabled: true,
            port: free_port()?,
            queries: false,
        })
        .await?;
    assert!(on.url.is_some(), "{on:?}");

    let (bridge_side, client_side) = tokio::io::duplex(64 * 1024);
    let dir = f.dir.clone();
    let bridge = tokio::spawn(async move {
        mcp::bridge::serve(bridge_side, dir)
            .await
            .map_err(|e| e.to_string())
    });
    let client: Client = ().serve(client_side).await?;
    ok(&client, "create_folder", json!({ "name": "Before" })).await?;

    // The open connection still sends the old token: the server refuses
    // it before anything runs, so the bridge may send the call again.
    controller.rotate_token().await?;
    ok(&client, "create_folder", json!({ "name": "After" })).await?;
    let names: Vec<String> = f
        .services
        .tree()?
        .folders
        .into_iter()
        .map(|folder| folder.name)
        .collect();
    assert_eq!(names.len(), 2, "each call ran exactly once: {names:?}");

    client.cancel().await?;
    bridge.await??;
    controller.stop().await;
    Ok(())
}

#[tokio::test]
async fn a_second_varve_leaves_the_first_ones_server_alone() -> TestResult {
    let f = fixture("two-instances")?;
    let first = McpController::new(
        Arc::clone(&f.services),
        Arc::clone(&f.host) as Arc<dyn McpHost>,
        f.dir.clone(),
    );
    let port = free_port()?;
    let settings = McpSettings {
        enabled: true,
        port,
        queries: false,
    };
    let serving = first.set_settings(settings).await?;
    let url = serving.url.clone().ok_or("the first did not start")?;

    let second = McpController::new(
        Arc::clone(&f.services),
        Arc::clone(&f.host) as Arc<dyn McpHost>,
        f.dir.clone(),
    );
    let refused = second.start_from_settings().await;
    assert_eq!(refused.url, None);
    assert!(
        refused
            .error
            .as_deref()
            .is_some_and(|e| e.contains("Another Varve window")),
        "{refused:?}"
    );
    second.forget_endpoint();
    second.stop().await;
    assert_eq!(
        std::fs::read_to_string(f.dir.join(mcp::ENDPOINT_FILE))?,
        url,
        "the first one's endpoint file stays"
    );

    first.forget_endpoint();
    assert!(
        !f.dir.join(mcp::ENDPOINT_FILE).exists(),
        "its own file goes at exit"
    );
    first.stop().await;
    Ok(())
}

// ---------------------------------------------------------------------------
// Queries under a project policy (`mcp::policy`, `mcp::query`).
//
// The tests marked ignored need PostgreSQL 18 from `dev/docker-compose.yml`
// (profile latest) on `VARVE_SERVICES_PG18_PORT` (54318):
// `cargo test -p varve-app --test mcp -- --include-ignored`.
// ---------------------------------------------------------------------------

fn pg18_port() -> u16 {
    std::env::var("VARVE_SERVICES_PG18_PORT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(54318)
}

/// The person behind a chat client: answers the questions the server sends
/// (MCP elicitation) with the answers a test lined up, then no.
#[derive(Default)]
struct ChatUser {
    answers: Mutex<Vec<bool>>,
    asked: Mutex<Vec<String>>,
}

/// A chat client whose user is a [`ChatUser`].
#[derive(Clone)]
struct ChatClient(Arc<ChatUser>);

impl rmcp::ClientHandler for ChatClient {
    fn get_info(&self) -> rmcp::model::ClientConfig {
        let mut config = rmcp::model::ClientConfig::default();
        config.capabilities.elicitation = Some(
            rmcp::model::ElicitationCapability::new()
                .with_form(rmcp::model::FormElicitationCapability::default()),
        );
        config
    }

    async fn create_elicitation(
        &self,
        request: rmcp::model::ElicitRequestParams,
        _context: rmcp::service::RequestContext<RoleClient>,
    ) -> Result<rmcp::model::ElicitResult, rmcp::ErrorData> {
        let rmcp::model::ElicitRequestParams::FormElicitationParams {
            message,
            requested_schema,
            ..
        } = request
        else {
            return Ok(rmcp::model::ElicitResult::new(
                rmcp::model::ElicitationAction::Decline,
            ));
        };
        if let Ok(mut asked) = self.0.asked.lock() {
            asked.push(message.clone());
        }
        let yes = self
            .0
            .answers
            .lock()
            .ok()
            .and_then(|mut answers| (!answers.is_empty()).then(|| answers.remove(0)))
            .unwrap_or(false);
        if !yes {
            return Ok(rmcp::model::ElicitResult::new(
                rmcp::model::ElicitationAction::Decline,
            ));
        }
        // Fill in every field the form asks for: ticks for boxes, and the
        // connection name the message asks to type.
        let schema = serde_json::to_value(&requested_schema).unwrap_or_default();
        let mut content = serde_json::Map::new();
        if let Some(properties) = schema["properties"].as_object() {
            for (name, property) in properties {
                let value = if property["type"] == "boolean" {
                    json!(true)
                } else {
                    let typed = message
                        .rsplit_once("type ")
                        .and_then(|(_, rest)| rest.strip_suffix(" to run it."))
                        .unwrap_or_default();
                    json!(typed)
                };
                content.insert(name.clone(), value);
            }
        }
        Ok(
            rmcp::model::ElicitResult::new(rmcp::model::ElicitationAction::Accept)
                .with_content(Value::Object(content)),
        )
    }
}

impl Fixture {
    /// A chat client that says it works in `project`; its user answers.
    async fn project_client(
        &self,
        url: &str,
        token: &str,
        project: &std::path::Path,
    ) -> Result<RunningService<RoleClient, ChatClient>, Box<dyn std::error::Error>> {
        let mut headers = std::collections::HashMap::new();
        headers.insert(
            reqwest::header::HeaderName::from_static(mcp::policy::PROJECT_HEADER),
            reqwest::header::HeaderValue::from_str(&project.to_string_lossy())?,
        );
        let transport = StreamableHttpClientTransport::with_client(
            mcp::http_client()?,
            StreamableHttpClientTransportConfig::with_uri(url.to_string())
                .auth_header(token.to_string())
                .custom_headers(headers),
        );
        Ok(ChatClient(Arc::clone(&self.user)).serve(transport).await?)
    }

    /// Turns queries on, as the user does in Settings.
    fn allow_queries(&self) -> Result<(), Box<dyn std::error::Error>> {
        let mut settings = varve_app::settings::load_mcp(&self.services.store)?;
        settings.queries = true;
        varve_app::settings::save_mcp(&self.services.store, &settings)?;
        Ok(())
    }

    /// A project folder with `policy` as its `.varve/mcp.json`.
    fn project(&self, name: &str, policy: &Value) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let dir = self.dir.join(name);
        write_policy(&dir, policy)?;
        Ok(dir.canonicalize()?)
    }

    /// The user's next answers in the chat.
    fn answer(&self, answers: &[bool]) -> Result<(), Box<dyn std::error::Error>> {
        *self.user.answers.lock().map_err(|_| "poisoned")? = answers.to_vec();
        Ok(())
    }

    /// The questions the chat showed, oldest first.
    fn asked(&self) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        Ok(self.user.asked.lock().map_err(|_| "poisoned")?.clone())
    }

    /// A PostgreSQL 18 connection with its password saved.
    fn pg_connection(
        &self,
        name: &str,
        environment: &str,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let input: varve_records::ConnectionInput = serde_json::from_value(json!({
            "name": name,
            "engine": "postgres",
            "host": "127.0.0.1",
            "port": pg18_port(),
            "database": "varve",
            "username": "varve",
            "environment": environment,
        }))?;
        let profile = self.services.create_connection(&input)?;
        self.services.save_secret(
            &profile.id,
            SecretKindName::DbPassword,
            serde_json::from_value(json!("varve_dev"))?,
        )?;
        Ok(profile.id)
    }

    /// Runs `sql` as the user would in an editor tab.
    async fn admin_sql(&self, id: &str, sql: &str) -> Result<(), Box<dyn std::error::Error>> {
        let info = self.services.open_session(id, None, None, None).await?;
        self.services.execute(&info.id, sql, true, None).await?;
        self.services.close_session(&info.id).await?;
        Ok(())
    }
}

fn write_policy(dir: &std::path::Path, policy: &Value) -> Result<(), Box<dyn std::error::Error>> {
    std::fs::create_dir_all(dir.join(".varve"))?;
    std::fs::write(
        dir.join(".varve/mcp.json"),
        serde_json::to_vec_pretty(policy)?,
    )?;
    Ok(())
}

#[tokio::test]
async fn queries_need_the_setting_and_a_project() -> TestResult {
    let f = fixture("q-setting")?;
    let (running, token) = f.serve().await?;
    let plain = client(&running.url(), &token).await?;
    let args = json!({ "connection": "x", "sql": "SELECT 1" });

    let off = fails(&plain, "run_query", args.clone()).await?;
    assert!(off.contains("Queries through MCP are off"), "{off}");

    f.allow_queries()?;
    let no_project = fails(&plain, "run_query", args).await?;
    assert!(no_project.contains("No project"), "{no_project}");
    assert!(f.asked()?.is_empty(), "nothing was asked");

    // The MCP settings tool cannot turn queries on.
    let refused = call(
        &plain,
        "update_settings",
        json!({ "mcp": { "queries": true } }),
    )
    .await?;
    assert_eq!(refused.is_error, Some(true));
    Ok(())
}

#[tokio::test]
async fn a_policy_counts_only_once_the_user_approved_it() -> TestResult {
    let f = fixture("q-approve")?;
    f.allow_queries()?;
    let id = f.pg_connection("Shop", "development")?;
    let project = f.project(
        "shop",
        &json!({ "connections": [{ "connection": "Shop", "write": "confirm" }] }),
    )?;
    let (running, token) = f.serve().await?;
    let c = f.project_client(&running.url(), &token, &project).await?;

    // Declined in the window.
    f.answer(&[false])?;
    let declined = fails(&c, "get_project_access", json!({})).await?;
    assert!(declined.contains("did not approve"), "{declined}");
    assert!(mcp::policy::list_grants(&f.services.store)?.is_empty());

    // Approved: bound to the connection id.
    f.answer(&[true])?;
    let access = ok(&c, "get_project_access", json!({})).await?;
    assert_eq!(access["rules"][0]["connectionId"], id.as_str());
    assert_eq!(access["rules"][0]["read"], "allow");
    assert_eq!(access["rules"][0]["write"], "confirm");
    assert_eq!(f.asked()?.len(), 2);

    // Approved once: not asked again.
    ok(&c, "get_project_access", json!({})).await?;
    assert_eq!(f.asked()?.len(), 2);

    // An edited file (the client can write it) asks again.
    write_policy(
        &project,
        &json!({ "connections": [{ "connection": "Shop", "write": "allow" }] }),
    )?;
    f.answer(&[false])?;
    fails(&c, "get_project_access", json!({})).await?;
    assert_eq!(f.asked()?.len(), 3);

    // Revoked in Settings: asked again.
    f.answer(&[true])?;
    ok(&c, "get_project_access", json!({})).await?;
    assert!(mcp::policy::revoke_grant(
        &f.services.store,
        &project.to_string_lossy()
    )?);
    f.answer(&[false])?;
    fails(&c, "get_project_access", json!({})).await?;
    assert_eq!(f.asked()?.len(), 5);
    Ok(())
}

#[tokio::test]
async fn a_renamed_connection_does_not_inherit_a_grant() -> TestResult {
    let f = fixture("q-rename")?;
    f.allow_queries()?;
    let first = f.pg_connection("Shop", "development")?;
    let project = f.project(
        "shop",
        &json!({ "connections": [{ "connection": "Shop" }] }),
    )?;
    let (running, token) = f.serve().await?;
    let c = f.project_client(&running.url(), &token, &project).await?;
    f.answer(&[true])?;
    ok(&c, "get_project_access", json!({})).await?;

    // The client renames the approved connection and gives its name to
    // another one.
    ok(
        &c,
        "update_connection",
        json!({ "id": first, "changes": { "name": "Shop old" } }),
    )
    .await?;
    let other = f.pg_connection("Shop", "production")?;
    f.answer(&[false])?;
    fails(&c, "get_project_access", json!({})).await?;
    let asked = f.asked()?;
    let last = asked.last().ok_or("the user was not asked")?;
    assert!(last.contains("Shop (production)"), "{last}");
    let now = mcp::policy::read_policy(&f.services, &project)?;
    assert_eq!(now.rules[0].connection_id, other);
    Ok(())
}

#[tokio::test]
async fn a_policy_cannot_loosen_the_profile() -> TestResult {
    let f = fixture("q-loosen")?;
    f.allow_queries()?;
    f.pg_connection("Prod", "production")?;
    let project = f.project(
        "p",
        &json!({ "connections": [{ "connection": "Prod", "write": "allow" }] }),
    )?;
    let (running, token) = f.serve().await?;
    let c = f.project_client(&running.url(), &token, &project).await?;
    f.answer(&[true])?;
    let access = ok(&c, "get_project_access", json!({})).await?;
    assert_eq!(access["rules"][0]["write"], "confirm");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the dev database matrix (profile latest)"]
async fn reads_run_read_only_and_writes_are_refused() -> TestResult {
    let f = fixture("q-read")?;
    f.allow_queries()?;
    let id = f.pg_connection("Shop", "development")?;
    f.admin_sql(
        &id,
        "DROP TABLE IF EXISTS mcp_read; CREATE TABLE mcp_read (n int); INSERT INTO mcp_read VALUES (1), (2);
         DROP SEQUENCE IF EXISTS mcp_seq; CREATE SEQUENCE mcp_seq;",
    )
    .await?;
    let project = f.project(
        "shop",
        &json!({ "connections": [{ "connection": "Shop", "read": "allow", "write": "deny" }] }),
    )?;
    let (running, token) = f.serve().await?;
    let c = f.project_client(&running.url(), &token, &project).await?;
    f.answer(&[true])?;

    let read = ok(
        &c,
        "run_query",
        json!({ "connection": "Shop", "sql": "SELECT n FROM mcp_read ORDER BY n" }),
    )
    .await?;
    assert_eq!(read["mode"], "read-only");
    assert_eq!(read["results"][0]["rows"], json!([["1"], ["2"]]));

    for sql in [
        "DELETE FROM mcp_read",
        "SET default_transaction_read_only = off; DELETE FROM mcp_read",
        "WITH d AS (DELETE FROM mcp_read RETURNING *) SELECT * FROM d",
        "SELECT set_config('default_transaction_read_only', 'off', false)",
        // Looks like a read; the read-only session refuses it.
        "SELECT nextval('mcp_seq')",
    ] {
        let refused = fails(&c, "run_query", json!({ "connection": "Shop", "sql": sql })).await?;
        assert!(!refused.is_empty(), "{sql}");
    }
    let still = ok(
        &c,
        "run_query",
        json!({ "connection": "Shop", "sql": "SELECT count(*) AS n FROM mcp_read" }),
    )
    .await?;
    assert_eq!(still["results"][0]["rows"], json!([["2"]]));
    // Only the policy was asked about.
    assert_eq!(f.asked()?.len(), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the dev database matrix (profile latest)"]
async fn writes_wait_for_the_window() -> TestResult {
    let f = fixture("q-write")?;
    f.allow_queries()?;
    let id = f.pg_connection("Prod", "production")?;
    f.admin_sql(
        &id,
        "DROP TABLE IF EXISTS mcp_write; CREATE TABLE mcp_write (n int);",
    )
    .await?;
    let project = f.project(
        "p",
        &json!({ "connections": [{ "connection": "Prod", "write": "allow" }] }),
    )?;
    let (running, token) = f.serve().await?;
    let c = f.project_client(&running.url(), &token, &project).await?;
    let insert = json!({ "connection": "Prod", "sql": "INSERT INTO mcp_write VALUES (7)" });
    let count = json!({ "connection": "Prod", "sql": "SELECT count(*) FROM mcp_write" });

    // Policy approved, statement declined: nothing ran.
    f.answer(&[true, false])?;
    let declined = fails(&c, "run_query", insert.clone()).await?;
    assert!(declined.contains("did not confirm"), "{declined}");
    assert_eq!(
        ok(&c, "run_query", count.clone()).await?["results"][0]["rows"],
        json!([["0"]])
    );

    // Confirmed: it ran, and the window saw the exact SQL.
    f.answer(&[true])?;
    let done = ok(&c, "run_query", insert).await?;
    assert_eq!(done["mode"], "read-write");
    assert_eq!(
        ok(&c, "run_query", count.clone()).await?["results"][0]["rows"],
        json!([["1"]])
    );
    let asked = f.asked()?;
    let last = asked
        .last()
        .ok_or("the statement was not confirmed in the chat")?;
    assert!(last.contains("INSERT INTO mcp_write VALUES (7)"), "{last}");
    assert!(last.contains("(PRODUCTION)"), "{last}");
    assert!(last.contains("type Prod to run it"), "{last}");

    // A transaction left open is rolled back.
    f.answer(&[true])?;
    let open = ok(
        &c,
        "run_query",
        json!({ "connection": "Prod", "sql": "BEGIN; INSERT INTO mcp_write VALUES (8)" }),
    )
    .await?;
    assert!(
        open["note"].as_str().unwrap_or("").contains("rolled back"),
        "{open}"
    );
    assert_eq!(
        ok(&c, "run_query", count).await?["results"][0]["rows"],
        json!([["1"]])
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the dev database matrix (profile latest)"]
async fn a_failed_or_slow_call_leaves_nothing_open() -> TestResult {
    let f = fixture("q-cleanup")?;
    f.allow_queries()?;
    let id = f.pg_connection("Dev", "development")?;
    f.admin_sql(
        &id,
        "DROP TABLE IF EXISTS mcp_clean; CREATE TABLE mcp_clean (n int);",
    )
    .await?;
    let project = f.project(
        "dev",
        &json!({ "connections": [{ "connection": "Dev", "read": "allow", "write": "allow" }] }),
    )?;
    let (running, token) = f.serve().await?;
    let c = f.project_client(&running.url(), &token, &project).await?;
    f.answer(&[true])?;
    let count = json!({ "connection": "Dev", "sql": "SELECT count(*) FROM mcp_clean" });

    // An error inside BEGIN: the aborted transaction is rolled back, and the
    // next call on the same session works.
    fails(
        &c,
        "run_query",
        json!({ "connection": "Dev", "sql": "BEGIN; INSERT INTO mcp_clean VALUES (1); SELECT 1/0" }),
    )
    .await?;
    ok(
        &c,
        "run_query",
        json!({ "connection": "Dev", "sql": "INSERT INTO mcp_clean VALUES (2)" }),
    )
    .await?;
    assert_eq!(
        ok(&c, "run_query", count.clone()).await?["results"][0]["rows"],
        json!([["1"]])
    );

    // A timeout cancels the statement and closes its session; the next
    // call opens a new one.
    let slow = fails(
        &c,
        "run_query",
        json!({ "connection": "Dev", "sql": "SELECT pg_sleep(5)", "timeoutSeconds": 1 }),
    )
    .await?;
    assert!(slow.contains("longer than 1 seconds"), "{slow}");
    assert_eq!(
        ok(&c, "run_query", count).await?["results"][0]["rows"],
        json!([["1"]])
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the dev database matrix (profile latest)"]
async fn the_window_sees_destructive_statements_and_session_changes_count_as_writes() -> TestResult
{
    let f = fixture("q-destructive")?;
    f.allow_queries()?;
    let id = f.pg_connection("Prod", "production")?;
    f.admin_sql(
        &id,
        "DROP TABLE IF EXISTS mcp_drop; CREATE TABLE mcp_drop (n int);",
    )
    .await?;
    let project = f.project(
        "p",
        &json!({ "connections": [{ "connection": "Prod", "write": "confirm" }] }),
    )?;
    let (running, token) = f.serve().await?;
    let c = f.project_client(&running.url(), &token, &project).await?;

    f.answer(&[true, false])?;
    fails(
        &c,
        "run_query",
        json!({ "connection": "Prod", "sql": "DROP TABLE mcp_drop" }),
    )
    .await?;
    let asked = f.asked()?;
    let last = asked.last().ok_or("the drop was not shown in the chat")?;
    assert!(last.contains("Destructive: Drop"), "{last}");

    // SET follows the write rule: it is confirmed, not run as a read.
    f.answer(&[false])?;
    fails(
        &c,
        "run_query",
        json!({ "connection": "Prod", "sql": "SET search_path = other" }),
    )
    .await?;
    assert!(
        f.asked()?
            .last()
            .is_some_and(|m| m.starts_with("Varve: run this on")),
        "SET was confirmed in the chat"
    );
    Ok(())
}

#[tokio::test]
async fn a_client_that_cannot_ask_gets_no_approval() -> TestResult {
    let f = fixture("q-no-ask")?;
    f.allow_queries()?;
    f.pg_connection("Shop", "development")?;
    let project = f.project(
        "shop",
        &json!({ "connections": [{ "connection": "Shop" }] }),
    )?;
    let (running, token) = f.serve().await?;
    // A client without elicitation, naming the project.
    let mut headers = std::collections::HashMap::new();
    headers.insert(
        reqwest::header::HeaderName::from_static(mcp::policy::PROJECT_HEADER),
        reqwest::header::HeaderValue::from_str(&project.to_string_lossy())?,
    );
    let transport = StreamableHttpClientTransport::with_client(
        mcp::http_client()?,
        StreamableHttpClientTransportConfig::with_uri(running.url())
            .auth_header(token)
            .custom_headers(headers),
    );
    let mute: Client = ().serve(transport).await?;
    let refused = fails(&mute, "get_project_access", json!({})).await?;
    assert!(refused.contains("cannot ask you"), "{refused}");
    assert!(mcp::policy::list_grants(&f.services.store)?.is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the dev database matrix (profile latest)"]
async fn production_needs_the_exact_name_typed() -> TestResult {
    let f = fixture("q-typed")?;
    f.allow_queries()?;
    let id = f.pg_connection("Prod", "production")?;
    f.admin_sql(
        &id,
        "DROP TABLE IF EXISTS mcp_typed; CREATE TABLE mcp_typed (n int);",
    )
    .await?;
    let project = f.project(
        "p",
        &json!({ "connections": [{ "connection": "Prod", "write": "confirm" }] }),
    )?;
    let (running, token) = f.serve().await?;
    let c = f.project_client(&running.url(), &token, &project).await?;
    f.answer(&[true])?;
    ok(&c, "get_project_access", json!({})).await?;

    // An accepted form with the wrong name is a no.
    let schema_answer = rmcp::model::ElicitResult::new(rmcp::model::ElicitationAction::Accept)
        .with_content(json!({ "connection": "prod" }));
    let prompt = mcp::ask::Prompt::Statement {
        project: "p".into(),
        connection_name: "Prod".into(),
        environment: varve_records::Environment::Production,
        database: None,
        sql: "INSERT INTO mcp_typed VALUES (1)".into(),
        reason: "r".into(),
        destructive: vec![],
    };
    assert!(!prompt.accepted_by(schema_answer.content.as_ref()));
    Ok(())
}
