use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use clap::Args;
use konstruktor_core::config::hub::DB_COMPOSE_SERVICE;
use konstruktor_core::{compose, create, docker, git, profile, registry, status};
use tokio_util::sync::CancellationToken;

use crate::ui;

/// A deployment to act on: a path, a registered name, or — when neither is given — the
/// current directory, if it holds a deployment.
#[derive(Args, Debug, Clone, Default)]
pub struct Target {
    /// The deployment: a path, or a name from `konstruktor list`. Defaults to here.
    #[arg(value_name = "TARGET")]
    pub target: Option<String>,
    /// The deployment, as a flag: every command takes it this way.
    // Beside the positional rather than instead of it: the commands whose positional is
    // something else — a service, a branch, a folder — can only take the deployment as
    // `--in`, and one spelling that works everywhere is worth more than the shorter one.
    #[arg(long = "in", value_name = "TARGET", conflicts_with = "target")]
    pub in_deployment: Option<String>,
}

#[derive(Args, Debug, Clone)]
pub struct CheckoutArgs {
    /// The branch to switch to. Left out, the branches on offer are listed instead.
    pub branch: Option<String>,
    /// The deployment: a path, or a name from `konstruktor list`. Defaults to here.
    // A flag rather than the second positional every other command uses. Two optional
    // positionals of different kinds cannot be told apart — `konstruktor checkout .`
    // would be a request for a branch named `.` — and the branch is what this command is
    // for, so the branch is what gets the positional.
    #[arg(long = "in", value_name = "TARGET")]
    pub in_deployment: Option<String>,
    /// Only this service. By default every checkout in the deployment is switched, which
    /// is what a dev hub following one branch across the services wants.
    #[arg(long)]
    pub service: Option<String>,
}

#[derive(Args, Debug, Clone)]
pub struct DownArgs {
    #[command(flatten)]
    pub target: Target,
    /// Also remove the volumes — the database and everything stored in this deployment.
    /// The same data `purge` deletes.
    #[arg(long)]
    pub volumes: bool,
    /// Answer yes to every confirmation. Required when this is not a terminal.
    #[arg(long, short = 'y')]
    pub yes: bool,
}

#[derive(Args, Debug, Clone)]
pub struct SuperuserArgs {
    /// The service whose admin site the account is for. Each keeps its own database, so
    /// an account made in one is not an account in another.
    pub service: String,
    /// The deployment: a path, or a name from `konstruktor list`. Defaults to here.
    // A flag, for the reason `CheckoutArgs` gives: two optional positionals of different
    // kinds cannot be told apart, and here the service is the one worth the positional.
    #[arg(long = "in", value_name = "TARGET")]
    pub in_deployment: Option<String>,
    /// The account's name. Left out, it is asked for.
    #[arg(long)]
    pub username: Option<String>,
    /// Left out, it is asked for without echoing — which is the only way it does not end
    /// up in the shell's history.
    #[arg(long)]
    pub password: Option<String>,
    /// The account's email address. Optional.
    #[arg(long)]
    pub email: Option<String>,
}

#[derive(Args, Debug, Clone)]
pub struct BackupArgs {
    /// The folder to back up into. A timestamped subfolder is created inside it.
    pub into: PathBuf,
    /// The deployment: a path, or a name from `konstruktor list`. Defaults to here.
    #[arg(long = "in", value_name = "TARGET")]
    pub in_deployment: Option<String>,
}

#[derive(Args, Debug, Clone)]
pub struct RestoreArgs {
    /// The backup folder — the one holding `manifest.json`.
    pub backup: PathBuf,
    /// The deployment to restore into: a path, or a name from `konstruktor list`.
    /// Defaults to here.
    #[arg(long = "in", value_name = "TARGET")]
    pub in_deployment: Option<String>,
    /// Copy the raw database files back instead of replaying the SQL dump. Only into the
    /// same Postgres major.
    #[arg(long)]
    pub raw: bool,
    /// Leave the database alone.
    #[arg(long)]
    pub skip_postgres: bool,
    /// Leave the object storage alone.
    #[arg(long)]
    pub skip_minio: bool,
    /// Answer yes to every confirmation. Required when this is not a terminal.
    #[arg(long, short = 'y')]
    pub yes: bool,
}

#[derive(Args, Debug, Clone)]
pub struct LogsArgs {
    #[command(flatten)]
    pub target: Target,
    /// Only this service.
    #[arg(long)]
    pub service: Option<String>,
    /// How many existing lines to show first. Defaults to 200, or 20 with --follow,
    /// where the point is what happens next rather than what already happened.
    #[arg(long)]
    pub tail: Option<u32>,
    /// Stay attached and print new lines as they arrive. Ctrl-C stops it.
    #[arg(long, short = 'f')]
    pub follow: bool,
}

/// A deployment that was found: where it is, what it is, and its registry entry if it
/// has one.
///
/// The kind matters because a plugin engine is a real deployment with no hub profile.
/// Resolving used to test for the profile alone, so every engine came back as "there is
/// no hub there any more — it was moved or deleted" while its folder sat untouched.
pub struct Resolved {
    pub dir: PathBuf,
    pub kind: profile::DeploymentKind,
    /// Absent when the target was a bare path that was never registered.
    pub record: Option<registry::DeploymentRecord>,
}

impl Target {
    /// A target that was not parsed from this command's own arguments: `--in` on a
    /// command whose positional is something else, or a hub named by another flag.
    pub fn named(target: Option<String>) -> Self {
        Target {
            target,
            in_deployment: None,
        }
    }

    /// What was given, by either spelling. `None` means the current directory.
    pub fn given(&self) -> Option<&str> {
        self.target.as_deref().or(self.in_deployment.as_deref())
    }

    /// Any of the three kinds — for the commands that drive containers, which all have.
    pub fn resolve_any(&self) -> Result<Resolved> {
        let store = registry::load();

        let found = |dir: PathBuf, record: Option<&registry::DeploymentRecord>| {
            let kind = profile::holds_a_deployment(&dir).expect("checked by the caller");
            Resolved {
                dir,
                kind,
                record: record.cloned(),
            }
        };

        match self.given() {
            Some(given) => {
                let as_path = PathBuf::from(given);
                if profile::holds_a_deployment(&as_path).is_some() {
                    let record = registry::find_by_path(&store, &as_path.to_string_lossy());
                    return Ok(found(as_path, record));
                }
                if let Some(record) = registry::find_by_name(&store, given) {
                    let path = PathBuf::from(&record.path);
                    if profile::holds_a_deployment(&path).is_some() {
                        return Ok(found(path, Some(record)));
                    }
                    // A registered deployment whose folder has since been deleted or
                    // moved. Saying so beats a bare "no such file", which reads as a bug.
                    bail!(
                        "`{given}` is registered at {}, but there is nothing there any more — it was moved or deleted.",
                        record.path
                    );
                }
                if as_path.exists() {
                    bail!("{given} does not hold a deployment")
                }
                bail!("no deployment called `{given}`, and no folder at that path")
            }
            None => {
                let here = std::env::current_dir().context("reading the current directory")?;
                if profile::holds_a_deployment(&here).is_some() {
                    let record = registry::find_by_path(&store, &here.to_string_lossy());
                    return Ok(found(here, record));
                }
                bail!(
                    "this directory holds no deployment. Name one — `konstruktor list` \
                     shows what is registered — or give a path."
                )
            }
        }
    }

    /// A hub specifically, for the commands that read its profile.
    ///
    /// The other two kinds are refused by name rather than by a missing file, and the
    /// refusal says what *does* work on them — the alternative is a user concluding their
    /// engine is corrupt.
    /// A deployment kept by its profile: a hub, or a coordination server — which is built,
    /// pinned, backed up and updated as a hub of no services is.
    pub fn resolve(&self) -> Result<PathBuf> {
        let resolved = self.resolve_any()?;
        match resolved.kind {
            profile::DeploymentKind::Hub => Ok(resolved.dir),
            profile::DeploymentKind::Coord if profile::holds_a_hub(&resolved.dir) => {
                Ok(resolved.dir)
            }
            other => bail!(
                "{} is a {}, which has no hub profile. `up`, `stop`, `down`, `pull`, \
                 `ps`, `logs`, `restart`, `status`, `report`, `destroy`, `purge` and \
                 `forget` work on it; this command does not.",
                resolved.dir.display(),
                other.label()
            ),
        }
    }

    /// A hub, and nothing else: for what only a hub has — services, a coordination server
    /// it is connected to, source checkouts.
    pub fn resolve_hub(&self) -> Result<PathBuf> {
        let dir = self.resolve()?;
        if profile::profile_is_a_coord(&dir) {
            bail!(
                "{} is a coordination server: it runs no services and connects to nobody. \
                 This command is for hubs.",
                dir.display()
            );
        }
        Ok(dir)
    }
}

pub async fn doctor(json: bool, fix: bool, yes: bool) -> Result<()> {
    let probe = docker::probe().await;
    let git = git::probe();

    if json {
        // Both probes whole, rather than the table's rendering of them: a script wants
        // the verdict and the versions, not the words this prints.
        return ui::emit_json(&serde_json::json!({
            "engine": probe,
            "git": git,
            "ready": probe.is_ready(),
        }));
    }

    ui::say("");
    let rows = vec![
        (
            // The engine names itself: on a Podman machine a row labelled "docker"
            // reporting Podman's version is just confusing.
            probe
                .engine
                .map(|engine| engine.binary_name())
                .unwrap_or("docker")
                .to_string(),
            probe
                .cli_version
                .clone()
                .unwrap_or_else(|| "not found".into()),
        ),
        (
            "compose".to_string(),
            probe
                .compose_version
                .clone()
                .unwrap_or_else(|| "not found".into()),
        ),
        (
            "daemon".to_string(),
            if probe.daemon {
                probe
                    .api_version
                    .clone()
                    .map(|v| format!("API {v}"))
                    .unwrap_or_else(|| "answering".into())
            } else {
                "not answering".into()
            },
        ),
        // Reported, never required: git is only needed for a dev hub, and a plain
        // deployment runs published images without it. It must not decide the verdict.
        (
            "git".to_string(),
            git.cli_version.clone().unwrap_or_else(|| {
                if git.cli {
                    "installed".into()
                } else {
                    "not found".into()
                }
            }),
        ),
    ];
    ui::table(&rows);
    ui::say("");

    if probe.is_ready() {
        ui::ok(&format!("{} is ready.", probe.engine_label()));
        if !git.is_ready() {
            ui::step(&ui::dim(
                "git is not installed. Hubs do not need it — only a dev hub, which checks \
                 the services' source out and mounts it into the containers, does.",
            ));
        }
        ui::say("");
        return Ok(());
    }

    // The remedies are the core's, and the same data the desktop app's setup panel
    // renders — so what `doctor` offers and what the app offers cannot drift apart.
    show_remedies(&probe);

    if !fix {
        if probe.remedies.iter().any(has_runnable_step) {
            ui::step("Run `konstruktor doctor --fix` to apply the recommended remedy.");
            ui::say("");
        }
        // The three failures have three different remedies, worded once in the core.
        return Err(anyhow!(create::CreateError::Docker(
            create::describe_docker(&probe)
        )));
    }

    apply_remedy(&probe, yes).await
}

/// Prints every remedy as numbered steps: the recommended one, then the alternatives.
fn show_remedies(probe: &docker::DockerProbe) {
    use konstruktor_core::remedy::Step;

    for remedy in &probe.remedies {
        ui::say("");
        let heading = if remedy.primary {
            ui::bold(&remedy.title)
        } else {
            format!("{} {}", ui::dim("or"), ui::bold(&remedy.title))
        };
        ui::say(&format!("  {heading}"));
        if !remedy.body.trim().is_empty() {
            ui::step(&ui::dim(&remedy.body));
        }
        for step in &remedy.steps {
            match step {
                Step::OpenUrl { label, url } => ui::step(&format!("{label}: {}", ui::dim(url))),
                Step::CopyCommand { label, command } => {
                    ui::step(&format!("{label}:"));
                    ui::step(&format!("    {}", ui::bold(command)));
                }
                Step::RunInstaller { label, installer } => {
                    ui::step(&format!("{label}:"));
                    ui::step(&format!("    {}", ui::bold(installer.command())));
                }
                Step::StartEngine { label, .. } => ui::step(label),
                Step::Note { text } => ui::step(&ui::dim(text)),
            }
        }
    }
    ui::say("");
}

