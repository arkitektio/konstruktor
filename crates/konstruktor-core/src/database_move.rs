//! Moving a hub's database onto a Postgres that cannot open its cluster: another major, or
//! a prerelease's release (19beta3 → 19.0). `update` refuses those; this does them.
//!
//! Dump the quiet cluster, start the new image on a new volume, replay, and compare every
//! table's row count. The old cluster is kept, declared in the profile (`db.retired`), as
//! the way back; anything short of equal counts puts the hub back on it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::config::hub::{HubConfig, DB_COMPOSE_SERVICE};
use crate::services::psql_on;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct MoveError(pub String);

impl From<String> for MoveError {
    fn from(message: String) -> Self {
        MoveError(message)
    }
}

#[derive(Debug, Clone)]
pub enum MoveEvent {
    Step(String),
    Line(String),
    Warning(String),
}

/// What a move would do, for a front end to show before it is confirmed.
#[derive(Debug, Clone)]
pub struct MovePlan {
    /// The channel the database follows, fetched just now.
    pub image: String,
    /// The build it resolved to, fetched by digest.
    pub digest: String,
    /// `PG_VERSION` the cluster was written by, and the one it moves to.
    pub from: String,
    pub to: String,
    /// The volume or mount it is on, and the one it moves to.
    pub data_from: String,
    pub data_to: String,
}

/// The folder in a deployment the dumps are kept in.
pub const DUMPS_FOLDER: &str = crate::graphs::MOVED_FOLDER;

/// Every user table's exact row count, `schema.table|count`, extension-owned ones aside.
const COUNTS: &str =
    "SELECT n.nspname || '.' || c.relname || '|' || (xpath('/row/c/text()', query_to_xml(\
     format('SELECT count(*) AS c FROM %I.%I', n.nspname, c.relname), false, true, '')))[1]::text \
     FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
     WHERE c.relkind IN ('r', 'p') AND n.nspname NOT LIKE 'pg\\_%' \
     AND n.nspname <> 'information_schema' \
     AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.objid = c.oid AND d.deptype = 'e') \
     ORDER BY 1";

const DATABASES: &str =
    "SELECT datname FROM pg_database WHERE datallowconn AND NOT datistemplate ORDER BY 1";

