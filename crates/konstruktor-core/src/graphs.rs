//! Moving a database that requires `property_graphs` off the main server onto the graph
//! server: once, when a service's image first says so of a database the hub already holds.
//!
//! The dump stays in `moved/` beside the deployment; the main server's copy is dropped only
//! after the graph server holds as many tables.

use std::path::Path;
use std::process::Stdio;

use tokio::io::AsyncWriteExt;

use crate::config::hub::{HubConfig, DB_COMPOSE_SERVICE, GRAPH_DB_COMPOSE_SERVICE};
use crate::services::psql_on;

/// The folder in a deployment the moved databases' dumps are kept in.
pub const MOVED_FOLDER: &str = "moved";

/// User tables, not counting those an extension owns (PostGIS's `spatial_ref_sys`).
const TABLES: &str =
    "SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
     WHERE c.relkind IN ('r', 'p') AND n.nspname NOT IN ('pg_catalog', 'information_schema') \
     AND n.nspname NOT LIKE 'pg_toast%' \
     AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.objid = c.oid AND d.deptype = 'e')";

/// Moves every graph database a running service holds on the main server. Both servers
/// must be up.
pub async fn move_to_graph_server(
    dir: &Path,
    config: &HubConfig,
    say: &(dyn Fn(String) + Sync),
) -> Result<(), String> {
    let user = &config.db.postgres_user;
    for id in config.enabled_services() {
        let block = config.service(id);
        for name in &block.graph_databases {
            let Some(database) = block.database(name) else {
                continue;
            };
            let exists = format!("SELECT 1 FROM pg_database WHERE datname = '{database}'");
            if psql_on(dir, DB_COMPOSE_SERVICE, user, "postgres", &exists).await? != "1" {
                continue;
            }
            say(format!("Moving {database} to the graph server"));
            move_one(dir, config, &block.host, database, say).await?;
        }
    }
    Ok(())
}

async fn move_one(
    dir: &Path,
    config: &HubConfig,
    service: &str,
    database: &str,
    say: &(dyn Fn(String) + Sync),
) -> Result<(), String> {
    let user = &config.db.postgres_user;
    let line = |l: &str| say(l.to_string());
    crate::services::ensure_database(dir, config, database, &line)
        .await
        .map_err(|e| e.to_string())?;
    let held = psql_on(dir, GRAPH_DB_COMPOSE_SERVICE, user, database, TABLES).await?;
    if held != "0" {
        return Err(format!(
            "{database} is on both the main server and the graph server, and the graph \
             server's copy holds {held} tables: move it by hand"
        ));
    }

    // Nothing writes while it is copied.
    let _ = compose(dir, &["stop", service], None).await;
    let dump = compose(
        dir,
        &[
            "exec",
            "-T",
            DB_COMPOSE_SERVICE,
            "pg_dump",
            "-U",
            user,
            "-Fc",
            database,
        ],
        None,
    )
    .await?;
    let folder = dir.join(MOVED_FOLDER);
    std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let file = folder.join(format!("{database}-{}.dump", crate::backup::timestamp(now)));
    std::fs::write(&file, &dump).map_err(|e| e.to_string())?;
    say(format!("Kept a copy of {database} at {}", file.display()));

    let role = format!("--role={user}");
    compose(
        dir,
        &[
            "exec",
            "-T",
            GRAPH_DB_COMPOSE_SERVICE,
            "pg_restore",
            "-U",
            user,
            "-d",
            database,
            "--no-owner",
            &role,
        ],
        Some(&dump),
    )
    .await?;
    let moved = psql_on(dir, GRAPH_DB_COMPOSE_SERVICE, user, database, TABLES).await?;
    let was = psql_on(dir, DB_COMPOSE_SERVICE, user, database, TABLES).await?;
    if moved != was {
        return Err(format!(
            "{database} has {was} tables on the main server but {moved} on the graph server \
             after the move; the main server's copy is kept"
        ));
    }
    psql_on(
        dir,
        DB_COMPOSE_SERVICE,
        user,
        "postgres",
        &format!("DROP DATABASE {database} WITH (FORCE)"),
    )
    .await?;
    say(format!(
        "Moved {database} ({moved} tables) to the graph server"
    ));
    Ok(())
}

/// `docker compose <args>` in `dir`, with `input` on stdin: its stdout, or its stderr.
async fn compose(dir: &Path, args: &[&str], input: Option<&[u8]>) -> Result<Vec<u8>, String> {
    let mut child = crate::engine_probe::engine()
        .async_command()
        .arg("compose")
        .args(args)
        .current_dir(dir)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
        stdin.write_all(input).await.map_err(|e| e.to_string())?;
    }
    let output = child.wait_with_output().await.map_err(|e| e.to_string())?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}