/// Whether this remedy has a step the CLI could carry out itself, as opposed to one the
/// user has to paste — a Linux install needs `sudo`, and that stays theirs.
fn has_runnable_step(remedy: &konstruktor_core::remedy::Remedy) -> bool {
    use konstruktor_core::remedy::Step;
    remedy
        .steps
        .iter()
        .any(|s| matches!(s, Step::RunInstaller { .. } | Step::StartEngine { .. }))
}

/// `doctor --fix`: run the recommended remedy's runnable steps.
async fn apply_remedy(probe: &docker::DockerProbe, yes: bool) -> Result<()> {
    use konstruktor_core::remedy::{self, Step};

    let Some(remedy) = probe.remedies.iter().find(|r| has_runnable_step(r)) else {
        bail!(
            "nothing here can be fixed automatically — the steps above need a terminal \
             and, on Linux, your own sudo"
        );
    };

    if !yes {
        if !ui::is_interactive() {
            bail!("`--fix` installs software. Pass --yes to confirm.");
        }
        let confirmed = inquire::Confirm::new(&format!("Apply “{}”?", remedy.title))
            .with_default(false)
            .prompt()
            .unwrap_or(false);
        if !confirmed {
            ui::say("");
            ui::step("Left alone.");
            ui::say("");
            return Ok(());
        }
    }

    let cancel = CancellationToken::new();
    let on_signal = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            on_signal.cancel();
        }
    });

    ui::say("");
    for step in &remedy.steps {
        match step {
            Step::RunInstaller { installer, .. } => {
                // The same executor the desktop app runs, streaming the same lines.
                let outcome = remedy::install(*installer, &cancel, &|line| {
                    if line.stage {
                        ui::say("");
                        ui::step(&ui::bold(&line.line));
                    } else {
                        ui::say(&format!("    {}", ui::dim(&line.line)));
                    }
                })
                .await
                .map_err(|e| anyhow!("{e}"))?;

                if outcome.cancelled {
                    ui::say("");
                    ui::step("Cancelled.");
                    ui::say("");
                    return Ok(());
                }
                if !outcome.ok {
                    bail!(
                        "{}",
                        outcome
                            .message
                            .unwrap_or_else(|| "the installer failed".into())
                    );
                }
                if outcome.needs_reboot {
                    ui::say("");
                    ui::warn("Windows has to restart before the engine can start.");
                }
            }
            Step::StartEngine { target, .. } => {
                ui::step(&format!("Starting {}…", target.label()));
                remedy::launch(*target).await.map_err(|e| anyhow!("{e}"))?;
            }
            // Everything else is for a human: a page to read, or a command needing sudo.
            _ => {}
        }
    }

    ui::say("");
    ui::progress("Checking again…");
    let after = docker::probe().await;
    ui::end_progress();
    if after.is_ready() {
        ui::ok(&format!("{} is ready.", after.engine_label()));
        ui::say("");
        Ok(())
    } else {
        ui::say("");
        bail!(
            "still not ready — {}. It may need a moment, or a new terminal.",
            create::describe_docker(&after)
        )
    }
}

/// The dev hub's checkouts: what branch each is on, and how to move them.
///
/// One command rather than a `branch` and a `checkout`: without a branch it lists, with
/// one it switches. The switch refuses over uncommitted work, and says so per service
/// rather than stopping at the first — a partial answer here is worse than a full report.
pub fn checkout(args: &CheckoutArgs) -> Result<()> {
    let dir = Target::named(args.in_deployment.clone()).resolve_hub()?;
    let profile = profile::read_profile(&dir)?;
    let checkouts = git::checkouts(&dir, &profile.config);

    if checkouts.is_empty() {
        bail!(
            "this deployment runs published images, so there is nothing to check out. \
             A dev hub is created with `konstruktor hub create --dev`."
        )
    }

    // The mistake the flag above exists to prevent, caught rather than acted on: without
    // this, `konstruktor checkout .` would try to put every service on a branch named `.`
    // and report five identical failures instead of the one useful sentence.
    if let Some(given) = args.branch.as_deref().map(str::trim) {
        if given == "." || given == ".." || given.contains('/') && Path::new(given).exists() {
            bail!("`{given}` looks like a folder. Name the deployment with `--in {given}`.")
        }
    }

    let Some(branch) = args
        .branch
        .as_deref()
        .map(str::trim)
        .filter(|b| !b.is_empty())
    else {
        ui::say("");
        for checkout in &checkouts {
            let state = match (&checkout.error, &checkout.branch) {
                (Some(error), _) => error.clone(),
                (None, Some(branch)) => {
                    format!(
                        "{branch}{}",
                        if checkout.dirty {
                            " (uncommitted changes)"
                        } else {
                            ""
                        }
                    )
                }
                (None, None) => "detached HEAD".to_string(),
            };
            ui::say(&format!("  {}", ui::bold(&checkout.service)));
            ui::say(&format!("    {}", ui::dim(&state)));

            // Nothing to offer for a checkout that could not be read, and asking git
            // anyway only prints a second, worse phrasing of the same problem.
            if checkout.error.is_none() {
                match git::branches(Path::new(&checkout.path)) {
                    Ok(names) => ui::say(&format!("    {}", ui::dim(&names.join("  ")))),
                    Err(error) => ui::say(&format!("    {}", ui::dim(&error))),
                }
            }
        }
        ui::say("");
        return Ok(());
    };

    let wanted: Vec<_> = match &args.service {
        Some(name) => {
            let found: Vec<_> = checkouts.iter().filter(|c| &c.service == name).collect();
            if found.is_empty() {
                bail!("this deployment has no checkout for `{name}`")
            }
            found
        }
        None => checkouts.iter().collect(),
    };

    ui::say("");
    let mut moved: Vec<&str> = Vec::new();
    let mut failed: Vec<&str> = Vec::new();
    for checkout in wanted {
        match git::switch_branch(&checkout.service, Path::new(&checkout.path), branch) {
            Ok(()) => {
                moved.push(&checkout.service);
                ui::ok(&format!("{} is on {branch}", checkout.service));
            }
            Err(error) => {
                failed.push(&checkout.service);
                ui::warn(&format!("{}: {error}", checkout.service));
            }
        }
    }
    ui::say("");

    if !failed.is_empty() {
        // Saying only what failed would understate it: the rest of the hub *did* move,
        // so the deployment is now split across two branches. That is a state worth
        // spelling out, because the way out of it is to name the services explicitly.
        if moved.is_empty() {
            bail!("nothing moved; {} was left where it was", failed.join(", "))
        }
        bail!(
            "this hub is now split: {} moved to {branch}, {} did not. Fix the ones that \
             refused, or put the others back with `--service`.",
            moved.join(", "),
            failed.join(", "),
        )
    }
    // The containers hold whatever they loaded at start; the code on disk is not what is
    // running until they are recreated.
    ui::step(&ui::dim(
        "Recreate the stack with `konstruktor up` for the containers to run this branch.",
    ));
    ui::say("");
    Ok(())
}

pub fn list(json: bool) -> Result<()> {
    let store = registry::load();

    if json {
        return ui::emit_json(&store.deployments);
    }

    if store.deployments.is_empty() {
        ui::say("");
        ui::step("No deployments yet. Create one with `konstruktor hub create`.");
        ui::say("");
        return Ok(());
    }

    ui::say("");
    for record in &store.deployments {
        ui::say(&format!("  {}", ui::bold(&record.name)));
        ui::say(&format!("    {}", ui::dim(&record.path)));
        if let Some(server) = &record.coord_server {
            let identifier = record.identifier.as_deref().unwrap_or("—");
            ui::say(&format!(
                "    {}",
                ui::dim(&format!("{identifier} at {server}"))
            ));
        }
    }
    ui::say("");
    Ok(())
}

/// What a deployment without a hub profile can say about itself: the registry knows its
/// coordination server, and the daemon knows whether its containers are up.
///
/// A plugin engine and a coordination server are both compose projects with no profile to
/// describe, so they get the part of `status` that is true for anything — where it is and
/// what is running.
async fn other_status(resolved: &Resolved) -> Result<()> {
    ui::say("");
    let mut rows = vec![
        ("folder".into(), resolved.dir.to_string_lossy().to_string()),
        ("kind".into(), resolved.kind.label().to_string()),
    ];
    if let Some(record) = &resolved.record {
        rows.push(("name".into(), record.name.clone()));
        if let Some(server) = &record.coord_server {
            rows.push(("coordination".into(), server.clone()));
        }
        if let Some(identifier) = &record.identifier {
            rows.push(("identifier".into(), identifier.clone()));
        }
    }
    if matches!(
        resolved.kind,
        profile::DeploymentKind::Engine | profile::DeploymentKind::App
    ) {
        let attached = match (
            konstruktor_core::engine::attached_hub(&resolved.dir),
            konstruktor_core::engine::attached_network(&resolved.dir),
        ) {
            (Some(hub), _) => hub.name,
            (None, Some(network)) => format!("network {network} (no registered hub owns it)"),
            (None, None) => "no hub — plugins run on the engine's own network".into(),
        };
        rows.push(("attached to".into(), attached));

        let mesh = match konstruktor_core::engine::engine_mesh(&resolved.dir) {
            None => "not on a mesh".to_string(),
            Some(mesh) => {
                match konstruktor_core::hubhealth::from_sidecar_service(&resolved.dir, &mesh.host)
                    .await
                {
                    Some(m) if m.connected => format!(
                        "connected as {}",
                        m.hostname
                            .or(m.ipv4)
                            .unwrap_or_else(|| mesh.hostname.clone())
                    ),
                    Some(_) => "not connected".to_string(),
                    None => format!("joins as {} — sidecar not running", mesh.hostname),
                }
            }
        };
        rows.push(("mesh".into(), mesh));
    }
    if resolved.kind == profile::DeploymentKind::Coord {
        if let Ok(profile) = profile::read_profile(&resolved.dir) {
            rows.extend(coord_rows(&resolved.dir, &profile.config));
        }
    }
    if resolved.kind == profile::DeploymentKind::App {
        if let Ok(record) = konstruktor_core::apps::read_app_record(&resolved.dir) {
            rows.push((
                "release".into(),
                format!("{} {}", record.app.identifier, record.app.version),
            ));
            if let Some(organization) = record.app.organization {
                rows.push(("organization".into(), organization));
            }
            // Asked of the registry; a machine offline just does not say.
            if let Some(newer) = konstruktor_core::apps::available_update(&resolved.dir).await {
                rows.push((
                    "update".into(),
                    format!("{newer} is out — konstruktor app update"),
                ));
            }
        }
    }
    ui::table(&rows);
    report_containers(&resolved.dir).await;
    ui::say("");
    Ok(())
}