/// The major of a `PG_VERSION` (`19~beta3-1.pgdg13+1` → 19).
fn major(version: &str) -> Option<u32> {
    let digits: String = version.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// Whether a cluster written by `from` has to be moved to run on `to`: `Ok(false)` when it
/// opens as it is, an error for a move backwards.
pub fn must_move(from: &str, to: &str) -> Result<bool, String> {
    match (major(from), major(to)) {
        (Some(a), Some(b)) if b < a => Err(format!(
            "the database image runs Postgres {to}, older than the {from} this hub's data \
             was written by; Postgres moves forward only"
        )),
        (Some(a), Some(b)) => Ok(a != b || crate::updates::prerelease_move(from, to)),
        _ => Err(format!(
            "cannot read a Postgres version from {from:?} or {to:?}"
        )),
    }
}

/// The volume or mount the cluster for `to` goes on: the current one's root with the
/// version beside it (`db_data` → `db_data_pg19_0`), never one already used.
pub fn next_data(current: &str, to: &str, used: &[String]) -> String {
    let root = current.split("_pg").next().unwrap_or(current);
    let version: String = to
        .split('-')
        .next()
        .unwrap_or(to)
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let base = format!("{root}_pg{version}");
    let mut name = base.clone();
    let mut n = 2;
    while name == current || used.contains(&name) {
        name = format!("{base}_{n}");
        n += 1;
    }
    name
}

/// The tables whose counts differ, or that one side lacks: `database.schema.table`.
pub fn differences(
    before: &BTreeMap<String, String>,
    after: &BTreeMap<String, String>,
) -> Vec<String> {
    before
        .iter()
        .filter(|(table, count)| after.get(*table) != Some(count))
        .map(|(table, count)| {
            let now = after.get(table).map_or("missing", String::as_str);
            format!("{table}: {count} before, {now} after")
        })
        .collect()
}

fn parse_counts(database: &str, output: &str, into: &mut BTreeMap<String, String>) {
    for line in output.lines().filter(|l| !l.trim().is_empty()) {
        if let Some((table, count)) = line.rsplit_once('|') {
            into.insert(format!("{database}.{table}"), count.trim().to_string());
        }
    }
}

async fn counts(dir: &Path, user: &str) -> Result<BTreeMap<String, String>, String> {
    let mut all = BTreeMap::new();
    let databases = psql_on(dir, DB_COMPOSE_SERVICE, user, "postgres", DATABASES).await?;
    for database in databases.lines().filter(|l| !l.trim().is_empty()) {
        let output = psql_on(dir, DB_COMPOSE_SERVICE, user, database, COUNTS).await?;
        parse_counts(database, &output, &mut all);
    }
    Ok(all)
}

/// The databases on the main server holding a property graph, which only a prerelease
/// 19 could hold.
async fn holding_graphs(dir: &Path, user: &str) -> Result<Vec<String>, String> {
    let mut found = Vec::new();
    let databases = psql_on(dir, DB_COMPOSE_SERVICE, user, "postgres", DATABASES).await?;
    for database in databases.lines().filter(|l| !l.trim().is_empty()) {
        let graphs = psql_on(
            dir,
            DB_COMPOSE_SERVICE,
            user,
            database,
            "SELECT count(*) FROM pg_class WHERE relkind = 'g'",
        )
        .await?;
        if graphs != "0" {
            found.push(database.to_string());
        }
    }
    Ok(found)
}

/// The channel the database follows: the profile's image, without a digest a rollback
/// may have written into it.
fn channel(config: &HubConfig) -> String {
    let image = &config.db.image;
    image.split('@').next().unwrap_or(image).to_string()
}

async fn docker(
    dir: &Path,
    args: &[&str],
    say: &(dyn Fn(MoveEvent) + Send + Sync),
) -> Result<(), String> {
    let line = |l: crate::compose::ComposeLine| say(MoveEvent::Line(l.line));
    crate::compose::run_streamed(dir, args.iter().map(|a| a.to_string()).collect(), &line)
        .await
        .map(|_| ())
}

/// Whether the volume or mount `data` already exists, beside the hub's own.
async fn exists(dir: &Path, data: &str) -> bool {
    if data.contains('/') {
        return matches!(crate::reclaim::resolve_mount(dir, data), Ok(Some(path)) if path.exists());
    }
    let volume = format!(
        "{}_{data}",
        crate::compose::project_name(&dir.to_string_lossy())
    );
    crate::engine_probe::engine()
        .async_command()
        .args(["volume", "inspect", &volume])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .is_ok_and(|status| status.success())
}

/// Whether the database answers, without starting it.
async fn answers(dir: &Path, user: &str) -> bool {
    isready(dir, &["-U", user]).await
}

/// [`answers`] over TCP, which only the server started after init listens on.
async fn answers_tcp(dir: &Path, user: &str) -> bool {
    isready(dir, &["-h", "127.0.0.1", "-U", user]).await
}

async fn isready(dir: &Path, args: &[&str]) -> bool {
    crate::engine_probe::engine()
        .async_command()
        .args(["compose", "exec", "-T", DB_COMPOSE_SERVICE, "pg_isready"])
        .args(args)
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .is_ok_and(|status| status.success())
}

/// Whether the database has to move to run its channel's newest build, and where. The
/// channel is resolved at its registry and that build fetched by digest: its tag is left
/// alone, so nothing that starts from it moves.
pub async fn needed(
    dir: &Path,
    say: &(dyn Fn(MoveEvent) + Send + Sync),
) -> Result<Option<MovePlan>, MoveError> {
    let config = crate::profile::read_profile(dir)
        .map_err(|e| e.to_string())?
        .config;
    let from = crate::updates::deployed_pg_version(dir, DB_COMPOSE_SERVICE)
        .await
        .ok_or_else(|| {
            MoveError(
                "the database has no container to read its Postgres from: start the hub once"
                    .into(),
            )
        })?;
    let image = channel(&config);
    let digest = crate::updates::remote_digest(&image)
        .await
        .map_err(|e| format!("could not ask the registry for {image}: {e}"))?;
    let repository = image.rsplit_once(':').map_or(image.as_str(), |(r, _)| r);
    let build = format!("{repository}@{digest}");
    say(MoveEvent::Step(format!("Fetching {image} ({digest})")));
    docker(dir, &["pull", &build], say).await?;
    let to = crate::docker::image_pg_version(&build)
        .await
        .ok_or_else(|| MoveError(format!("{image} does not say which Postgres it runs")))?;
    if !must_move(&from, &to)? {
        return Ok(None);
    }
    let data_from = config.db.data().to_string();
    let mut used = config.db.retired.clone();
    let data_to = loop {
        let name = next_data(&data_from, &to, &used);
        if !exists(dir, &name).await {
            break name;
        }
        used.push(name);
    };
    Ok(Some(MovePlan {
        image,
        digest,
        from,
        to,
        data_from,
        data_to,
    }))
}

/// [`needed`], for a move asked for by name: one that is not needed, or not possible
/// now, is refused with why.
pub async fn plan(
    dir: &Path,
    say: &(dyn Fn(MoveEvent) + Send + Sync),
) -> Result<MovePlan, MoveError> {
    let config = crate::profile::read_profile(dir)
        .map_err(|e| e.to_string())?
        .config;
    if let Some(reason) = crate::migrate::behind(dir, &config) {
        return Err(MoveError(format!(
            "this hub's files are from an earlier Konstruktor ({reason}): run `konstruktor \
             update` first, which leaves the database where it is"
        )));
    }
    if let Some(reason) = crate::freeze::reason(&crate::freeze::frozen(dir), DB_COMPOSE_SERVICE) {
        return Err(MoveError(reason));
    }
    if let Some(plan) = needed(dir, say).await? {
        return Ok(plan);
    }
    if !answers(dir, &config.db.postgres_user).await {
        return Err(MoveError(
            "the database runs the Postgres its image does, but does not answer. If an \
             earlier Konstruktor updated it onto a Postgres that cannot open its data, \
             `konstruktor rollback` puts the image back; then run this again"
                .into(),
        ));
    }
    Err(MoveError(
        "the database's newest image opens this hub's cluster as it is: `konstruktor update \
         --infra` moves it"
            .into(),
    ))
}

/// What a move did.
#[derive(Debug, Clone, Default)]
pub struct MoveReport {
    /// The dump the new cluster was replayed from, kept.
    pub dump: PathBuf,
    pub tables: usize,
    pub health: Vec<crate::health::ServiceHealth>,
}

/// How far a move got, for putting it back.
#[derive(Default)]
struct Undo {
    /// The copy of the hub's files taken before the switch.
    kept: Option<String>,
    /// The new cluster was started.
    created: bool,
    dump: Option<PathBuf>,
}

/// Moves the cluster as `plan` said. Whatever fails, the hub ends on its old cluster,
/// which is never written to, and running if it was.
pub async fn run(
    dir: &Path,
    plan: &MovePlan,
    say: &(dyn Fn(MoveEvent) + Send + Sync),
) -> Result<MoveReport, MoveError> {
    let _updating = crate::schedule::mark_updating(dir);
    let busy = crate::schedule::running_jobs(dir);
    if !busy.is_empty() {
        return Err(MoveError(format!(
            "{} running and writes to the database; try again once it has stopped",
            busy.join(", ")
        )));
    }
    let config = crate::profile::read_profile(dir)
        .map_err(|e| e.to_string())?
        .config;
    let line = |l: crate::compose::ComposeLine| say(MoveEvent::Line(l.line));
    let containers = crate::docker::list_deployment_containers(&dir.to_string_lossy()).await?;
    let was_running = containers
        .iter()
        .any(|c| !crate::status::is_init_container(c) && c.state.as_deref() == Some("running"));

    let mut undo = Undo::default();
    let (moved, tables) = match switch(dir, plan, &config, &containers, &mut undo, say).await {
        Ok(moved) => moved,
        Err(error) => {
            if undo.kept.is_some() || undo.created {
                say(MoveEvent::Step(
                    "Putting the hub back on its old cluster".into(),
                ));
                let _ = docker(dir, &["compose", "stop", DB_COMPOSE_SERVICE], say).await;
                let _ = docker(dir, &["compose", "rm", "-f", DB_COMPOSE_SERVICE], say).await;
            }
            let mut message = error;
            if let Some(kept) = &undo.kept {
                if let Err(e) = crate::generations::restore(dir, kept) {
                    message = format!(
                        "{message}; the files could not be put back ({e}) — they are in {}",
                        crate::generations::path(dir, kept).display()
                    );
                }
            }
            if undo.created {
                discard(dir, &config, &plan.data_to, say).await;
            }
            if was_running {
                let _ = crate::start::start(dir, &line).await;
            }
            if let Some(dump) = &undo.dump {
                message = format!("{message}. The dump is kept at {}", dump.display());
            }
            return Err(MoveError(format!(
                "{message}. The hub is on its {} cluster, as before.",
                plan.from
            )));
        }
    };

    say(MoveEvent::Step("Starting the hub".into()));
    crate::start::start(dir, &line)
        .await
        .map_err(|e| e.to_string())?;
    say(MoveEvent::Step("Checking that the services answer".into()));
    let health = crate::health::check(dir, &moved, &|_| {}).await?;
    if !was_running {
        say(MoveEvent::Warning(
            "The hub was stopped before; it has been left running.".into(),
        ));
    }
    Ok(MoveReport {
        dump: undo.dump.unwrap_or_default(),
        tables,
        health,
    })
}

/// Everything from the graphs to the compared counts; what it did is in `undo`.
async fn switch(
    dir: &Path,
    plan: &MovePlan,
    config: &HubConfig,
    containers: &[crate::docker::Container],
    undo: &mut Undo,
    say: &(dyn Fn(MoveEvent) + Send + Sync),
) -> Result<(HubConfig, usize), String> {
    let step = |title: &str| say(MoveEvent::Step(title.to_string()));
    let user = config.db.postgres_user.clone();

    // --- graph databases go first: a released Postgres cannot read them ----------------
    step("Starting the database");
    docker(
        dir,
        &["compose", "up", "-d", "--no-deps", DB_COMPOSE_SERVICE],
        say,
    )
    .await?;
    crate::backup::wait_for_database(dir, config, "database", &|_| {})
        .await
        .map_err(|e| e.to_string())?;
    if let Some(graph) = config.running_graph_db() {
        let server = crate::config::hub::GRAPH_DB_COMPOSE_SERVICE;
        docker(dir, &["compose", "up", "-d", "--no-deps", server], say).await?;
        crate::backup::wait_for_server(dir, server, &graph.postgres_user, "database", &|_| {})
            .await
            .map_err(|e| e.to_string())?;
        let note = |l: String| say(MoveEvent::Line(l));
        crate::graphs::move_to_graph_server(dir, config, &note).await?;
    }
    let graphs = holding_graphs(dir, &user).await?;
    if !graphs.is_empty() {
        return Err(format!(
            "{} {} property graphs, which Postgres {} cannot hold",
            graphs.join(", "),
            if graphs.len() == 1 { "holds" } else { "hold" },
            plan.to
        ));
    }

    // --- quiet, counted, dumped --------------------------------------------------------
    step("Stopping the services");
    let services: Vec<String> = containers
        .iter()
        .filter_map(|c| c.service.clone())
        .filter(|s| s != DB_COMPOSE_SERVICE)
        .collect();
    if !services.is_empty() {
        let mut args = vec!["compose", "stop"];
        args.extend(services.iter().map(String::as_str));
        docker(dir, &args, say).await?;
    }
    step("Counting every table's rows");
    let before = counts(dir, &user).await?;
    say(MoveEvent::Line(format!("{} tables", before.len())));
    let now = crate::lock::now();
    let dump = dir.join(DUMPS_FOLDER).join(format!(
        "{}-pg{}-{}.sql",
        DB_COMPOSE_SERVICE,
        plan.from
            .split('-')
            .next()
            .unwrap_or(&plan.from)
            .replace(|c: char| !c.is_ascii_alphanumeric() && c != '.', "_"),
        crate::backup::timestamp(now)
    ));
    step(&format!("Dumping into {}", dump.display()));
    crate::backup::dump_server(dir, DB_COMPOSE_SERVICE, &user, &dump, &|event| {
        // Its own "Wrote" line names the backup's file, not this one.
        if let crate::backup::BackupEvent::Line { line, .. } = event {
            if !line.starts_with("Wrote ") {
                say(MoveEvent::Line(line));
            }
        }
    })
    .await
    .map_err(|e| e.to_string())?;
    undo.dump = Some(dump.clone());
    docker(dir, &["compose", "stop", DB_COMPOSE_SERVICE], say).await?;

    // --- the switch: new image, new volume, old one kept -------------------------------
    if crate::lock::record(dir, config, "before database move", now)
        .await
        .is_err()
    {
        say(MoveEvent::Warning(
            "could not record what this hub runs — rollback will have nothing to go back to".into(),
        ));
    }
    let kept = crate::generations::take(dir, now).map_err(|e| e.to_string())?;
    let _ = crate::lock::attach_files(dir, &kept);
    undo.kept = Some(kept);

    let mut moved = config.clone();
    moved.db.image = plan.image.clone();
    moved.db.retired.push(plan.data_from.clone());
    if plan.data_to.contains('/') {
        moved.db.mount = Some(plan.data_to.clone());
    } else {
        moved.db.volume_name = plan.data_to.clone();
    }
    let pin = crate::lock::Pin {
        image: plan.image.clone(),
        digest: Some(plan.digest.clone()),
    };
    crate::pins::record(dir, [(DB_COMPOSE_SERVICE.to_string(), pin)].into())
        .map_err(|e| e.to_string())?;
    crate::profile::rewrite(dir, moved.clone(), &[]).map_err(|e| e.to_string())?;

    undo.created = true;
    replay_and_compare(dir, plan, &moved, &dump, &before, say).await?;
    say(MoveEvent::Line(format!(
        "{} tables, every count equal",
        before.len()
    )));
    Ok((moved, before.len()))
}

async fn replay_and_compare(
    dir: &Path,
    plan: &MovePlan,
    config: &HubConfig,
    dump: &Path,
    before: &BTreeMap<String, String>,
    say: &(dyn Fn(MoveEvent) + Send + Sync),
) -> Result<(), String> {
    say(MoveEvent::Step(format!(
        "Starting Postgres {} on {}",
        plan.to, plan.data_to
    )));
    docker(
        dir,
        &[
            "compose",
            "up",
            "-d",
            "--no-deps",
            "--force-recreate",
            DB_COMPOSE_SERVICE,
        ],
        say,
    )
    .await?;
    // Over TCP: a new cluster's init answers on its socket, then restarts the server.
    let started = std::time::Instant::now();
    while !answers_tcp(dir, &config.db.postgres_user).await {
        if started.elapsed() > std::time::Duration::from_secs(300) {
            return Err("the new database did not come up within five minutes".into());
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    let runs = crate::updates::deployed_pg_version(dir, DB_COMPOSE_SERVICE).await;
    if runs.as_deref() != Some(plan.to.as_str()) {
        return Err(format!(
            "the new database runs Postgres {}, not {}",
            runs.as_deref().unwrap_or("(unknown)"),
            plan.to
        ));
    }

    say(MoveEvent::Step("Replaying the dump".into()));
    let user = &config.db.postgres_user;
    let failed = crate::restore::replay_on(dir, DB_COMPOSE_SERVICE, user, dump, &|event| {
        if let crate::restore::RestoreEvent::Line { line, .. } = event {
            say(MoveEvent::Line(line));
        }
    })
    .await
    .map_err(|e| e.to_string())?;
    // A view or a function that did not come across counts no rows.
    if failed > 0 {
        return Err(format!(
            "{failed} statement(s) of the dump failed on the new cluster"
        ));
    }

    say(MoveEvent::Step("Comparing every table's rows".into()));
    let after = counts(dir, user).await?;
    let differ = differences(before, &after);
    if !differ.is_empty() {
        for difference in &differ {
            say(MoveEvent::Line(difference.clone()));
        }
        return Err(format!(
            "{} of {} tables differ after the replay",
            differ.len(),
            before.len()
        ));
    }
    let _ = docker(
        dir,
        &[
            "compose",
            "exec",
            "-T",
            DB_COMPOSE_SERVICE,
            "vacuumdb",
            "-U",
            user,
            "--all",
            "--analyze-only",
        ],
        say,
    )
    .await;
    Ok(())
}

/// Removes the cluster a failed move started: konstruktor's own, never written to by the
/// hub.
async fn discard(
    dir: &Path,
    config: &HubConfig,
    data: &str,
    say: &(dyn Fn(MoveEvent) + Send + Sync),
) {
    let removed = if data.contains('/') {
        match crate::reclaim::resolve_mount(dir, data) {
            Ok(Some(path)) => {
                crate::reclaim::remove_tree(&path, dir, &crate::reclaim::repair_images(config))
                    .map_err(|e| e.to_string())
            }
            _ => Ok(()),
        }
    } else {
        let project = crate::compose::project_name(&dir.to_string_lossy());
        let volume = format!("{project}_{data}");
        docker(dir, &["volume", "rm", &volume], say).await
    };
    if let Err(error) = removed {
        say(MoveEvent::Warning(format!(
            "the new cluster {data} could not be removed ({error})"
        )));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_prerelease_or_another_major_moves_and_nothing_goes_back() {
        assert_eq!(
            must_move("19~beta3-1.pgdg13+1", "19.0-2.pgdg13+1"),
            Ok(true)
        );
        assert_eq!(must_move("18.3-1.pgdg13+1", "19.0-2.pgdg13+1"), Ok(true));
        assert_eq!(must_move("19.0-2.pgdg13+1", "19.1-1.pgdg13+1"), Ok(false));
        assert!(must_move("19.0-2.pgdg13+1", "18.3-1.pgdg13+1").is_err());
    }

    #[test]
    fn the_new_cluster_is_named_for_its_version_beside_the_old() {
        assert_eq!(
            next_data("db_data", "19.0-2.pgdg13+1", &[]),
            "db_data_pg19_0"
        );
        assert_eq!(
            next_data("./db_data_pg19_0", "20.1-1.pgdg13+1", &[]),
            "./db_data_pg20_1"
        );
        let used = ["db_data_pg19_0".to_string()];
        assert_eq!(next_data("db_data", "19.0-2", &used), "db_data_pg19_0_2");
    }

    #[test]
    fn a_count_that_differs_or_a_missing_table_is_named() {
        let before = BTreeMap::from([
            ("a.public.x".to_string(), "3".to_string()),
            ("a.public.y".to_string(), "1".to_string()),
            ("a.public.z".to_string(), "0".to_string()),
        ]);
        let after = BTreeMap::from([
            ("a.public.x".to_string(), "3".to_string()),
            ("a.public.y".to_string(), "0".to_string()),
        ]);
        assert_eq!(
            differences(&before, &after),
            [
                "a.public.y: 1 before, 0 after",
                "a.public.z: 0 before, missing after"
            ]
        );
    }
}