/// What `status` says of a coordination server beyond what it says of any deployment: where
/// it is reached, what its certificate is, its mesh, and who may sign up.
fn coord_rows(
    dir: &std::path::Path,
    config: &konstruktor_core::config::hub::HubConfig,
) -> Vec<(String, String)> {
    use konstruktor_core::config::hub::PublicTls;
    let Some(coord) = config.running_coord() else {
        return Vec::new();
    };
    let mut rows = vec![("address".to_string(), coord.origin.clone())];
    rows.push((
        "certificate".into(),
        match config.public_site().map(|site| &site.tls) {
            None => "none — plain HTTP".into(),
            Some(PublicTls::Acme { ca, .. }) => match ca {
                Some(ca) => format!("obtained by the gateway from {ca}"),
                None => "obtained by the gateway from Let's Encrypt".into(),
            },
            Some(PublicTls::Provided { cert_path, .. }) => {
                match konstruktor_core::tls::installed_certificate(dir, config) {
                    Some(Ok(info)) => {
                        let days = info.days_left(konstruktor_core::tls::now_seconds());
                        let warning = if info.expires_soon(konstruktor_core::tls::now_seconds()) {
                            " — renew it, then `konstruktor tls reload`"
                        } else {
                            ""
                        };
                        format!("{cert_path}, {days} days left{warning}")
                    }
                    Some(Err(why)) => format!("{cert_path} — {why}"),
                    None => cert_path.clone(),
                }
            }
        },
    ));
    if let Some(mesh) = &coord.mesh {
        rows.push(("mesh".into(), mesh.url()));
    }
    rows.push((
        "signup".into(),
        if coord.signup.is_open() {
            "open to anybody".into()
        } else {
            // What it was made as. Whether Lok does as it is told is a question for it.
            "closed — an administrator makes accounts (`konstruktor check` asks Lok)".into()
        },
    ));
    rows.push((
        "admin".into(),
        format!(
            "{}/lok/admin/ as {}",
            coord.origin.trim_end_matches('/'),
            config.global_admin
        ),
    ));
    rows
}

/// The container readout both kinds of status end with.
async fn report_containers(dir: &Path) {
    // A nice-to-have: a stopped daemon must not fail `status`.
    match docker::list_deployment_containers(&dir.to_string_lossy()).await {
        Ok(containers) if !containers.is_empty() => {
            let summary = status::run_summary(&containers);
            ui::say("");
            for container in &containers {
                let name = container.service.clone().unwrap_or_else(|| "?".into());
                let state = container.state.clone().unwrap_or_else(|| "unknown".into());
                ui::say(&format!("  {:16}  {}", name, ui::dim(&state)));
            }
            ui::say("");
            ui::step(&format!(
                "{} — {}/{} running.",
                summary.state.label(),
                summary.running,
                summary.total
            ));
        }
        Ok(_) => {
            ui::say("");
            ui::step(&ui::dim("Nothing running."));
        }
        Err(e) => {
            ui::say("");
            ui::step(&ui::dim(&format!("Could not reach docker: {e}")));
        }
    }
}

pub async fn status(target: &Target, json: bool) -> Result<()> {
    let resolved = target.resolve_any()?;
    let dir = resolved.dir.clone();

    if json {
        let containers = docker::list_deployment_containers(&dir.to_string_lossy())
            .await
            .unwrap_or_default();
        // The hub view is the dashboard's own model; the other two kinds have none, and
        // say so with a null rather than by failing.
        let hub = match resolved.kind {
            profile::DeploymentKind::Hub => Some(status::hub_view(&dir)?),
            _ => None,
        };
        let mesh = match &hub {
            Some(view) => {
                konstruktor_core::hubhealth::from_sidecar(&dir, &view.profile.config).await
            }
            None => None,
        };
        let aliases = hub.as_ref().map(advertised_aliases);
        return ui::emit_json(&serde_json::json!({
            "path": dir,
            "kind": resolved.kind,
            "record": resolved.record,
            "hub": hub,
            "mesh": mesh,
            "advertised": aliases,
            "run": status::run_summary(&containers),
            "containers": containers,
        }));
    }

    // An engine has no hub profile to describe — one deployer container is the whole of
    // it — so it gets the part of this that is true for both: where it is and what is up.
    if resolved.kind != profile::DeploymentKind::Hub {
        return other_status(&resolved).await;
    }

    // The same view the dashboard renders, derived in the core — so the two front ends
    // cannot disagree about a hub's gateway address or its release channel.
    let view = status::hub_view(&dir)?;
    let config = &view.profile.config;

    ui::say("");
    let mut rows = vec![
        ("folder".into(), dir.to_string_lossy().to_string()),
        ("gateway".into(), view.gateway_url.clone()),
        ("coordination".into(), config.coord_server.clone()),
        (
            "rekuest".into(),
            if config.rekuest_server.trim() == "local" {
                "runs here".to_string()
            } else {
                config.rekuest_server.clone()
            },
        ),
        (
            "services".into(),
            view.services
                .iter()
                .map(|s| s.id.as_str())
                .collect::<Vec<_>>()
                .join(", "),
        ),
        (
            "channel".into(),
            match (&view.channel.tag, view.channel.tags.len()) {
                (Some(tag), _) => tag.clone(),
                (None, 0) => "not pinned".into(),
                // Worth spelling out rather than blanking: a mixed hub is usually a
                // half-finished update, and the tags are the evidence.
                (None, _) => format!("mixed — {}", view.channel.tags.join(", ")),
            },
        ),
        (
            "storage".into(),
            match view.storage {
                konstruktor_core::config::hub::StorageMode::DockerVolumes => {
                    "docker volumes".into()
                }
                konstruktor_core::config::hub::StorageMode::DeploymentFolder => {
                    "deployment folder".to_string()
                }
            },
        ),
    ];

    // The mesh as the sidecar sees it right now, not just what the profile asks for.
    let mesh_only = status::is_mesh_only(config);
    let mesh = match &view.mesh_hostname {
        None => "not on a mesh".to_string(),
        Some(hostname) => {
            let live = match konstruktor_core::hubhealth::from_sidecar(&dir, config).await {
                Some(m) if m.connected => format!(
                    "connected as {}",
                    m.hostname.or(m.ipv4).unwrap_or_else(|| hostname.clone())
                ),
                Some(_) => "not connected".to_string(),
                None => format!("joins as {hostname} — sidecar not running"),
            };
            if mesh_only {
                format!("{live} · mesh only")
            } else {
                live
            }
        }
    };
    rows.push(("mesh".into(), mesh));

    let containers = docker::list_deployment_containers(&dir.to_string_lossy())
        .await
        .unwrap_or_default();
    let reporter = match &config.reporter {
        Some(reporter) if reporter.enabled => containers
            .iter()
            .find(|c| c.service.as_deref() == Some(reporter.host.as_str()))
            .and_then(|c| c.state.clone())
            .map(|state| format!("reports health — container {state}"))
            .unwrap_or_else(|| "reports health once started".into()),
        _ => "none — connect the hub to report its health".into(),
    };
    rows.push(("reporter".into(), reporter));

    rows.push(("advertised".into(), advertised_aliases(&view).join(", ")));

    if let Some(former) = &view.profile.config.former_plugin_engine {
        if konstruktor_core::engine::attached_to(&dir).is_empty() {
            rows.push((
                "plugin engine".into(),
                format!(
                    "none beside it since the engine left the hub — konstruktor engine create \
                     --hub {} --identifier {former}",
                    dir.to_string_lossy()
                ),
            ));
        }
    }
    if view.connected.is_empty() {
        rows.push((
            "connected".into(),
            if view.profile.config.running_lok().is_some() {
                "to the coordination server it runs".into()
            } else {
                "nowhere yet — `konstruktor hub connect --server …`".into()
            },
        ));
    } else {
        rows.push((
            "connected".into(),
            format!(
                "{} as {}",
                view.coord_server.clone().unwrap_or_default(),
                view.identifier.clone().unwrap_or_default()
            ),
        ));
        for connection in &view.connected {
            rows.push((
                "organization".into(),
                format!(
                    "{} since {}",
                    connection
                        .organization
                        .clone()
                        .unwrap_or_else(|| "?".into()),
                    connection.authorized_at
                ),
            ));
        }
    }

    let frozen = konstruktor_core::freeze::frozen(&dir);
    if let Some(since) = frozen.values().map(|held| held.at).min() {
        rows.push((
            "frozen".into(),
            format!(
                "{} since {} — `konstruktor unfreeze` releases",
                frozen.keys().cloned().collect::<Vec<_>>().join(", "),
                konstruktor_core::backup::timestamp(since)
            ),
        ));
    }

    ui::table(&rows);
    report_containers(&dir).await;

    ui::say("");
    Ok(())
}

/// What the hub hands the coordination server as its addresses, per service and for the
/// S3 datalayer: the recorded hosts, the mesh node, and — mesh-only — the in-network
/// gateway. Mirrors `build_hub_request`, as words.
fn advertised_aliases(view: &status::HubView) -> Vec<String> {
    let config = &view.profile.config;
    let port = view.advertised_port;
    let mut aliases: Vec<String> = view
        .advertised_hosts
        .iter()
        .map(|h| format!("{}:{port}", h.host))
        .collect();
    if config.mesh.as_ref().is_some_and(|m| m.enabled) {
        aliases.push("the mesh node (filled in by the coordination server)".into());
    }
    if status::is_mesh_only(config) {
        aliases.push(format!("{} inside Docker", config.gateway.host));
    }
    if aliases.is_empty() {
        aliases.push("nothing yet — connect the hub".into());
    }
    aliases
}

/// Runs a compose subcommand in the deployment folder, streaming its output through.
pub fn compose(target: &Target, args: Vec<&str>, verb: &str) -> Result<()> {
    let dir = target.resolve_any()?.dir;
    ui::say("");
    ui::step(&format!("{verb} {}…", ui::bold(&dir.to_string_lossy())));

    let status = konstruktor_core::docker::command()
        .args(&args)
        .current_dir(&dir)
        .status()
        .context("running docker")?;

    ui::say("");
    if status.success() {
        ui::ok("Done.");
        ui::say("");
        Ok(())
    } else {
        bail!("docker {} exited with {}", args.join(" "), status)
    }
}

/// `konstruktor check`: every service, through every advertised address this machine
/// can reach. Exits non-zero when a reachable address has a service that does not answer;
/// an address that is simply not reachable from here is reported, not failed.
#[derive(Args, Debug, Clone)]
pub struct WaitArgs {
    #[command(flatten)]
    pub target: Target,
    /// How long to wait, in seconds, before giving up.
    #[arg(long, default_value_t = 600, value_name = "SECONDS")]
    pub timeout: u64,
}

/// `konstruktor wait`: blocks until every endpoint a client opens answers, or fails when
/// the time is up. What a script runs between `up` and connecting an app.
pub async fn wait(args: WaitArgs, json: bool) -> Result<()> {
    let dir = args.target.resolve()?;
    let profile = konstruktor_core::profile::read_profile(&dir)?;

    if !json {
        ui::say("");
    }
    let narrate = |endpoints: &[konstruktor_core::ready::Endpoint]| {
        if json {
            return;
        }
        let waiting: Vec<&str> = endpoints
            .iter()
            .filter(|e| !e.ready)
            .map(|e| e.name.as_str())
            .collect();
        if !waiting.is_empty() {
            ui::progress(&ui::dim(&format!("Waiting for {}…", waiting.join(", "))));
        }
    };
    let endpoints = konstruktor_core::ready::wait(
        &profile.config,
        std::time::Duration::from_secs(args.timeout),
        &narrate,
    )
    .await
    .map_err(|e| anyhow!("{e}"))?;
    let ready = endpoints.iter().all(|e| e.ready);

    if json {
        ui::emit_json(&endpoints)?;
    } else {
        ui::end_progress();
        for endpoint in &endpoints {
            let line = format!("{} — {}", endpoint.name, endpoint.url);
            if endpoint.warning {
                ui::warn(&format!(
                    "{line}: {}",
                    endpoint.detail.as_deref().unwrap_or_default()
                ));
            } else if endpoint.ready {
                ui::ok(&line);
            } else {
                ui::warn(&match (&endpoint.detail, endpoint.status) {
                    (Some(detail), _) => format!("{line}: {detail}"),
                    (None, Some(status)) => format!("{line} answered {status}"),
                    (None, None) => format!("{line} did not answer"),
                });
            }
        }
        ui::say("");
    }
    if !ready {
        // Something that answered wrongly is its own explanation, and no log has it.
        if let Some(detail) = endpoints.iter().find_map(|e| e.detail.clone()) {
            bail!("{detail}");
        }
        bail!(
            "not everything answered within {}s — `konstruktor logs` says why",
            args.timeout
        );
    }
    Ok(())
}

pub async fn gateway(target: &Target, json: bool) -> Result<()> {
    // A hub, by name: the addresses come from its profile, which nothing else has.
    let dir = target.resolve()?;
    let profile = konstruktor_core::profile::read_profile(&dir)?;
    if profile.config.is_coord() {
        return check_coord(&profile.config, json).await;
    }
    let aliases = konstruktor_core::gateway_check::check(&dir, &profile.config).await;

    if json {
        println!("{}", serde_json::to_string_pretty(&aliases)?);
    } else {
        ui::say("");
        if aliases.is_empty() {
            // Nothing to ask — and why depends on the hub.
            let authorized = konstruktor_core::credentials::read_credentials(&dir).is_some();
            ui::step(if !authorized {
                "This hub advertises no address yet — connect it first."
            } else if status::is_mesh_only(&profile.config) {
                "This hub is reached over the mesh alone, and the sidecar is not running to \
                 say its name — start the hub, then check again."
            } else {
                "This hub advertises no address this machine could name."
            });
        }
        for alias in &aliases {
            let label = format!("{}:{} ({})", alias.host, alias.port, alias.kind);
            if !alias.reachable {
                ui::step(&ui::dim(&format!(
                    "{label} — {}",
                    alias
                        .detail
                        .as_deref()
                        .unwrap_or("not reachable from this machine")
                )));
                continue;
            }
            ui::step(&ui::bold(&label));
            for service in &alias.services {
                let line = format!(
                    "{} {}",
                    service.service,
                    service
                        .detail
                        .clone()
                        .or_else(|| service.status.map(|s| s.to_string()))
                        .unwrap_or_default()
                );
                if service.healthy {
                    ui::ok(&line);
                } else {
                    ui::fail(&line);
                }
            }
        }
        ui::say("");
    }

    let broken = aliases
        .iter()
        .filter(|a| a.reachable)
        .any(|a| a.services.iter().any(|s| !s.healthy));
    if broken {
        bail!("some services do not answer on an address this hub advertises");
    }
    Ok(())
}

/// `konstruktor check` on a coordination server: every endpoint, asked the way a client
/// elsewhere asks — its names as DNS resolves them, its certificate verified.
async fn check_coord(config: &konstruktor_core::config::hub::HubConfig, json: bool) -> Result<()> {
    let endpoints = konstruktor_core::ready::check(config)
        .await
        .map_err(|e| anyhow!("{e}"))?;
    if json {
        ui::emit_json(&endpoints)?;
    } else {
        ui::say("");
        for endpoint in &endpoints {
            let line = format!("{} — {}", endpoint.name, endpoint.url);
            if endpoint.ready {
                ui::ok(&line);
            } else {
                ui::fail(&match (&endpoint.detail, endpoint.status) {
                    (Some(detail), _) => format!("{line}: {detail}"),
                    (None, Some(status)) => format!("{line} answered {status}"),
                    (None, None) => format!("{line} did not answer"),
                });
            }
        }
        ui::say("");
    }
    if endpoints.iter().any(|e| !e.ready) {
        bail!("the coordination server does not answer everywhere a client asks");
    }
    Ok(())
}

/// `konstruktor up`: the same start the desktop app runs — the database guard, the mesh
/// sidecar's networks, and the reporter fallback. See `konstruktor_core::start`.
pub async fn up(target: &Target) -> Result<()> {
    let dir = target.resolve_any()?.dir;
    ui::say("");
    ui::step(&format!("Starting {}…", ui::bold(&dir.to_string_lossy())));

    let print = |line: konstruktor_core::compose::ComposeLine| {
        if line.stderr {
            eprintln!("  {}", ui::dim(&line.line));
        } else {
            println!("  {}", line.line);
        }
    };
    let report = konstruktor_core::start::start(&dir, &print).await?;

    ui::say("");
    for warning in &report.warnings {
        ui::warn(warning);
    }
    ui::ok("Done.");
    ui::say("");
    Ok(())
}

pub fn down(args: DownArgs) -> Result<()> {
    if args.volumes && !args.yes {
        // The only destructive path there is, so it is the only one that asks.
        if !ui::is_interactive() {
            bail!(
                "`down --volumes` deletes the database and everything stored in this \
                 deployment. Pass --yes to confirm."
            );
        }
        let dir = args.target.resolve_any()?.dir;
        ui::say("");
        ui::warn(&format!(
            "This deletes the database and object storage in {}. It cannot be undone.",
            dir.to_string_lossy()
        ));
        let confirmed = inquire::Confirm::new("Delete the data?")
            .with_default(false)
            .prompt()
            .unwrap_or(false);
        if !confirmed {
            ui::say("");
            ui::step("Left alone.");
            ui::say("");
            return Ok(());
        }
    }

    // The apps the plugin engine started are no part of the compose project: they go
    // first, or the hub's network stays up under them.
    let dir = args.target.resolve_any()?.dir;
    let removed = konstruktor_core::docker::remove_plugin_containers(&dir)
        .map_err(|e| anyhow!("Could not remove the apps the plugin engine started: {e}"))?;
    if removed > 0 {
        ui::say("");
        ui::step(&format!(
            "Removed {removed} app container(s) the plugin engine started."
        ));
    }

    let argv = if args.volumes {
        compose::down_volumes()
    } else {
        compose::down()
    };
    self::compose(&args.target, argv, "Removing containers for")
}

pub async fn ps(target: &Target, json: bool) -> Result<()> {
    let dir = target.resolve_any()?.dir;

    if json {
        let containers = docker::list_deployment_containers(&dir.to_string_lossy())
            .await
            .map_err(|e| anyhow!("{e}"))?;
        return ui::emit_json(&serde_json::json!({
            "containers": containers,
            "run": status::run_summary(&containers),
        }));
    }

    let status = konstruktor_core::docker::command()
        .args(compose::ps())
        .current_dir(&dir)
        .status()
        .context("running docker")?;
    if !status.success() {
        bail!("docker compose ps exited with {status}");
    }
    Ok(())
}

/// `konstruktor superuser <service>`: an admin account in one running service.
///
/// The same call the desktop app makes: the job the service's image declares for it, run
/// in the service's container. Deliberately not part of
/// creating a hub — the container has to be up and its migrations applied before there
/// is a table to write to.
pub async fn superuser(args: SuperuserArgs) -> Result<()> {
    let dir = Target::named(args.in_deployment.clone()).resolve()?;

    let username = match args.username {
        Some(name) => name,
        None if ui::is_interactive() => inquire::Text::new("Username")
            .with_default("admin")
            .prompt()
            .context("reading the username")?,
        None => bail!("--username is required when this is not a terminal"),
    };

    let password = match args.password {
        Some(password) => password,
        None if ui::is_interactive() => inquire::Password::new("Password")
            .with_display_mode(inquire::PasswordDisplayMode::Masked)
            .prompt()
            .context("reading the password")?,
        None => bail!("--password is required when this is not a terminal"),
    };

    ui::say("");
    ui::step(&format!(
        "Creating {} in {}…",
        ui::bold(username.trim()),
        ui::bold(&args.service)
    ));

    // The service's own complaint — "that username is already taken" and the like — is
    // what comes back on failure, not an exit code.
    compose::run_superuser(
        &dir,
        &args.service,
        &username,
        &password,
        args.email.as_deref(),
    )
    .await
    .map_err(|message| anyhow!("{message}"))?;

    ui::say("");
    ui::ok(&format!(
        "{} can now sign in to {}'s admin site.",
        username.trim(),
        args.service
    ));
    ui::say("");
    Ok(())
}

pub fn logs(args: LogsArgs) -> Result<()> {
    let dir = args.target.resolve_any()?.dir;
    let tail = args.tail.unwrap_or(if args.follow { 20 } else { 200 });
    let argv = compose::logs_following(args.service.as_deref(), tail, args.follow);

    let status = konstruktor_core::docker::command()
        .args(&argv)
        .current_dir(&dir)
        .status()
        .context("running docker")?;

    // Ctrl-C is how a follow is *meant* to end. The terminal sends SIGINT to the whole
    // foreground group, so compose exits 130 — reporting that as a failure would make
    // every successful `logs -f` look like one.
    if args.follow && was_interrupted(&status) {
        ui::say("");
        return Ok(());
    }
    if !status.success() {
        bail!("docker {} exited with {status}", argv.join(" "));
    }
    Ok(())
}

/// Whether a child died because the terminal sent SIGINT to the foreground group.
///
/// The signal, and only the signal. A process killed by one has no exit code at all, so
/// there is nothing to be gained by also accepting 130 — and something to lose: a command
/// that genuinely exits 130 for its own reasons would be reported as a clean stop.
#[cfg(unix)]
fn was_interrupted(status: &std::process::ExitStatus) -> bool {
    use std::os::unix::process::ExitStatusExt;
    status.signal() == Some(2)
}

#[cfg(not(unix))]
fn was_interrupted(status: &std::process::ExitStatus) -> bool {
    // Windows has no signal to read; Ctrl-C surfaces as this status.
    status.code() == Some(130) || status.code() == Some(0xC000_013A_u32 as i32)
}

/// `konstruktor backup <folder>`: a `pg_dumpall`, a copy of the database files, a copy of
/// the object storage, and the deployment's own configuration, in a timestamped folder.
///
/// The copies run in a container with `rsync` — the data is in a Docker volume by
/// default, which nothing on the host can read directly. See `konstruktor_core::backup`.
pub async fn backup(args: BackupArgs) -> Result<()> {
    use konstruktor_core::backup::{self, BackupEvent, BackupRequest};

    let dir = Target::named(args.in_deployment.clone()).resolve()?;
    let request = BackupRequest {
        dir,
        target: args.into.clone(),
    };

    ui::say("");
    ui::step(&format!(
        "Backing {} up into {}…",
        ui::bold(&request.dir.to_string_lossy()),
        ui::bold(&request.target.to_string_lossy())
    ));

    let report = backup::run(&request, &|event| match event {
        BackupEvent::Step { title, .. } => {
            ui::say("");
            ui::step(&title);
        }
        BackupEvent::Line { line, .. } => ui::say(&ui::dim(&format!("  {line}"))),
        BackupEvent::Skipped { reason, .. } => ui::warn(&format!("skipped — {reason}")),
    })
    .await?;

    ui::say("");
    ui::ok(&format!("Backup written to {}", report.path));
    for warning in &report.warnings {
        ui::warn(warning);
    }
    ui::say("");
    // The one line a script wants.
    println!("{}", report.path);
    Ok(())
}

/// `konstruktor restore <backup>`: the plan first — what the backup holds against what
/// this hub runs — then, once confirmed, the restore and the health check.
pub async fn restore(args: RestoreArgs) -> Result<()> {
    use konstruktor_core::restore::{self, DbMethod, RestoreEvent, RestoreRequest, Verdict};

    let dir = Target::named(args.in_deployment.clone()).resolve()?;
    let request = RestoreRequest {
        dir,
        backup: args.backup.clone(),
        method: if args.raw {
            DbMethod::Raw
        } else {
            DbMethod::Dump
        },
        restore_postgres: !args.skip_postgres,
        restore_minio: !args.skip_minio,
    };

    ui::say("");
    ui::step(&format!(
        "Comparing {} with {}…",
        ui::bold(&request.backup.to_string_lossy()),
        ui::bold(&request.dir.to_string_lossy())
    ));
    let plan = restore::plan(&request).await?;

    ui::say("");
    ui::table(&[
        (
            "backup of".into(),
            plan.manifest
                .hub
                .identifier
                .clone()
                .unwrap_or_else(|| "unauthorized hub".into()),
        ),
        (
            "taken".into(),
            konstruktor_core::backup::timestamp(plan.manifest.taken_at),
        ),
        (
            "same hub".into(),
            if plan.same_hub {
                "yes".into()
            } else {
                "no".into()
            },
        ),
    ]);
    ui::say("");
    let mut rows: Vec<(String, String)> = plan
        .services
        .iter()
        .map(|s| {
            (
                s.host.clone(),
                format!(
                    "{}  →  {}  [{}]",
                    s.backup_image,
                    s.deployed_image.as_deref().unwrap_or("not deployed"),
                    match s.verdict {
                        Verdict::Same => "same",
                        Verdict::DifferentTag => "different tag",
                        Verdict::DifferentBuild => "different build",
                        Verdict::MissingInTarget => "MISSING",
                        Verdict::NotResolvable => "same tag",
                    }
                ),
            )
        })
        .collect();
    for extra in &plan.extra_in_target {
        // Not "nothing to restore": on a hub that has been used this service keeps the
        // data it has now while every other one is replaced.
        rows.push((
            extra.as_str().into(),
            "runs here — keeps its current data".into(),
        ));
    }
    rows.push((
        "db".into(),
        format!("{}  →  {}", plan.db.backup_image, plan.db.deployed_image),
    ));
    ui::table(&rows);

    ui::say("");
    for warning in &plan.warnings {
        ui::warn(warning);
    }
    if !plan.blocking.is_empty() {
        for reason in &plan.blocking {
            ui::fail(reason);
        }
        bail!("the restore cannot go ahead");
    }

    if !args.yes {
        if !ui::is_interactive() {
            bail!("this replaces the hub's data; pass -y to confirm without a terminal");
        }
        let ok = inquire::Confirm::new("Replace this hub's data with the backup?")
            .with_default(false)
            .prompt()?;
        if !ok {
            bail!("cancelled");
        }
    }

    let report = restore::run(&request, &|event| match event {
        RestoreEvent::Step { title, .. } => {
            ui::say("");
            ui::step(&title);
        }
        RestoreEvent::Line { line, .. } => ui::say(&ui::dim(&format!("  {line}"))),
        RestoreEvent::Skipped { reason, .. } => ui::warn(&format!("skipped — {reason}")),
        RestoreEvent::Checked {
            service,
            healthy,
            detail,
        } => {
            if healthy {
                ui::ok(&format!("{service}: {detail}"));
            } else {
                ui::fail(&format!("{service}: {detail}"));
            }
        }
    })
    .await?;

    ui::say("");
    for warning in &report.warnings {
        ui::warn(warning);
    }
    if report.all_healthy {
        ui::ok(&format!(
            "Restored, and all {} services answer.",
            report.health.len()
        ));
        ui::say("");
        Ok(())
    } else {
        bail!("restored, but not every service is healthy — see above")
    }
}

#[derive(Args, Debug, Clone)]
pub struct MoveDatabaseArgs {
    #[command(flatten)]
    pub target: Target,
    /// Answer yes to every confirmation. Required when this is not a terminal.
    #[arg(long, short = 'y')]
    pub yes: bool,
}

/// `konstruktor move-database`: onto a Postgres that cannot open the cluster as it is.
pub async fn move_database(args: MoveDatabaseArgs) -> Result<()> {
    let dir = args.target.resolve()?;
    move_database_in(&dir, args.yes).await
}

async fn move_database_in(dir: &std::path::Path, yes: bool) -> Result<()> {
    use konstruktor_core::database_move::{self, MoveEvent};

    let dir = dir.to_path_buf();
    let say = |event: MoveEvent| match event {
        MoveEvent::Step(title) => {
            ui::say("");
            ui::step(&title);
        }
        MoveEvent::Line(line) => ui::say(&ui::dim(&format!("  {line}"))),
        MoveEvent::Warning(message) => ui::warn(&message),
    };
    let plan = database_move::plan(&dir, &say).await?;

    ui::say("");
    ui::table(&[
        ("postgres".into(), format!("{}  →  {}", plan.from, plan.to)),
        ("image".into(), plan.image.clone()),
        (
            "data".into(),
            format!(
                "{}  →  {}  (the old one is kept)",
                plan.data_from, plan.data_to
            ),
        ),
    ]);
    ui::say("");
    if !yes {
        if !ui::is_interactive() {
            bail!("this stops the hub while its database moves; pass -y to confirm without a terminal");
        }
        let ok = inquire::Confirm::new("Stop the hub and move its database?")
            .with_default(false)
            .prompt()?;
        if !ok {
            bail!("cancelled");
        }
    }

    let report = database_move::run(&dir, &plan, &say).await?;
    ui::say("");
    for service in report.health.iter().filter(|h| !h.healthy) {
        ui::fail(&format!("{}: not answering", service.service));
    }
    ui::ok(&format!(
        "Moved to Postgres {}: {} tables, every count equal. The dump is at {}; the old \
         cluster stays in {}.",
        plan.to,
        report.tables,
        report.dump.display(),
        plan.data_from
    ));
    ui::say("");
    Ok(())
}

// --- removing a deployment -------------------------------------------------------------
//
// Three commands because these are three different amounts of destruction, and conflating
// them is how people lose data they meant to keep. `forget` touches no files at all;
// `purge` removes the data and leaves the hub; `destroy` removes everything.

#[derive(Args, Debug, Clone)]
pub struct DestroyArgs {
    #[command(flatten)]
    pub target: Target,
    /// Answer yes to every confirmation. Required when this is not a terminal.
    #[arg(long, short = 'y')]
    pub yes: bool,
    /// Delete what is on this machine without asking the coordination server to remove
    /// the hub. It stays listed there. For a server that is gone, or that refuses.
    #[arg(long)]
    pub local_only: bool,
}

#[derive(Args, Debug, Clone)]
pub struct PurgeArgs {
    #[command(flatten)]
    pub target: Target,
    /// Answer yes to every confirmation. Required when this is not a terminal.
    #[arg(long, short = 'y')]
    pub yes: bool,
}

/// The registry entry behind a target, which the destructive paths are addressed by.
///
/// `destroy` and `purge` take an id rather than a path on purpose — the id is what proves
/// Konstruktor created this folder, and a bare path would let either be pointed at
/// anything. So an unregistered folder is refused here rather than deep inside the core.
fn record_for(
    target: &Target,
) -> Result<(PathBuf, registry::DeploymentRecord, profile::DeploymentKind)> {
    let resolved = target.resolve_any()?;
    let kind = resolved.kind;
    match resolved.record {
        Some(record) => Ok((resolved.dir, record, kind)),
        None => bail!(
            "{} is not a registered deployment, so Konstruktor will not delete it. \
             `konstruktor list` shows what is registered.",
            resolved.dir.display()
        ),
    }
}

/// Prints what an action is about to take, and everything it deliberately will not.
///
/// `server` is what a delete will do about the coordination server; a purge, which
/// leaves the hub and its registration alone, has none.
fn show_plan(
    plan: &konstruktor_core::destroy::DeletionPlan,
    server: Option<konstruktor_core::destroy::ServerSide>,
    kind: profile::DeploymentKind,
) {
    use konstruktor_core::destroy::ServerSide;

    ui::say("");
    if server.is_some() {
        ui::warn(&format!(
            "This deletes the deployment in {}: what Konstruktor wrote there, and \
             nothing else.",
            plan.path
        ));
        for path in &plan.removes {
            ui::step(&ui::dim(&format!("removes {path}")));
        }
        if plan.folder_protected {
            ui::step(&ui::dim(
                "The folder itself stays: it is a home or root directory.",
            ));
        } else {
            ui::step(&ui::dim(
                "The folder itself goes too, if nothing else is in it.",
            ));
        }
    } else {
        ui::warn(&format!("This deletes the data in {}.", plan.path));
    }

    // Only a hub has a profile saying where its data lives. For the other two kinds
    // `DeletionPlan::storage` is the default rather than anything that was determined, so
    // saying it would be a confident sentence about something nothing looked up.
    if kind == profile::DeploymentKind::Hub && plan.storage.uses_volumes() {
        ui::step(&ui::dim(
            "The database and object storage are in docker volumes.",
        ));
    }
    // A delete has already named them, among everything else it removes.
    if server.is_none() {
        for dir in &plan.data_dirs {
            ui::step(&ui::dim(&format!("removes {dir}")));
        }
    }
    // Unpushed work is the one loss nothing can undo, so it is said loudest.
    if !plan.checkouts.is_empty() {
        ui::warn(&format!(
            "{} source checkout(s) here may hold commits that exist nowhere else:",
            plan.checkouts.len()
        ));
        for checkout in &plan.checkouts {
            ui::step(&ui::dim(checkout));
        }
    }
    if plan.on_a_mesh {
        ui::warn(
            "This hub is on a mesh. Its tailnet state is a volume, and the key that \
             joined it was single-use — it cannot simply rejoin.",
        );
    }
    let listed_on = plan
        .coord_server
        .as_deref()
        .unwrap_or("its coordination server");
    match server {
        Some(ServerSide::Deregister) if plan.will_deregister => ui::step(&ui::dim(&format!(
            "It is removed from {listed_on} first. If that fails, nothing is deleted."
        ))),
        Some(ServerSide::LeaveRegistered) if plan.will_deregister => ui::warn(&format!(
            "It stays listed on {listed_on}: --local-only does not ask the server, and \
             afterwards only an administrator there can remove it."
        )),
        Some(_) if plan.was_authorized => ui::step(&ui::dim(&format!(
            "It stays listed on {listed_on}, which this cannot remove it from."
        ))),
        _ => {}
    }
    for skipped in &plan.skipped {
        ui::step(&ui::dim(&format!(
            "left alone: {} — {}",
            skipped.mount, skipped.explanation
        )));
    }
    ui::say("");
}

/// Asks before something irreversible. Typing the name is the desktop app's gate for the
/// one action that removes files the user wrote, and it is worth the keystrokes here too.
fn confirm_destruction(name: &str, yes: bool, by_name: bool, what: &str) -> Result<bool> {
    if yes {
        return Ok(true);
    }
    if !ui::is_interactive() {
        bail!("{what} cannot be undone. Pass --yes to confirm.");
    }
    if by_name {
        let typed = inquire::Text::new(&format!("Type `{name}` to confirm"))
            .prompt()
            .unwrap_or_default();
        if typed.trim() != name {
            return Ok(false);
        }
        return Ok(true);
    }
    Ok(inquire::Confirm::new(what)
        .with_default(false)
        .prompt()
        .unwrap_or(false))
}

/// `konstruktor destroy`: the stack, what Konstruktor wrote into the folder, and the
/// registry entry.
pub async fn destroy(args: DestroyArgs) -> Result<()> {
    use konstruktor_core::deregister::ServerOutcome;
    use konstruktor_core::destroy::{self, ServerSide};

    let server = if args.local_only {
        ServerSide::LeaveRegistered
    } else {
        ServerSide::Deregister
    };
    let (_, record, kind) = record_for(&args.target)?;
    let (_, plan) = destroy::plan(&record)?;
    show_plan(&plan, Some(server), kind);

    if !confirm_destruction(&plan.name, args.yes, true, "Deleting this deployment")? {
        ui::step("Left alone.");
        ui::say("");
        return Ok(());
    }

    ui::step(&format!("Deleting {}…", ui::bold(&plan.name)));
    let done = destroy::delete(&record.id, server).await.map_err(|error| {
        // The way out is a flag, and the core does not know what front end it is in.
        match error {
            destroy::DeleteError::NotDeregistered(_) => {
                anyhow::anyhow!("{error} Pass --local-only to do that.")
            }
            other => other.into(),
        }
    })?;
    ui::say("");
    match done.server {
        ServerOutcome::Removed => ui::ok("removed from the coordination server"),
        ServerOutcome::AlreadyGone => ui::ok("already gone from the coordination server"),
        ServerOutcome::LeftRegistered => ui::warn("still listed on the coordination server"),
        ServerOutcome::NotRegistered => {}
    }
    // Per step, because "what is still on my machine" is the question after a failure.
    for (label, ok) in [
        ("containers, networks and volumes", done.stack_removed),
        ("what Konstruktor wrote into the folder", done.files_removed),
        ("the registry entry", done.forgotten),
    ] {
        if ok {
            ui::ok(&format!("removed {label}"));
        } else {
            ui::fail(&format!("could not remove {label}"));
        }
    }
    // Not a failure either way: what is left was never Konstruktor's to remove.
    if done.folder_removed {
        ui::ok("removed the folder, which held nothing else");
    } else if done.folder_protected {
        ui::step(&ui::dim(&format!(
            "{} is a home or root directory and stays, with everything else in it.",
            done.path
        )));
    } else {
        ui::step(&ui::dim(&format!(
            "{} stays: it also holds {}, which Konstruktor does not recognise as its own.",
            done.path,
            done.left_behind.join(", ")
        )));
    }
    ui::say("");
    Ok(())
}

/// `konstruktor purge`: the data, and nothing else. The hub stays, and can be started
/// again into an empty database.
pub fn purge(args: PurgeArgs) -> Result<()> {
    use konstruktor_core::destroy;

    let (_, record, kind) = record_for(&args.target)?;
    let (_, plan) = destroy::plan(&record)?;
    show_plan(&plan, None, kind);

    if !confirm_destruction(&plan.name, args.yes, false, "Delete the data?")? {
        ui::step("Left alone.");
        ui::say("");
        return Ok(());
    }

    ui::step(&format!("Purging {}…", ui::bold(&plan.name)));
    let purged = destroy::purge_data(&record.id)?;
    ui::say("");
    if purged.stack_removed {
        ui::ok("stack taken down");
    }
    for dir in &purged.removed {
        ui::ok(&format!("removed {dir}"));
    }
    for skipped in &purged.skipped {
        ui::warn(&format!("left {} — {}", skipped.mount, skipped.explanation));
    }
    if purged.removed.is_empty() && !purged.skipped.is_empty() {
        ui::step(&ui::dim("Nothing on the host to remove."));
    }
    ui::say("");
    ui::step("The hub is still here. `konstruktor up` starts it with an empty database.");
    ui::say("");
    Ok(())
}

/// `konstruktor forget`: stop listing it. Nothing on disk is touched.
pub fn forget(target: &Target) -> Result<()> {
    // Looked up in the registry directly, not resolved to a folder: a deployment whose
    // folder was moved or deleted is exactly the one worth forgetting, and resolving it
    // would refuse for that very reason.
    let store = registry::load();
    let given = target.given().unwrap_or(".").to_string();
    let by_path = konstruktor_core::paths::canonical(&given)
        .ok()
        .and_then(|path| registry::find_by_path(&store, &path.to_string_lossy()).cloned());
    let record = registry::find_by_name(&store, &given)
        .cloned()
        .or(by_path)
        .ok_or_else(|| {
            anyhow!("no registered deployment is called `{given}` or lives there — `konstruktor list` shows them")
        })?;
    registry::forget(&record.id).context("writing the registry")?;

    ui::say("");
    ui::ok(&format!("Konstruktor no longer lists {}.", record.name));
    ui::step(&ui::dim(&format!(
        "Everything in {} is untouched.",
        record.path
    )));
    ui::say("");
    Ok(())
}

#[derive(Args, Debug, Clone)]
pub struct RestartArgs {
    /// The service to restart. Left out, every container in the deployment is restarted.
    pub service: Option<String>,
    /// The deployment: a path, or a name from `konstruktor list`. Defaults to here.
    #[arg(long = "in", value_name = "TARGET")]
    pub in_deployment: Option<String>,
}

/// `konstruktor restart [service]`: bounce one container, or all of them.
///
/// A restart rather than a `down`/`up`: the container keeps its identity and its volumes,
/// which is what "it has wedged, kick it" means. Recreating against a newer image is
/// `update`'s job.
pub async fn restart(args: RestartArgs) -> Result<()> {
    let dir = Target::named(args.in_deployment.clone()).resolve_any()?.dir;

    let containers = docker::list_deployment_containers(&dir.to_string_lossy())
        .await
        .map_err(|e| anyhow!("{e}"))?;

    let wanted: Vec<&konstruktor_core::docker::Container> = containers
        .iter()
        .filter(|c| match &args.service {
            Some(service) => c.service.as_deref() == Some(service.as_str()),
            None => true,
        })
        .collect();

    if wanted.is_empty() {
        match &args.service {
            Some(service) => bail!(
                "no container for `{service}` in this deployment — `konstruktor ps` lists \
                 what is running"
            ),
            None => bail!("nothing is running in this deployment"),
        }
    }

    ui::say("");
    for container in wanted {
        let name = container.service.clone().unwrap_or_else(|| "?".into());
        let Some(id) = container.id.as_deref() else {
            ui::warn(&format!("{name} has no container id — skipped"));
            continue;
        };
        ui::progress(&format!("restarting {name}…"));
        match docker::restart_container(id).await {
            Ok(()) => {
                ui::end_progress();
                ui::ok(&name);
            }
            Err(e) => {
                ui::end_progress();
                ui::fail(&format!("{name}: {e}"));
            }
        }
    }
    ui::say("");
    Ok(())
}

#[derive(Args, Debug, Clone)]
pub struct OpenArgs {
    #[command(flatten)]
    pub target: Target,
    /// Open one service's path through the gateway rather than the gateway root.
    #[arg(long)]
    pub service: Option<String>,
    /// Print the address instead of opening it.
    #[arg(long)]
    pub print: bool,
}

/// `konstruktor open`: the hub in a browser.
///
/// The address comes from the same core derivation the dashboard shows, so this can never
/// point somewhere the app would not.
pub fn open(args: OpenArgs) -> Result<()> {
    let dir = args.target.resolve()?;
    let view = status::hub_view(&dir)?;

    let url = match &args.service {
        Some(service) => {
            let found = view
                .services
                .iter()
                .find(|s| s.id == *service || s.host == *service);
            match found {
                Some(service) => service.url.clone(),
                None => bail!(
                    "this hub runs no service called `{service}` — it runs {}",
                    view.services
                        .iter()
                        .map(|s| s.id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            }
        }
        None => view.gateway_url.clone(),
    };

    // The address goes to stdout either way: it is the machine-readable answer, and a
    // browser that fails to open must not take it with it.
    println!("{url}");
    if !args.print {
        ui::open_in_browser(&url);
    }
    Ok(())
}

#[derive(Args, Debug, Clone)]
pub struct UpdateArgs {
    #[command(flatten)]
    pub target: Target,
    /// Report what an update would do, and change nothing about the hub: the new releases
    /// are fetched and asked for their version, the config keys they would be written
    /// differently and the migrations they bring.
    #[arg(long)]
    pub check: bool,
    /// Only this service. By default every service with something newer is updated.
    #[arg(long)]
    pub service: Option<String>,
    /// Also move the infrastructure — database, cache, gateway, object storage. Left out,
    /// only the hub's own services are updated. Where the infrastructure is pinned to a
    /// version, this also offers the newer versions its registry publishes.
    #[arg(long)]
    pub infra: bool,
    /// With `--infra`: when the database's new image cannot open its data (another
    /// Postgres major, or a prerelease's release), move it as `konstruktor move-database`
    /// does, after the rest of the update. Left out, the database stays where it is.
    #[arg(long, requires = "infra")]
    pub move_database: bool,
    /// Also move services to the newest major their repository publishes. Left out, a
    /// service stays on the major it runs and a newer one is only told: a major is where
    /// a service stops reading what it read. `--service` narrows it to one.
    #[arg(long)]
    pub major: bool,
    /// Do not back the hub up first. Migrations run on start and are one-way, so this
    /// gives up the only way back.
    #[arg(long)]
    pub no_backup: bool,
    /// Where the backup taken first goes. Defaults to a `konstruktor-backups` folder
    /// beside the deployment.
    #[arg(long, value_name = "FOLDER")]
    pub backup_into: Option<PathBuf>,
    /// Answer yes to every confirmation. Required when this is not a terminal.
    #[arg(long, short = 'y')]
    pub yes: bool,
}

/// `konstruktor update`: pull and recreate only what actually moved.
///
/// `pull` fetches every image whether or not anything changed, and leaves the running
/// containers on the old ones until the next `up`. This asks each registry whether the tag
/// has moved, then recreates just those services — which is what the dashboard's update
/// card has always done and the CLI could not.
pub async fn update(args: UpdateArgs, json: bool) -> Result<()> {
    use konstruktor_core::updates::{self, UpstreamState};

    let dir = args.target.resolve()?;

    if !json {
        ui::say("");
        ui::progress("Asking the registries what has moved…");
    }
    // Konstruktor's own release is asked for beside them: a release of a service that
    // only a newer Konstruktor runs is not among what the registries answer here.
    let (checks, konstruktor) = tokio::join!(
        updates::for_deployment(&dir),
        konstruktor_core::selfupdate::latest()
    );
    let checks = checks.map_err(|e| anyhow!("{e}"))?;
    if !json {
        ui::end_progress();
    }

    if json {
        // Reporting only: applying updates streams docker's output, which has no place
        // in a JSON document.
        if !args.check {
            bail!("--json reports; pass --check with it, or drop --json to apply");
        }
        return ui::emit_json(&checks);
    }

    let wanted: Vec<&updates::UpstreamCheck> = checks
        .iter()
        .filter(|c| match &args.service {
            Some(service) => c.service == *service,
            None => true,
        })
        .collect();

    if let (Some(service), true) = (&args.service, wanted.is_empty()) {
        bail!("this hub runs no service called `{service}`");
    }

    // The profile decides two things below: which services count as infrastructure, and
    // what versions their pins could move to.
    let config = konstruktor_core::profile::read_profile(&dir)
        .map(|p| p.config)
        .map_err(|e| anyhow!("{e}"))?;
    // With `--infra`, the infrastructure's *pins* are in play as well as its tags. A
    // pinned image never moves on its own — that is what pinning is — so the only way a
    // hub gets a newer Postgres or gateway is by being told which version to move to.
    let advances = match args.infra {
        true => {
            if !json {
                ui::progress("Asking what versions the infrastructure has…");
            }
            let found = updates::advances(&config).await;
            if !json {
                ui::end_progress();
            }
            found
        }
        false => Vec::new(),
    };

    // A newer major of a service is another image, which the profile has to name: taken
    // with `--major`, and otherwise only told.
    let majors: Vec<updates::Advance> = wanted
        .iter()
        .filter_map(|check| {
            Some(updates::Advance {
                service: check.service.clone(),
                from: check.image.clone(),
                to: check.major.clone()?,
            })
        })
        .collect();

    // Held on the build they run: shown as that, and not among what would be updated.
    let frozen = konstruktor_core::freeze::frozen(&dir);
    let rows: Vec<(String, String)> = wanted
        .iter()
        .map(|check| {
            if frozen.contains_key(&check.service) {
                return (check.service.clone(), ui::dim("frozen"));
            }
            let state = match check.state {
                UpstreamState::Current => "up to date".to_string(),
                UpstreamState::Newer => ui::bold("newer available"),
                UpstreamState::Missing => "not pulled yet".to_string(),
                UpstreamState::Unknown => match &check.error {
                    Some(error) => format!("could not check — {error}"),
                    None => "could not check".to_string(),
                },
            };
            (check.service.clone(), state)
        })
        .collect();
    ui::table(&rows);
    ui::say("");
    if let Some(tag) = konstruktor.ok().filter(|tag| {
        konstruktor_core::selfupdate::is_newer(konstruktor_core::selfupdate::version_of(tag))
    }) {
        ui::step(&format!(
            "A newer Konstruktor is published: {} (this is {}). `konstruktor self update` \
             installs it.",
            ui::bold(konstruktor_core::selfupdate::version_of(&tag)),
            konstruktor_core::selfupdate::current()
        ));
        ui::say("");
    }

    // Missing counts: nothing has pulled it yet, so there is something to fetch either way.
    let mut stale: Vec<&updates::UpstreamCheck> = wanted
        .into_iter()
        .filter(|c| matches!(c.state, UpstreamState::Newer | UpstreamState::Missing))
        .filter(|c| !frozen.contains_key(&c.service))
        .collect();
    let (majors, advances) = match args.major {
        true => (Vec::new(), [advances, majors].concat()),
        false => (majors, advances),
    };
    let advances: Vec<updates::Advance> = advances
        .into_iter()
        .filter(|advance| !frozen.contains_key(&advance.service))
        .collect();
    let majors: Vec<updates::Advance> = majors
        .into_iter()
        .filter(|major| !frozen.contains_key(&major.service))
        .collect();
    if !frozen.is_empty() {
        ui::step(&ui::dim(&format!(
            "Frozen and left alone: {}. `konstruktor unfreeze` releases.",
            frozen.keys().cloned().collect::<Vec<_>>().join(", ")
        )));
        ui::say("");
    }

    if !advances.is_empty() {
        ui::step("Newer versions are published for:");
        ui::table(
            &advances
                .iter()
                .map(|advance| {
                    (
                        advance.service.clone(),
                        ui::dim(&format!("{} → {}", advance.from, advance.to)),
                    )
                })
                .collect::<Vec<_>>(),
        );
        ui::step(&ui::dim(
            "Applying these rewrites the profile — the pin is what the hub follows.",
        ));
        ui::say("");
    }
    if !majors.is_empty() {
        ui::step("A newer major is published for:");
        ui::table(
            &majors
                .iter()
                .map(|major| {
                    (
                        major.service.clone(),
                        ui::dim(&format!("{} → {}", major.from, major.to)),
                    )
                })
                .collect::<Vec<_>>(),
        );
        ui::step(&ui::dim(
            "Left where they are: a major can change what a service reads and offers. \
             `konstruktor update --major` moves them, `--check --major` says what that \
             would do.",
        ));
        ui::say("");
    }

    // The infrastructure is held back unless it was asked for. A service migrates its own
    // schema forward and can be moved on a channel; the database, the cache, the gateway
    // and the object store are where a moved image means a store the new binary will not
    // open. `--service db` is asking for it by name, and is honoured.
    if !args.infra && args.service.is_none() {
        let (services, held): (Vec<_>, Vec<_>) = stale
            .into_iter()
            .partition(|c| !updates::is_infrastructure(&config, &c.service));
        stale = services;
        if !held.is_empty() {
            let names: Vec<&str> = held.iter().map(|c| c.service.as_str()).collect();
            ui::step(&ui::dim(&format!(
                "Holding back the infrastructure: {}. Pass --infra to move it too.",
                names.join(", ")
            )));
            ui::say("");
        }
    }

    // Files of an older layout move with every service, moved upstream or not: what is
    // generated now is written for the releases the services are on afterwards.
    let pending = konstruktor_core::migrate::pending(&dir, &config);
    let together: Vec<String> = match pending.is_empty() {
        true => Vec::new(),
        false => config
            .stack_images()
            .into_iter()
            .map(|(service, _)| service)
            .filter(|service| !updates::is_infrastructure(&config, service))
            .collect(),
    };
    if !pending.is_empty() {
        ui::step("This hub's files are from an earlier Konstruktor. They are rewritten:");
        for step in &pending {
            ui::step(&ui::dim(&format!("  {}", step.title)));
            for action in &step.actions {
                ui::step(&ui::dim(&format!("    runs: {}", action.title)));
            }
        }
        ui::step(&ui::dim(
            "Every service moves with them. A copy of the files as they are is kept, and \
             `konstruktor rollback` puts it back.",
        ));
        ui::say("");
    }

    let owed = konstruktor_core::migrate::unfinished(&dir);
    if !owed.is_empty() {
        ui::step("An earlier update did not finish. It still has to run:");
        for step in &owed {
            for action in step.at(konstruktor_core::migrate::When::After) {
                ui::step(&ui::dim(&format!("  {}", action.title)));
            }
        }
        ui::say("");
    }

    if stale.is_empty() && advances.is_empty() && pending.is_empty() && owed.is_empty() {
        ui::ok(match majors.is_empty() {
            true => "Everything is up to date.",
            false => "Everything is up to date on the major it runs.",
        });
        ui::say("");
        return Ok(());
    }

    let mut names: Vec<&str> = stale.iter().map(|c| c.service.as_str()).collect();
    for service in &together {
        if !names.contains(&service.as_str()) {
            names.push(service);
        }
    }
    for advance in &advances {
        if !names.contains(&advance.service.as_str()) {
            names.push(&advance.service);
        }
    }

    // A database whose new image cannot open its data (another Postgres major, or a
    // prerelease's release) moves only when asked to, after everything else. Unasked,
    // nothing is updated.
    let mut database_move = None;
    if names.contains(&DB_COMPOSE_SERVICE) {
        use konstruktor_core::database_move::{self, MoveEvent};
        let say = |event: MoveEvent| {
            if let MoveEvent::Step(title) = event {
                ui::step(&ui::dim(&format!("{title}…")));
            }
        };
        match database_move::needed(&dir, &say).await {
            Ok(Some(plan)) => {
                let what = format!(
                    "The database moves from Postgres {} to {}: its data goes onto a new \
                     cluster ({}), and the old one ({}) is kept.",
                    plan.from, plan.to, plan.data_to, plan.data_from
                );
                if !args.move_database && !args.check {
                    bail!(
                        "{what} Pass --move-database to do that in this update. Nothing was \
                         changed."
                    );
                }
                ui::step(&what);
                if !args.move_database {
                    ui::step(&ui::dim(
                        "  Only with --move-database: the update is refused without it.",
                    ));
                }
                ui::say("");
                names.retain(|name| *name != DB_COMPOSE_SERVICE);
                database_move = Some(plan);
            }
            Ok(None) => {}
            Err(error) => ui::warn(&format!(
                "could not tell whether the database has to move ({error}); the update \
                 refuses it if it does"
            )),
        }
    }
    if args.check {
        ui::step(&format!(
            "{} would be updated: {}",
            names.len(),
            names.join(", ")
        ));
        ui::say("");
        // The new releases are fetched to be asked: what version each is, whether it can be
        // moved to, what of its config changes and which migrations it brings. The hub goes
        // on running the builds written down for it.
        ui::step("Fetching the new releases to ask them (the hub keeps running what it runs)…");
        let services: Vec<String> = names.iter().map(|name| name.to_string()).collect();
        let previews = updates::preview(&dir, &services, &advances, &|event| match event {
            updates::UpdateEvent::Step { title } => ui::step(&ui::dim(&format!("  {title}…"))),
            updates::UpdateEvent::Warning { message } => ui::warn(&message),
            _ => {}
        })
        .await?;
        ui::say("");
        for said in &previews {
            let versions = match (&said.from, &said.to) {
                (Some(from), Some(to)) if from == to => format!("{to} (a newer build of it)"),
                (Some(from), Some(to)) => format!("{from} → {to}"),
                (None, Some(to)) => format!("→ {to}"),
                _ => "version not stated by its image".to_string(),
            };
            ui::step(&format!("{}  {}", ui::bold(&said.service), versions));
            if let Some(reason) = &said.refused {
                ui::fail(&format!("  would not be updated: {reason}"));
            }
            match said.config_changes.len() {
                0 => {}
                count => {
                    ui::step(&ui::dim(&format!(
                        "  config: {count} key(s) written differently"
                    )));
                    for key in &said.config_changes {
                        ui::step(&ui::dim(&format!("    {key}")));
                    }
                }
            }
            match said.migrations.len() {
                0 => {}
                count => {
                    ui::step(&ui::dim(&format!(
                        "  database: {count} migration(s) to apply"
                    )));
                    for migration in &said.migrations {
                        ui::step(&ui::dim(&format!("    {migration}")));
                    }
                }
            }
            for note in &said.notes {
                ui::step(&ui::dim(&format!("  {note}")));
            }
        }
        ui::say("");
        if !args.no_backup {
            ui::step(&ui::dim(
                "A backup would be taken first — `--no-backup` skips it, `--backup-into` \
                 says where.",
            ));
        }
        ui::step(&ui::dim("Run `konstruktor update` to apply."));
        ui::say("");
        return Ok(());
    }

    // Where the backup will go, resolved before the prompt: taking one is minutes of work
    // and a folder of disk, and a question that does not mention it is not the question
    // being answered.
    let backup_into = match args.no_backup {
        true => None,
        false => Some(match &args.backup_into {
            Some(path) => path.clone(),
            None => updates::default_backup_folder(&dir).ok_or_else(|| {
                anyhow!("no folder to back up into — pass --backup-into <FOLDER>")
            })?,
        }),
    };

    if !args.yes {
        if !ui::is_interactive() {
            bail!("this restarts {}. Pass --yes to confirm.", names.join(", "));
        }
        match &backup_into {
            Some(into) => ui::step(&format!(
                "A backup is taken into {} first.",
                ui::bold(&into.to_string_lossy())
            )),
            None => ui::warn(
                "No backup will be taken. Migrations run when a service starts and are \
                 one-way, so there will be nothing to go back to.",
            ),
        }
        ui::say("");
        let question = match (names.is_empty(), database_move.is_some()) {
            (true, true) => "Move the database?".to_string(),
            (true, false) => "Finish the earlier update?".to_string(),
            (false, true) => format!("Update {}, then move the database?", names.join(", ")),
            (false, false) => format!("Update {}?", names.join(", ")),
        };
        let confirmed = inquire::Confirm::new(&question)
            .with_default(true)
            .prompt()
            .unwrap_or(false);
        if !confirmed {
            ui::say("");
            ui::step("Left alone.");
            ui::say("");
            return Ok(());
        }
    }

    // Only the database moves: the update has nothing else to do.
    if names.is_empty() && owed.is_empty() && database_move.is_some() {
        move_database_in(&dir, true).await?;
        return Ok(());
    }

    // --- apply ----------------------------------------------------------------------
    //
    // The same sequence the dashboard's update button runs: back up (an image can be
    // moved back, a migration cannot), record what is running for `rollback`, move pins,
    // then pull, guard and recreate each service, and check it all came back.
    let request = updates::UpdateRequest {
        services: names.iter().map(|name| name.to_string()).collect(),
        advances,
        pull: true,
        backup_into,
        health_check: true,
    };
    ui::say("");
    let mut report = updates::apply(&dir, &request, &|event| match event {
        updates::UpdateEvent::Step { title } => ui::step(&format!("{title}…")),
        updates::UpdateEvent::Line { line, .. } => ui::say(&ui::dim(&format!("  {line}"))),
        updates::UpdateEvent::Warning { message } => ui::warn(&message),
        updates::UpdateEvent::Refused { service, reason } => {
            ui::fail(&reason);
            ui::step(&ui::dim(&format!(
                "The running {service} container was not touched — but its image was \
                 pulled, and anything that calls `docker compose up` directly would \
                 recreate it onto that image. `konstruktor up` refuses to."
            )));
        }
        updates::UpdateEvent::Updated { service } => ui::ok(&format!("{service} updated")),
    })
    .await?;

    if let Some(path) = &report.backup {
        ui::step(&ui::dim(&format!(
            "If this update goes wrong: konstruktor restore {path}"
        )));
    }
    if database_move.is_some() {
        let healthy = report
            .health
            .as_ref()
            .is_none_or(|health| health.iter().all(|s| s.healthy));
        if report.refused.is_empty() && report.unfinished.is_empty() && healthy {
            ui::say("");
            ui::step("Moving the database…");
            move_database_in(&dir, true).await?;
            report.updated.push(DB_COMPOSE_SERVICE.to_string());
        } else {
            ui::warn(
                "The database was not moved: the rest of the update did not finish cleanly \
                 (see below). `konstruktor move-database` moves it once it has.",
            );
        }
    }
    if report.updated.is_empty() && report.refused.is_empty() && !owed.is_empty() {
        ui::say("");
        ui::ok("The earlier update is finished.");
        ui::say("");
        return Ok(());
    }
    if report.updated.is_empty() {
        ui::say("");
        bail!("nothing was updated — see above");
    }
    ui::say("");
    ui::ok(&format!("Updated {}.", report.updated.join(", ")));
    if let Some(health) = &report.health {
        ui::say("");
        for service in health {
            if service.healthy {
                ui::ok(&format!("{}: {}", service.service, service.detail));
            } else {
                ui::fail(&format!("{}: {}", service.service, service.detail));
            }
        }
    }
    ui::say("");

    if !report.unfinished.is_empty() {
        bail!(
            "updated, but not finished: a command this move still has to run failed — see \
             above. `konstruktor update` runs it again before anything else."
        );
    }
    if !report.refused.is_empty() {
        let names: Vec<&str> = report.refused.iter().map(|(s, _)| s.as_str()).collect();
        bail!("{} was not updated — see above", names.join(", "));
    }
    if !report.succeeded() {
        bail!(
            "updated, but not every service is healthy — `konstruktor rollback` puts the \
             images and files back, and the data as it was is in the backup taken above"
        );
    }
    ui::ok("All services answer.");
    ui::say("");
    Ok(())
}

#[derive(Args, Debug, Clone)]
pub struct FreezeArgs {
    #[command(flatten)]
    pub target: Target,
    /// Only this service (and what moves with it). Repeatable; everything when absent.
    #[arg(long = "service", value_name = "SERVICE")]
    pub services: Vec<String>,
}

/// `freeze`: tell `update` to leave a hub — or some of its services — on the builds it runs.
pub async fn freeze(args: FreezeArgs, json: bool) -> Result<()> {
    let dir = args.target.resolve()?;
    let newly = konstruktor_core::freeze::hold(&dir, &args.services).map_err(|e| anyhow!("{e}"))?;
    if json {
        return ui::emit_json(&konstruktor_core::freeze::frozen(&dir));
    }
    ui::say("");
    match newly.is_empty() {
        true => ui::ok("Already frozen."),
        false => ui::ok(&format!("Frozen: {}.", newly.join(", "))),
    }
    ui::step(&ui::dim(
        "Nothing was changed or restarted: a hub runs exact builds anyway, and now \
         `konstruktor update` leaves these alone until `konstruktor unfreeze`.",
    ));
    ui::say("");
    Ok(())
}

/// `unfreeze`: let `update` move frozen services again. Nothing is fetched or restarted.
pub async fn unfreeze(args: FreezeArgs, json: bool) -> Result<()> {
    let dir = args.target.resolve()?;
    let released =
        konstruktor_core::freeze::release(&dir, &args.services).map_err(|e| anyhow!("{e}"))?;
    if json {
        return ui::emit_json(&released);
    }
    ui::say("");
    ui::ok(&format!("Released: {}.", released.join(", ")));
    ui::step(&ui::dim(
        "Nothing was fetched or restarted. `konstruktor update` moves them when you want.",
    ));
    ui::say("");
    Ok(())
}

#[derive(Args, Debug, Clone)]
pub struct RollbackArgs {
    #[command(flatten)]
    pub target: Target,
    /// Show what would be put back, and change nothing.
    #[arg(long)]
    pub check: bool,
    /// Put the data back as well, from the backup taken before the update being undone.
    #[arg(long)]
    pub with_data: bool,
    /// Answer yes to every confirmation. Required when this is not a terminal.
    #[arg(long, short = 'y')]
    pub yes: bool,
}

/// `konstruktor rollback`: back onto the images this hub ran before its last update.
///
/// The images only. An update migrates each database forward before the new build starts,
/// and nothing takes a migration back, so this points the older code at the newer schema —
/// which is often exactly what is wanted after a bad build, and is never the same thing as
/// undoing the update. That sentence is on the confirmation prompt for the same reason it
/// is here.
pub async fn rollback(args: RollbackArgs, json: bool) -> Result<()> {
    use konstruktor_core::rollback;

    let dir = args.target.resolve()?;
    let plan = rollback::plan(&dir).map_err(|e| anyhow!("{e}"))?;

    if json {
        return ui::emit_json(&plan);
    }

    ui::say("");
    ui::step(&format!(
        "Back to what {} was running {} ({}):",
        ui::bold(&dir.to_string_lossy()),
        konstruktor_core::backup::timestamp(plan.recorded_at),
        plan.reason
    ));
    ui::say("");
    ui::table(
        &plan
            .changes
            .iter()
            .map(|change| (change.service.clone(), ui::dim(&change.to)))
            .collect::<Vec<_>>(),
    );
    ui::say("");
    for warning in &plan.warnings {
        ui::warn(warning);
    }
    ui::say("");

    if args.check {
        ui::step(&ui::dim("Run `konstruktor rollback` to apply."));
        ui::say("");
        return Ok(());
    }

    if !args.yes {
        if !ui::is_interactive() {
            bail!(
                "this rewrites the profile and recreates {} service(s). Pass --yes to \
                 confirm.",
                plan.changes.len()
            );
        }
        let confirmed = inquire::Confirm::new("Roll these services back?")
            .with_default(false)
            .prompt()
            .unwrap_or(false);
        if !confirmed {
            ui::say("");
            ui::step("Left alone.");
            ui::say("");
            return Ok(());
        }
    }

    // The same sequence the dashboard's rollback runs.
    let print = |line: konstruktor_core::compose::ComposeLine| {
        ui::say(&ui::dim(&format!("  {}", line.line)))
    };
    rollback::run(&dir, &plan, &print)
        .await
        .map_err(|e| anyhow!("{e}"))?;

    ui::say("");
    ui::ok(&format!(
        "Rolled {} back.",
        plan.changes
            .iter()
            .map(|c| c.service.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    ));
    ui::step(&ui::dim(
        "They are frozen where they are: `konstruktor unfreeze`, then `konstruktor update`, \
         moves them on.",
    ));
    match (&plan.backup, args.with_data) {
        (Some(backup), true) => {
            ui::say("");
            ui::step("Putting the data back from the backup taken before that update.");
            return Box::pin(restore(RestoreArgs {
                backup: backup.into(),
                in_deployment: Some(dir.to_string_lossy().to_string()),
                raw: false,
                skip_postgres: false,
                skip_minio: false,
                yes: args.yes,
            }))
            .await;
        }
        (Some(backup), false) => ui::step(&ui::dim(&format!(
            "The database was not touched. If the update migrated it: `konstruktor restore \
             {backup}`, or `rollback --with-data` in one go."
        ))),
        (None, true) => bail!(
            "the images are back, but no backup was taken before that update, so there is \
             no data to put back"
        ),
        (None, false) => ui::step(&ui::dim(
            "The database was not touched, and no backup was taken before that update.",
        )),
    }
    ui::say("");
    Ok(())
}

#[derive(Args, Debug, Clone)]
pub struct ReportArgs {
    /// The service the report is about, by its compose name.
    pub service: String,
    /// The deployment: a path, or a name from `konstruktor list`. Defaults to here.
    #[arg(long = "in", value_name = "TARGET")]
    pub in_deployment: Option<String>,
    /// Open the prefilled issue page in a browser.
    #[arg(long)]
    pub open: bool,
}

/// `konstruktor report <service>`: a bug report for the service that is misbehaving.
///
/// The document goes to stdout so `konstruktor report mikro > issue.md` does the obvious
/// thing; the count of redacted values goes to stderr, because a claim that credentials
/// were removed is one the user is entitled to see and a pipe must not swallow it.
pub async fn report(args: ReportArgs) -> Result<()> {
    let dir = Target::named(args.in_deployment.clone()).resolve_any()?.dir;

    let report =
        konstruktor_core::report::bug_report(&dir, args.service.clone(), env!("CARGO_PKG_VERSION"))
            .await
            .map_err(|e| anyhow!("{e}"))?;

    println!("{}", report.body);

    ui::say("");
    if report.redactions > 0 {
        ui::ok(&format!(
            "{} secret value(s) were replaced with `[redacted: …]`.",
            report.redactions
        ));
    } else {
        ui::step(&ui::dim(
            "No values matching this deployment's own configuration were found in the log.",
        ));
    }
    if let Some(error) = &report.log_error {
        ui::warn(&format!("The log could not be read: {error}"));
    }

    match (&report.issue_url, args.open) {
        (Some(url), true) => {
            ui::step(&format!("Opening {}", ui::dim(url)));
            ui::open_in_browser(url);
        }
        (Some(url), false) => {
            ui::step(&ui::dim(&format!("File it at {url}")));
        }
        (None, _) => {
            // Infrastructure and engines have no upstream repository in the profile.
            ui::step(&ui::dim(
                "The profile names no repository for this service, so there is no issue \
                 page to open.",
            ));
        }
    }
    ui::say("");
    Ok(())
}

#[derive(Args, Debug, Clone)]
pub struct DoctorArgs {
    /// Apply the recommended remedy rather than only describing it.
    ///
    /// Only steps Konstruktor can carry out itself — a fixed installer, or starting an
    /// engine that is already installed. Anything needing sudo stays yours to paste.
    #[arg(long)]
    pub fix: bool,
    /// Answer yes to every confirmation. Required when this is not a terminal.
    #[arg(long, short = 'y')]
    pub yes: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use konstruktor_core::remedy::{InstallerId, Remedy, StartTarget, Step};

    /// `logs -f` never ends on its own, so Ctrl-C is its *success* path — but only when
    /// it really was Ctrl-C. Anything else has to keep surfacing as the failure it is.
    #[cfg(unix)]
    #[test]
    fn only_a_sigint_ends_a_follow_cleanly() {
        use std::os::unix::process::ExitStatusExt;
        use std::process::ExitStatus;

        assert!(was_interrupted(&ExitStatus::from_raw(2)));

        // Killed by something else, or exited with a code — including 130, which a
        // command is free to return for its own reasons.
        assert!(!was_interrupted(&ExitStatus::from_raw(9)));
        assert!(!was_interrupted(&ExitStatus::from_raw(130 << 8)));
        assert!(!was_interrupted(&ExitStatus::from_raw(0)));
        assert!(!was_interrupted(&ExitStatus::from_raw(1 << 8)));
    }

    fn remedy(steps: Vec<Step>) -> Remedy {
        Remedy {
            title: "A remedy".into(),
            body: String::new(),
            steps,
            primary: true,
        }
    }

    /// `--fix` must only offer to act where it actually can. A Linux remedy is a pair of
    /// sudo commands to paste, and treating that as runnable would promise something the
    /// CLI cannot deliver.
    #[test]
    fn only_installer_and_start_steps_count_as_runnable() {
        assert!(has_runnable_step(&remedy(vec![Step::RunInstaller {
            label: "Install".into(),
            installer: InstallerId::BrewColima,
        }])));
        assert!(has_runnable_step(&remedy(vec![Step::StartEngine {
            label: "Start".into(),
            target: StartTarget::Colima,
        }])));

        assert!(!has_runnable_step(&remedy(vec![
            Step::CopyCommand {
                label: "Run this".into(),
                command: "sudo apt-get install podman".into(),
            },
            Step::OpenUrl {
                label: "Read".into(),
                url: "https://example.invalid".into(),
            },
            Step::Note {
                text: "Something to know".into(),
            },
        ])));
        assert!(!has_runnable_step(&remedy(vec![])));
    }
}
