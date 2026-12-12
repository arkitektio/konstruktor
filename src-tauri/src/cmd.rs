//! The Tauri command layer, and nothing else.
//!
//! Every command here is a thin wrapper: the work lives in `konstruktor-core`, which the
//! CLI links against too. Anything that starts growing logic in this file belongs in the
//! core instead, or the two front ends will drift — which is the whole reason the core
//! exists.

use konstruktor_core::paths::canonical as canonicalize;
use std::collections::HashSet;
use std::sync::Mutex;

use konstruktor_core::connect::reachability;
use konstruktor_core::destroy::{self, DataPurge, Deletion, DeletionPlan};
use konstruktor_core::docker::{self, Container, DockerProbe};
use konstruktor_core::git::{self, Checkout, GitProbe};
use konstruktor_core::hosts;
use serde::{Deserialize, Serialize};
use tauri::command;
use tauri_plugin_fs::FsExt;

/// The deployment folders this run of the app has started, so quitting can stop them
/// again.
///
/// Only what we started: a stack the user brought up from a terminal, or left running
/// from an earlier session, is none of our business to take down. That also means the
/// set is empty after a crash — an exit hook cannot cover a process that never exits.
#[derive(Default)]
pub struct StartedStacks(Mutex<HashSet<PathBuf>>);

impl StartedStacks {
    /// Both ends canonicalize, so the same folder reached two ways is one entry and
    /// `stop` actually finds what `up` inserted.
    fn key(path: &str) -> PathBuf {
        canonicalize(path).unwrap_or_else(|_| PathBuf::from(path))
    }

    pub fn started(&self, path: &str) {
        if let Ok(mut set) = self.0.lock() {
            set.insert(Self::key(path));
        }
    }

    pub fn stopped(&self, path: &str) {
        if let Ok(mut set) = self.0.lock() {
            set.remove(&Self::key(path));
        }
    }

    /// Empties the set and hands back what was in it — the exit hook runs once.
    pub fn take(&self) -> Vec<PathBuf> {
        match self.0.lock() {
            Ok(mut set) => set.drain().collect(),
            Err(_) => Vec::new(),
        }
    }
}

#[command]
pub async fn probe_docker() -> DockerProbe {
    docker::probe().await
}

/// Git, kept apart from the Docker probe on purpose: the two have different verdicts and
/// different consequences. Docker missing stops a deployment; git missing only takes the
/// dev-hub option away.
#[command]
pub async fn probe_git() -> GitProbe {
    git::probe()
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ContainerQuery {
    containers: Vec<Container>,
}

#[command]
pub async fn list_deployment_containers(path: String) -> Result<ContainerQuery, String> {
    docker::list_deployment_containers(&path)
        .await
        .map(|containers| ContainerQuery { containers })
}

/// What the local daemon holds for every image this deployment's stack declares.
///
/// Paired with the running containers' `image_id`, this is how the dashboard tells the
/// three states apart: never pulled, pulled and running, and pulled but still waiting for
/// a restart. It answers nothing about the registry — see `docker::image_states`.
#[command]
pub async fn deployment_images(path: String) -> Result<Vec<docker::ImageState>, String> {
    konstruktor_core::updates::images_for_deployment(&PathBuf::from(path)).await
}

/// Asks each image's registry whether its tag has moved on since the last pull.
///
/// Network, not the engine — see `konstruktor_core::updates`. The dashboard runs it once
/// when it opens, off to the side, and only says "update" when the answer is yes.
#[command]
pub async fn check_updates(
    path: String,
) -> Result<Vec<konstruktor_core::updates::UpstreamCheck>, String> {
    konstruktor_core::updates::for_deployment(&PathBuf::from(path)).await
}

#[command]
pub async fn restart_container(container_id: String) -> Result<(), String> {
    docker::restart_container(&container_id).await
}

/// The addresses worth advertising, classified and ordered, with the reach presets
/// already resolved against them.
///
/// The classification used to live in `src/connect/hosts.ts`, applied to the raw list
/// this command's predecessor returned. It sits next to the enumeration now, so the CLI
/// gets the same answer without reimplementing the rules — and the presets ship with it
/// for the same reason, so the wizard and `--reach` cannot drift apart.
///
/// Every tailnet address found here is somebody else's: the hub's own node lives in the
/// mesh sidecar's namespace, which no scan of this machine reaches. Its address is
/// declared as a mesh alias and filled in by the coordination server.
#[command]
pub async fn host_candidates() -> Result<hosts::HostDiscovery, String> {
    let candidates =
        hosts::host_candidates(&hosts::bindings().await?, &hosts::KnownMesh::default());
    let presets = hosts::reach_presets(&candidates);
    Ok(hosts::HostDiscovery {
        candidates,
        presets,
    })
}

/// The name a hub with this identifier takes on the tailnet — the core's fold, so the
/// wizard shows exactly the name the sidecar will ask for.
#[command]
pub fn mesh_hostname(identifier: String) -> String {
    konstruktor_core::config::mesh::mesh_hostname(&identifier)
}

/// What a new hub is when nobody says otherwise — the same answers the CLI starts from.
#[command]
pub fn defaults() -> konstruktor_core::defaults::Defaults {
    konstruktor_core::defaults::all()
}

/// Every service, asked through every alias the hub advertises — from this machine.
#[command]
pub async fn gateway_check(
    path: String,
) -> Result<Vec<konstruktor_core::gateway_check::AliasProbe>, String> {
    let dir = PathBuf::from(&path);
    let profile = profile::read_profile(&dir).map_err(|e| e.to_string())?;
    Ok(konstruktor_core::gateway_check::check(&dir, &profile.config).await)
}

/// What address the internet sees this machine as.
///
/// The endpoint comes from the frontend's settings, and there is no default: this is the
/// only request konstruktor makes to a host the user did not name, so it happens only
/// when they have said which one.
#[command]
pub async fn egress_identity(endpoint: String) -> Result<String, String> {
    reachability::egress_identity(&endpoint)
        .await
        .map(|identity| identity.address)
        .map_err(|e| e.to_string())
}

/// Asks a configured prober to connect back to one advertised address.
#[command]
pub async fn probe_reachability(
    prober: String,
    host: String,
    port: u16,
    ssl: bool,
) -> Result<reachability::ProbeResult, String> {
    Ok(reachability::probe(&prober, &reachability::probe_url(&host, port, ssl)).await)
}

/// Resolve a path the user picked to its canonical form, so the registry and the compose
/// working-dir label always agree (symlinks, `..`, trailing slashes).
#[command]
pub fn canonicalize_path(path: String) -> Result<String, String> {
    canonicalize(&path)
        .map(|p| p.to_string_lossy().to_string())
        .map_err(|e| e.to_string())
}

#[derive(Debug, Deserialize, Serialize)]
pub struct PreparedDir {
    path: String,
    created: bool,
}

/// Creates a deployment folder and grants the app access to it, in that order.
///
/// Deployments live in folders the user chooses, which the static filesystem scope in
/// `capabilities/` cannot know about; granting them at runtime keeps that scope tight
/// instead of widening it to the whole filesystem. Returns whether this call is what
/// brought the folder into existence — the caller deletes it again if it turns out to be
/// unusable.
#[command]
pub fn prepare_deployment_dir(app: tauri::AppHandle, path: String) -> Result<PreparedDir, String> {
    let created = !std::path::Path::new(&path).exists();
    std::fs::create_dir_all(&path).map_err(|e| e.to_string())?;

    let dir = canonicalize(&path).map_err(|e| e.to_string())?;
    app.fs_scope()
        .allow_directory(&dir, true)
        .map_err(|e| e.to_string())?;

    Ok(PreparedDir {
        path: dir.to_string_lossy().to_string(),
        created,
    })
}

/// Removes a folder this app created and then found it could not use. Refuses anything
/// that is not empty, so it can never take a deployment with it.
#[command]
pub fn discard_empty_dir(path: String) -> Result<(), String> {
    let mut entries = std::fs::read_dir(&path).map_err(|e| e.to_string())?;
    if entries.next().is_some() {
        return Err("The folder is not empty".to_string());
    }
    std::fs::remove_dir(&path).map_err(|e| e.to_string())
}

#[command]
pub fn allow_deployment_dir(app: tauri::AppHandle, path: String) -> Result<(), String> {
    let dir = canonicalize(&path).map_err(|e| e.to_string())?;
    app.fs_scope()
        .allow_directory(&dir, true)
        .map_err(|e| e.to_string())
}

// --- the deployment surface -------------------------------------------------
//
// Everything below is the same code the `konstruktor` CLI runs. The frontend collects
// answers and calls these; it does not generate, authorize or write anything itself.

use konstruktor_core::connect::wellknown::{self, WellKnownFakts};
use konstruktor_core::create::{self, CreateEvent, HubAnswers};
use konstruktor_core::registry::{self, DeploymentRecord};
use konstruktor_core::{backup, compose, compose_file, profile, restore};
use std::path::PathBuf;
use tauri::ipc::Channel;

/// The authorization that is running, if one is, so a Cancel button has something to
/// pull.
///
/// Creating a hub, creating an engine and re-authorizing all wait on a person accepting
/// a device code somewhere else, which can take as long as they take — and until this,
/// the only way out was to quit the app. One slot for all three: they are all started
/// from a screen that fills the window, so a second cannot be running behind the first.
///
/// Only the wait is interruptible — see `authorize::wait_for_hub`, which is where the
/// token is read. Cancelling during the Docker probe or while files are being written
/// takes effect at the next wait, or not at all.
#[derive(Default)]
pub struct AuthorizeState(Mutex<Option<CancellationToken>>);

impl AuthorizeState {
    fn begin(&self) -> CancellationToken {
        let token = CancellationToken::new();
        if let Ok(mut slot) = self.0.lock() {
            // Whatever was there is finished or abandoned; a stale token left behind by
            // a panicking call must never make the next attempt uncancellable.
            *slot = Some(token.clone());
        }
        token
    }

    /// Clears the slot, whether the run succeeded, failed or was cancelled — a token
    /// left in it would be pulled by the *next* run's Cancel button.
    fn end(&self) {
        if let Ok(mut slot) = self.0.lock() {
            *slot = None;
        }
    }

    fn cancel(&self) {
        if let Ok(slot) = self.0.lock() {
            if let Some(token) = slot.as_ref() {
                token.cancel();
            }
        }
    }
}

/// Stop waiting for the device code to be accepted. The call that was waiting returns an
/// error saying it was cancelled; nothing has been written by then.
#[command]
pub async fn cancel_authorization(state: tauri::State<'_, AuthorizeState>) -> Result<(), String> {
    state.cancel();
    Ok(())
}

/// Create a hub, streaming progress back as it goes. Nobody is asked anything: the hub is
/// created connected nowhere, and the wizard connects it next with [`connect_hub`].
#[command]
pub async fn create_hub(
    app: tauri::AppHandle,
    started: tauri::State<'_, StartedStacks>,
    answers: HubAnswers,
    on_event: Channel<CreateEvent>,
) -> Result<String, String> {
    // A new hub starts on the newest major each service's repository publishes; where a
    // registry does not answer, on the one this build names.
    let mut answers = answers;
    let (mut seeds, _) = konstruktor_core::updates::newest_seeds().await;
    seeds.append(&mut answers.default_images);
    answers.default_images = seeds;

    let created = create::create_hub(&answers, &move |event| {
        // A closed channel means the window went away; the creation still finishes.
        let _ = on_event.send(event);
    })
    .await
    .map_err(|e| e.to_string())?;

    let path = created.path.to_string_lossy().to_string();
    // The wizard starts the stack as part of creating it, which counts the same as
    // pressing Start would.
    if answers.start {
        started.started(&path);
    }
    crate::tray::poke(&app);

    Ok(path)
}

/// Create a plugin engine: one deployer container with the Docker socket, in its own
/// folder and its own compose project.
///
/// Streams the same `CreateEvent`s a hub does — device code included, since an engine is
/// authorized the same way, through the app flow rather than the hub one — so the
/// progress dialog is shared.
#[command]
pub async fn create_engine(
    app: tauri::AppHandle,
    started: tauri::State<'_, StartedStacks>,
    authorizing: tauri::State<'_, AuthorizeState>,
    answers: konstruktor_core::engine::EngineAnswers,
    on_event: Channel<CreateEvent>,
) -> Result<String, String> {
    let start = answers.start;
    let cancel = authorizing.begin();
    // The engine is an app like any other, attached from its release: asking for an engine
    // is asking to grant it this machine's container engine.
    let hub = answers.hub.clone().filter(|h| !h.trim().is_empty());
    let attach = konstruktor_core::apps::AttachAnswers {
        dir: answers.dir.clone(),
        name: answers.name.clone(),
        release: konstruktor_core::apps::PLUGIN_ENGINE_RELEASE.to_string(),
        // Beside a hub, accepted where the hub is connected; on its own, where it was asked.
        coord_server: (hub.is_none() || !answers.coord_server.trim().is_empty())
            .then(|| answers.coord_server.clone())
            .filter(|server| !server.trim().is_empty()),
        hub,
        mesh: answers.mesh,
        instance_id: Some(answers.identifier.clone()),
        allow: vec!["engine".into()],
        description: answers.description.clone(),
        start: answers.start,
        ..Default::default()
    };
    let created = konstruktor_core::apps::attach_app(&attach, &cancel, &move |event| {
        let _ = on_event.send(event);
    })
    .await;
    authorizing.end();
    let created = created.map_err(|e| e.to_string())?;

    let path = created.path.to_string_lossy().to_string();
    if start {
        started.started(&path);
    }
    crate::tray::poke(&app);
    Ok(path)
}

/// An attached app's release, and the newer one it could move to.
#[derive(Serialize)]
pub struct AppUpdateView {
    pub identifier: String,
    pub current: String,
    pub organization: Option<String>,
    /// The newest release, when it is newer than the one it runs.
    pub newest: Option<String>,
    /// Granted before and asked for unchanged by the newest: kept.
    pub kept: Vec<String>,
    /// Asked for anew by the newest.
    pub asked: Vec<AskedCapability>,
    /// No longer asked for.
    pub dropped: Vec<String>,
}

#[derive(Serialize)]
pub struct AskedCapability {
    pub name: String,
    pub sentence: String,
    pub description: Option<String>,
    pub gives_root: bool,
    pub required: bool,
    /// `device` or `folder`: what of this machine has to be named for it.
    pub host_side: Option<&'static str>,
}

/// What updating the app in `path` would do — `None` for a deployment that is not an
/// attached app. Reads the registry; changes nothing.
#[command]
pub async fn plan_app_update(path: String) -> Result<Option<AppUpdateView>, String> {
    let dir = std::path::Path::new(&path);
    let Ok(record) = konstruktor_core::apps::read_app_record(dir) else {
        return Ok(None);
    };
    let mut view = AppUpdateView {
        identifier: record.app.identifier.clone(),
        current: record.app.version.clone(),
        organization: record.app.organization.clone(),
        newest: None,
        kept: Vec::new(),
        asked: Vec::new(),
        dropped: Vec::new(),
    };
    let plan = match konstruktor_core::apps::plan_update(dir, None).await {
        Ok(plan) => plan,
        // Offline, or the registry says nothing: the release it runs is still worth showing.
        Err(_) => return Ok(Some(view)),
    };
    if !plan.is_newer() {
        return Ok(Some(view));
    }
    view.newest = Some(plan.release.manifest.version.clone());
    view.kept = plan.kept.clone();
    view.dropped = plan.dropped.clone();
    view.asked = plan
        .asked
        .iter()
        .map(|capability| AskedCapability {
            name: capability.name.clone(),
            sentence: capability.sentence(),
            description: capability.description.clone(),
            gives_root: capability.gives_root(),
            required: capability.required,
            host_side: match capability.kind {
                konstruktor_core::apps::CapabilityKind::Device { .. } => Some("device"),
                konstruktor_core::apps::CapabilityKind::Folder { .. } => Some("folder"),
                _ => None,
            },
        })
        .collect();
    Ok(Some(view))
}

/// Move an attached app to a newer release, in place. Streams the same events attaching
/// does: the new release is accepted again, by device code.
#[command]
pub async fn update_app(
    app: tauri::AppHandle,
    authorizing: tauri::State<'_, AuthorizeState>,
    answers: konstruktor_core::apps::UpdateAnswers,
    on_event: Channel<CreateEvent>,
) -> Result<String, String> {
    let dir = std::path::PathBuf::from(&answers.dir);
    let plan = konstruktor_core::apps::plan_update(&dir, answers.to.as_deref())
        .await
        .map_err(|e| e.to_string())?;
    let cancel = authorizing.begin();
    let updated = konstruktor_core::apps::update_app(&plan, &answers, &cancel, &move |event| {
        let _ = on_event.send(event);
    })
    .await;
    authorizing.end();
    let updated = updated.map_err(|e| e.to_string())?;
    crate::tray::poke(&app);
    Ok(updated.to)
}

/// Which hub's network an engine joins, if any.
#[derive(Serialize)]
pub struct EngineAttachment {
    /// The network in the engine's compose file.
    pub network: String,
    /// The registered hub that owns it — absent when none does any more.
    pub hub_name: Option<String>,
    pub hub_path: Option<String>,
}

#[command]
pub fn engine_attachment(path: String) -> Option<EngineAttachment> {
    let dir = std::path::Path::new(&path);
    let network = konstruktor_core::engine::attached_network(dir)?;
    let hub = konstruktor_core::engine::attached_hub(dir);
    Some(EngineAttachment {
        network,
        hub_name: hub.as_ref().map(|h| h.name.clone()),
        hub_path: hub.map(|h| h.path),
    })
}

/// An engine's place on the mesh: the name it joins as, and what its sidecar says now.
#[derive(Serialize)]
pub struct EngineMesh {
    pub hostname: String,
    /// `None` while the sidecar is not running.
    pub live: Option<konstruktor_core::hubhealth::MeshReport>,
}

#[command]
pub async fn engine_mesh(path: String) -> Option<EngineMesh> {
    let dir = std::path::Path::new(&path);
    let mesh = konstruktor_core::engine::engine_mesh(dir)?;
    let live = konstruktor_core::hubhealth::from_sidecar_service(dir, &mesh.host).await;
    Some(EngineMesh {
        hostname: mesh.hostname,
        live,
    })
}

/// Attaches the engine to a hub's network, or detaches it with `hub_path: null`. Only the
/// compose file changes; the caller restarts the engine to apply it.
#[command]
pub async fn attach_engine(path: String, hub_path: Option<String>) -> Result<(), String> {
    konstruktor_core::engine::attach(
        std::path::Path::new(&path),
        hub_path.as_deref().map(std::path::Path::new),
    )
    .await
    .map_err(|e| e.to_string())
}

/// The files a set of answers would produce, for the summary step's "no surprises" list.
///
/// Generated from a throwaway config: this is a preview, and the profile that actually
/// gets written is minted once, inside `create_hub`.
#[command]
pub fn preview_hub_files(answers: HubAnswers) -> Vec<String> {
    create::preview_files(&answers)
}

#[command]
pub async fn discover_server(server: String) -> Result<WellKnownFakts, String> {
    wellknown::discover(&server)
        .await
        .map_err(|e| e.to_string())
}

#[command]
pub fn suggest_folder(base: Option<String>) -> Option<String> {
    // The name the folder is offered under follows what is being created — `MyEngine`
    // for a plugin engine — so nobody is handed a folder called MyHub for something
    // that is not one.
    let base = base
        .as_deref()
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .unwrap_or("MyHub");
    create::suggest_folder(base).map(|p| p.to_string_lossy().to_string())
}

#[command]
pub fn identifier_from_folder(path: String) -> String {
    create::identifier_from_folder(&PathBuf::from(path))
}

/// Whether a deployment can be created in a folder, and why not when it cannot.
#[derive(Debug, Serialize)]
pub struct FolderReport {
    ok: bool,
    message: String,
}

#[command]
pub fn inspect_folder(path: String) -> FolderReport {
    let verdict = registry::inspect_folder(&registry::load(), &PathBuf::from(path));
    FolderReport {
        ok: verdict.can_create(),
        message: verdict.describe(),
    }
}

#[command]
pub fn list_deployments() -> Vec<DeploymentRecord> {
    registry::load().deployments
}

#[command]
pub fn forget_deployment(app: tauri::AppHandle, id: String) -> Result<(), String> {
    registry::forget(&id).map_err(|e| e.to_string())?;
    crate::tray::poke(&app);
    Ok(())
}

/// What deleting a deployment would take with it, so the dialog can say so before asking.
#[command]
pub fn plan_deletion(id: String) -> Result<DeletionPlan, String> {
    let store = registry::load();
    let record = store
        .deployments
        .iter()
        .find(|d| d.id == id)
        .ok_or_else(|| destroy::DeleteError::UnknownDeployment.to_string())?;
    destroy::plan(record)
        .map(|(_, plan)| plan)
        .map_err(|e| e.to_string())
}

/// Deletes a deployment and everything it put on this machine.
///
/// By id, never by path: the folder is resolved from the registry inside the core, so no
/// caller can name an arbitrary directory to be removed recursively — and nothing in that
/// folder goes that Konstruktor did not write. The sequence and its guards live in
/// `konstruktor_core::destroy`; this only hands the result back and stops
/// the exit hook from trying to take down a folder that is no longer there.
///
/// An authorized hub is taken off its coordination server first, and the delete stops
/// there if the server does not agree. `local_only` skips asking, for the dialog's
/// "delete locally anyway" after exactly that.
///
/// Off the main thread, which the core sees to itself. A delete is a round trip to the
/// server, `docker compose down --volumes --remove-orphans` and the removal of what
/// Konstruktor wrote into the folder — seconds at best, and a great deal longer for a dev hub with checkouts in
/// it. On the thread that draws the window the whole app, including the dialog's own
/// "Deleting…", froze for the duration and looked like a hang.
#[command]
pub async fn delete_deployment(
    app: tauri::AppHandle,
    started: tauri::State<'_, StartedStacks>,
    id: String,
    local_only: bool,
) -> Result<Deletion, String> {
    let server = if local_only {
        destroy::ServerSide::LeaveRegistered
    } else {
        destroy::ServerSide::Deregister
    };
    let deleted = destroy::delete(&id, server)
        .await
        .map_err(|e| e.to_string())?;
    started.stopped(&deleted.path);
    crate::tray::poke(&app);
    Ok(deleted)
}

/// Deletes a hub's data and leaves the hub itself standing.
///
/// By id, for the same reason `delete_deployment` is: the folder and the data directories
/// inside it are resolved and guarded in the core, so no caller can name a directory to be
/// removed recursively.
///
/// This is the *only* path in the app that destroys data. `docker compose down --volumes`
/// is not — the stack keeps its database in a bind mount and declares no named volumes, so
/// that command removes nothing.
/// Blocking, and so run off the main thread for the reason `delete_deployment` is.
#[command]
pub async fn purge_deployment_data(
    app: tauri::AppHandle,
    started: tauri::State<'_, StartedStacks>,
    id: String,
) -> Result<DataPurge, String> {
    let purged = tauri::async_runtime::spawn_blocking(move || destroy::purge_data(&id))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    // The purge took the stack down with it, so the exit hook has nothing left to stop.
    started.stopped(&purged.path);
    // Every other state-changing command pokes the tray; this one did not, so the menu
    // went on showing the hub as running until the next ten-second tick.
    crate::tray::poke(&app);
    Ok(purged)
}

/// The dashboard's view of a deployment folder. Both of these are `konstruktor-core`
/// types — the derivations behind them (gateway URL, service list, release channel) moved
/// there so `konstruktor status` answers from the same code. The names are re-exported
/// unchanged because `src/api/types.ts` reads these keys.
pub use konstruktor_core::status::HubView as HubStatus;

#[command]
pub fn hub_status(path: String) -> Result<HubStatus, String> {
    konstruktor_core::status::hub_view(&PathBuf::from(path)).map_err(|e| e.to_string())
}

/// The source checkouts a dev hub keeps under `mounts/`.
///
/// An empty list is the answer for every ordinary hub, so the dashboard needs no separate
/// "is this a dev hub" question — there is either something to switch branches in or
/// there is not.
#[command]
pub fn deployment_checkouts(path: String) -> Result<Vec<Checkout>, String> {
    let dir = PathBuf::from(path);
    let profile = profile::read_profile(&dir).map_err(|e| e.to_string())?;
    Ok(git::checkouts(&dir, &profile.config))
}

/// The branches one checkout could switch to. Fetches first, so it is current.
#[command]
pub async fn checkout_branches(path: String, service: String) -> Result<Vec<String>, String> {
    let dir = PathBuf::from(path);
    git::branches(&git::checkout_dir(&dir, &service))
}

/// Puts one checkout on another branch.
///
/// The container keeps running whatever it loaded until it is recreated — the caller is
/// expected to say so, and the dashboard offers the restart next to this.
#[command]
pub async fn switch_checkout_branch(
    path: String,
    service: String,
    branch: String,
) -> Result<Checkout, String> {
    let dir = PathBuf::from(path);
    let at = git::checkout_dir(&dir, &service);
    git::switch_branch(&service, &at, &branch).map_err(|e| e.to_string())?;

    // The fresh state rather than a bare ok: the caller has to re-render the card, and
    // reading it here saves a second round trip that could disagree with this one.
    let profile = profile::read_profile(&dir).map_err(|e| e.to_string())?;
    let repo = profile
        .config
        .enabled_services()
        .into_iter()
        .map(|id| profile.config.service(id))
        .find(|s| s.host == service)
        .and_then(|s| s.repository().map(str::to_string))
        .unwrap_or_default();

    Ok(git::read_checkout(&service, &repo, &at))
}

/// The services a picker can offer, with their display copy.
#[command]
pub fn service_catalog() -> Vec<konstruktor_core::catalog::ServiceMeta> {
    konstruktor_core::catalog::catalog()
}

/// Makes a superuser in one service, after the fact, through the job its image declares.
///
/// Not part of creating a hub: the account has to be made in a container that is running,
/// against a database that exists, and it is per service — so it belongs on the dashboard
/// next to the service it is for, not in a wizard step asked before anything is up.
#[command]
pub async fn create_superuser(
    path: String,
    service: String,
    username: String,
    password: String,
    email: Option<String>,
) -> Result<String, String> {
    compose::run_superuser(
        std::path::Path::new(&path),
        &service,
        &username,
        &password,
        email.as_deref(),
    )
    .await
}

/// One line of a compose command's output, as it is written. Compose narrates on stderr —
/// `Container hub-db-1  Starting`, then `Started` — and that narration is what a button
/// can turn into progress.
pub use konstruktor_core::compose::ComposeLine;

/// `compose_command`, streaming its output over `on_line` while it runs.
///
/// The same bookkeeping as the buffered one: the started set and the tray are updated on
/// success, and a failure carries compose's own explanation. Callers that want to *show*
/// what is happening use this; the buffered one stays for `ps` and `logs`, whose whole
/// output is the answer.
///
/// `up` is not a compose action here but the core's start — the database guard, the mesh
/// sidecar's networks and the reporter fallback — which `konstruktor up` runs as well.
#[command]
pub async fn compose_command_streamed(
    app: tauri::AppHandle,
    started: tauri::State<'_, StartedStacks>,
    path: String,
    action: String,
    on_line: Channel<ComposeLine>,
) -> Result<String, String> {
    let stdout = if action == "up" {
        let send = |line: ComposeLine| {
            let _ = on_line.send(line);
        };
        konstruktor_core::start::start(std::path::Path::new(&path), &send)
            .await
            .map_err(|e| e.to_string())?
            .output
    } else {
        run_streamed(compose_args(&action, None, None)?, &path, &on_line).await?
    };

    match action.as_str() {
        "up" => started.started(&path),
        "stop" | "down" => started.stopped(&path),
        _ => {}
    }
    crate::tray::poke(&app);
    Ok(stdout)
}

/// The one log stream being followed, if any. Following never ends on its own, so it is
/// stopped from here: a new follow replaces the old one, and leaving the log screen stops
/// it.
#[derive(Default)]
pub struct FollowState(Mutex<Option<CancellationToken>>);

/// Follow a deployment's logs — `compose logs --follow`, what `konstruktor logs -f` runs —
/// streaming each line over `on_line` until [`stop_following_logs`] is called.
///
/// Returns when stopped. The child is dropped with the future, and `kill_on_drop` takes
/// the `compose logs` process with it.
#[command]
pub async fn follow_logs(
    following: tauri::State<'_, FollowState>,
    path: String,
    service: Option<String>,
    tail: Option<u32>,
    on_line: Channel<ComposeLine>,
) -> Result<(), String> {
    let token = CancellationToken::new();
    if let Ok(mut slot) = following.0.lock() {
        if let Some(previous) = slot.replace(token.clone()) {
            previous.cancel();
        }
    }
    let argv = compose::logs_following(service.as_deref(), tail.unwrap_or(200), true);
    // The token stays in the slot afterwards: a finished follow's token is harmless, since
    // the next follow replaces it and cancelling it again does nothing.
    tokio::select! {
        result = run_streamed(argv, &path, &on_line) => result.map(|_| ()),
        _ = token.cancelled() => Ok(()),
    }
}

#[command]
pub fn stop_following_logs(following: tauri::State<'_, FollowState>) {
    if let Ok(slot) = following.0.lock() {
        if let Some(token) = slot.as_ref() {
            token.cancel();
        }
    }
}

/// What the infrastructure could move to — held back from the per-service buttons, and
/// applied only when asked, with a backup first. `konstruktor update --infra` asks the
/// same question.
#[command]
pub async fn infrastructure_updates(
    path: String,
) -> Result<konstruktor_core::updates::InfrastructureUpdates, String> {
    konstruktor_core::updates::infrastructure(std::path::Path::new(&path)).await
}

/// Where a backup taken before an update goes, unless somebody says otherwise.
#[command]
pub fn default_backup_folder(path: String) -> Option<String> {
    konstruktor_core::updates::default_backup_folder(std::path::Path::new(&path))
        .map(|p| p.to_string_lossy().to_string())
}

/// Tell `update` to leave a hub (or `services` of it) on the builds it runs; the services
/// newly frozen. See `konstruktor_core::freeze`.
#[tauri::command]
pub fn freeze(path: String, services: Vec<String>) -> Result<Vec<String>, String> {
    konstruktor_core::freeze::hold(std::path::Path::new(&path), &services)
        .map_err(|e| e.to_string())
}

/// Let `update` move frozen services again; what was released.
#[tauri::command]
pub fn unfreeze(path: String, services: Vec<String>) -> Result<Vec<String>, String> {
    konstruktor_core::freeze::release(std::path::Path::new(&path), &services)
        .map_err(|e| e.to_string())
}

/// What is frozen in a hub, by compose service.
#[tauri::command]
pub fn frozen(path: String) -> std::collections::BTreeMap<String, konstruktor_core::lock::Frozen> {
    konstruktor_core::freeze::frozen(std::path::Path::new(&path))
}

/// What a rollback would put back, before anything is written: the images the hub ran
/// before its last update. See `konstruktor_core::rollback`.
#[command]
pub fn rollback_plan(path: String) -> Result<konstruktor_core::rollback::RollbackPlan, String> {
    konstruktor_core::rollback::plan(std::path::Path::new(&path)).map_err(|e| e.to_string())
}

/// Roll back — the same sequence `konstruktor rollback` runs. The plan is worked out again
/// here rather than taken from the caller, so what is applied is what is on disk now.
#[command]
pub async fn rollback_apply(
    app: tauri::AppHandle,
    started: tauri::State<'_, StartedStacks>,
    path: String,
    on_line: Channel<ComposeLine>,
) -> Result<konstruktor_core::rollback::RollbackPlan, String> {
    let dir = std::path::Path::new(&path);
    let plan = konstruktor_core::rollback::plan(dir).map_err(|e| e.to_string())?;
    let send = |line: ComposeLine| {
        let _ = on_line.send(line);
    };
    konstruktor_core::rollback::run(dir, &plan, &send)
        .await
        .map_err(|e| e.to_string())?;
    started.started(&path);
    crate::tray::poke(&app);
    Ok(plan)
}

/// Apply an update — the same sequence `konstruktor update` runs: an optional backup, the
/// lock record `rollback` reads, pin moves, then pull, guard and recreate each service,
/// and an optional health check. See `updates::apply`.
///
/// The per-service button asks for one service, with `pull` only when the image is not on
/// disk yet — applying an image already fetched must work with the registry unreachable.
#[command]
pub async fn apply_update(
    app: tauri::AppHandle,
    started: tauri::State<'_, StartedStacks>,
    path: String,
    request: konstruktor_core::updates::UpdateRequest,
    on_event: Channel<konstruktor_core::updates::UpdateEvent>,
) -> Result<konstruktor_core::updates::UpdateReport, String> {
    let send = |event| {
        let _ = on_event.send(event);
    };
    let report = konstruktor_core::updates::apply(std::path::Path::new(&path), &request, &send)
        .await
        .map_err(|e| e.to_string())?;

    if !report.updated.is_empty() {
        // This brought containers up, so the same bookkeeping a whole-stack `up` does.
        started.started(&path);
        crate::tray::poke(&app);
    }
    Ok(report)
}

/// Runs one compose invocation, streaming both its streams over `on_line` as they are
/// written and returning what it put on stdout.
///
/// Takes the channel by reference so a command made of two invocations — pull, then up —
/// can narrate both through the one channel.
async fn run_streamed(
    args: Vec<String>,
    path: &str,
    on_line: &Channel<ComposeLine>,
) -> Result<String, String> {
    let send = |line: ComposeLine| {
        let _ = on_line.send(line);
    };
    compose::run_streamed(std::path::Path::new(path), args, &send).await
}

fn compose_args(
    action: &str,
    service: Option<&str>,
    tail: Option<u32>,
) -> Result<Vec<String>, String> {
    Ok(match action {
        "up" => compose::up().into_iter().map(String::from).collect(),
        "stop" => compose::stop().into_iter().map(String::from).collect(),
        "down" => compose::down().into_iter().map(String::from).collect(),
        "pull" => compose::pull().into_iter().map(String::from).collect(),
        "ps" => compose::ps().into_iter().map(String::from).collect(),
        "logs" => compose::logs(service, tail.unwrap_or(200)),
        other => return Err(format!("unknown compose action `{other}`")),
    })
}

/// Runs one `docker compose` subcommand in a deployment folder.
#[command]
pub async fn compose_command(
    app: tauri::AppHandle,
    started: tauri::State<'_, StartedStacks>,
    path: String,
    action: String,
    service: Option<String>,
    tail: Option<u32>,
) -> Result<String, String> {
    // `up` is the core's start, as in `compose_command_streamed`; its warnings lead the
    // output, since nothing else would show them.
    if action == "up" {
        let report = konstruktor_core::start::start(std::path::Path::new(&path), &|_| {})
            .await
            .map_err(|e| e.to_string())?;
        started.started(&path);
        crate::tray::poke(&app);
        let mut output = report.warnings.join("\n");
        if !output.is_empty() {
            output.push('\n');
        }
        output.push_str(&report.output);
        return Ok(output);
    }

    let args = compose_args(&action, service.as_deref(), tail)?;
    let output = konstruktor_core::docker::command()
        .args(&args)
        .current_dir(&path)
        .output()
        .map_err(|e| e.to_string())?;

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    if output.status.success() {
        // Remember what we brought up, and forget it again the moment the user takes it
        // down themselves — otherwise quitting would stop a stack a second time.
        match action.as_str() {
            "up" => started.started(&path),
            "stop" | "down" => started.stopped(&path),
            _ => {}
        }
        crate::tray::poke(&app);
        Ok(stdout)
    } else {
        // Compose writes its progress to stderr, so a failure's explanation is there.
        Err(format!(
            "{}{}",
            stdout,
            String::from_utf8_lossy(&output.stderr)
        ))
    }
}

/// Connect a hub to a coordination server, into one more organization — or again into one
/// it is connected to, for new addresses or a mesh key. What the connect screen does, and
/// the wizard's last step. A running hub is started again on the configs this writes.
#[command]
pub async fn connect_hub(
    authorizing: tauri::State<'_, AuthorizeState>,
    path: String,
    coord_server: String,
    identifier: String,
    description: Option<String>,
    hosts: Vec<konstruktor_core::connect::manifest::AdvertisedHost>,
    reachable_hosts: Vec<String>,
    mesh_key: create::MeshKeyRequest,
    on_event: Channel<CreateEvent>,
) -> Result<ConnectOutcome, String> {
    let cancel = authorizing.begin();
    let dir = PathBuf::from(path);

    let done = create::connect(
        &create::ConnectAnswers {
            dir: dir.clone(),
            coord_server,
            identifier,
            description,
            hosts,
            reachable_hosts,
            mesh_key,
            engine_key: Default::default(),
            services: None,
            described: Default::default(),
        },
        &cancel,
        &move |event| {
            let _ = on_event.send(event);
        },
    )
    .await;
    authorizing.end();
    let done = done.map_err(|e| e.to_string())?;
    let restarted = restart_if_running(&dir).await?;
    Ok(ConnectOutcome {
        organization: done.organization.clone(),
        organizations: done.credentials.organizations(),
        mesh_requested: done.mesh_requested,
        mesh_granted: done.mesh_granted,
        reporter_enabled: done.reporter_enabled,
        restarted,
    })
}

/// What the connect screen shows after connecting, besides "done".
#[derive(Serialize)]
pub struct ConnectOutcome {
    /// The organization that accepted the hub this time.
    organization: Option<String>,
    /// Every organization the hub is connected to now.
    organizations: Vec<String>,
    mesh_requested: bool,
    mesh_granted: bool,
    reporter_enabled: bool,
    /// The hub was running, and was started again on its new configs.
    restarted: bool,
}

/// Disconnect a hub from one organization: the coordination server lets go of it there,
/// and a running hub is started again on configs that no longer take that organization's
/// tokens. Answers the organizations it is still connected to.
#[command]
pub async fn disconnect_hub(path: String, organization: String) -> Result<Vec<String>, String> {
    let dir = PathBuf::from(path);
    let done = create::disconnect(&dir, &organization)
        .await
        .map_err(|e| e.to_string())?;
    restart_if_running(&dir).await?;
    Ok(done.organizations)
}

/// Starts a running hub again, so its services read the configs just written; leaves a
/// stopped one for its next start.
async fn restart_if_running(dir: &std::path::Path) -> Result<bool, String> {
    if !konstruktor_core::compose::is_up(dir).await {
        return Ok(false);
    }
    konstruktor_core::start::start(dir, &|_| {})
        .await
        .map_err(|e| e.to_string())?;
    Ok(true)
}

// --- a hub's services, after creation ----------------------------------------

/// What adding `add` and removing `remove` would do to the hub at `path` — or why it
/// cannot be done. Nothing is sent anywhere; the dialog shows this before it asks.
#[command]
pub fn plan_service_change(
    path: String,
    add: Vec<konstruktor_core::catalog::ServiceId>,
    remove: Vec<konstruktor_core::catalog::ServiceId>,
) -> Result<konstruktor_core::services::ServicePlan, String> {
    let config = konstruktor_core::profile::read_profile(std::path::Path::new(&path))
        .map_err(|e| e.to_string())?
        .config;
    // By what the hub's images have said of themselves: which services keep Rekuest in.
    konstruktor_core::services::plan(
        &config,
        &konstruktor_core::contract::known(std::path::Path::new(&path)),
        &konstruktor_core::services::ServiceChange {
            add,
            remove,
            ..Default::default()
        },
    )
    .map_err(|e| e.to_string())
}

/// Change a hub's services: re-authorize with the new set through the device-code flow
/// (cancellable with [`cancel_authorization`] while it waits), write the files, and —
/// when `apply` — bring the stack to them, streaming compose's output as `log` events.
#[command]
pub async fn change_services(
    app: tauri::AppHandle,
    authorizing: tauri::State<'_, AuthorizeState>,
    started: tauri::State<'_, StartedStacks>,
    path: String,
    add: Vec<konstruktor_core::catalog::ServiceId>,
    remove: Vec<konstruktor_core::catalog::ServiceId>,
    apply: bool,
    on_event: Channel<CreateEvent>,
) -> Result<ServicesOutcome, String> {
    use konstruktor_core::services;

    let answers = services::answers_from_disk(
        std::path::Path::new(&path),
        services::ServiceChange {
            add,
            remove,
            ..Default::default()
        },
    )
    .map_err(|e| e.to_string())?;

    let cancel = authorizing.begin();
    let done = services::change_services(&answers, apply, &cancel, &move |event| {
        let _ = on_event.send(event);
    })
    .await;
    authorizing.end();
    let done = done.map_err(|e| e.to_string())?;

    if done.applied {
        // This brought the stack up, so the same bookkeeping a whole-stack `up` does.
        started.started(&path);
        crate::tray::poke(&app);
    }
    Ok(ServicesOutcome {
        plan: done.plan,
        applied: done.applied,
        mesh_requested: done.connected.mesh_requested,
        mesh_granted: done.connected.mesh_granted,
    })
}

/// What the services dialog shows once the change went through.
#[derive(Serialize)]
pub struct ServicesOutcome {
    plan: konstruktor_core::services::ServicePlan,
    applied: bool,
    mesh_requested: bool,
    mesh_granted: bool,
}

// --- the compose file, by hand ---------------------------------------------

/// The compose file and whether a previous version is there to go back to.
#[derive(Debug, Serialize)]
pub struct ComposeFileView {
    contents: String,
    /// What the generator would write from the profile today — the "reset" target.
    generated: String,
    has_backup: bool,
}

#[command]
pub fn read_compose_file(path: String) -> Result<ComposeFileView, String> {
    let dir = PathBuf::from(path);
    Ok(ComposeFileView {
        contents: compose_file::read(&dir).map_err(|e| e.to_string())?,
        // An engine has no profile; its editor simply has nothing to reset to.
        generated: compose_file::regenerate(&dir).unwrap_or_default(),
        has_backup: compose_file::has_backup(&dir),
    })
}

#[command]
pub fn read_compose_backup(path: String) -> Result<Option<String>, String> {
    compose_file::read_backup(&PathBuf::from(path)).map_err(|e| e.to_string())
}

/// Writes the file, keeping the previous one as `docker-compose.yaml.bak`. Refuses
/// anything that is not YAML with a `services:` mapping — see the core for why.
#[command]
pub fn write_compose_file(path: String, contents: String) -> Result<(), String> {
    compose_file::write(&PathBuf::from(path), &contents).map_err(|e| e.to_string())
}

/// Docker's own verdict on the file on disk: `None` when it accepts it, otherwise what
/// it printed. An `Err` means the engine could not be asked at all.
#[command]
pub async fn validate_compose_file(path: String) -> Result<Option<String>, String> {
    match compose_file::validate(&PathBuf::from(path)).await {
        Ok(()) => Ok(None),
        Err(problem) if problem.contains("executable file not found") => Err(problem),
        Err(problem) => Ok(Some(problem)),
    }
}

// --- backups -------------------------------------------------------------------

/// Where a backup started now would land, for the dialog to show before it starts.
#[command]
pub fn backup_folder(path: String, target: String) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    backup::backup_folder(
        &backup::BackupRequest {
            dir: PathBuf::from(path),
            target: PathBuf::from(target),
        },
        now,
    )
    .display()
    .to_string()
}

/// Backs the hub's data up into `target`, narrating over `on_event`.
///
/// The dump needs the database up; the core starts it for the dump and stops it again
/// if it was down, so the started set is left alone — nothing the user did not start
/// stays running afterwards.
#[command]
pub async fn backup_deployment(
    app: tauri::AppHandle,
    path: String,
    target: String,
    on_event: Channel<backup::BackupEvent>,
) -> Result<backup::BackupReport, String> {
    let request = backup::BackupRequest {
        dir: PathBuf::from(path),
        target: PathBuf::from(target),
    };
    let result = backup::run(&request, &move |event| {
        let _ = on_event.send(event);
    })
    .await
    .map_err(|e| e.to_string());
    crate::tray::poke(&app);
    result
}

// --- installing and starting an engine ----------------------------------------------

use konstruktor_core::remedy::{InstallerId, StartTarget};
use tokio_util::sync::CancellationToken;

/// The installer that is running, if one is, so a Cancel button has something to pull.
///
/// One at a time: two `brew install`s racing for the same lock would only report a lock
/// error, and there is nothing sensible to show for that.
#[derive(Default)]
pub struct InstallState(Mutex<Option<CancellationToken>>);

impl InstallState {
    fn begin(&self) -> Result<CancellationToken, String> {
        let mut slot = self.0.lock().map_err(|e| e.to_string())?;
        if slot.is_some() {
            return Err("an install is already running".into());
        }
        let token = CancellationToken::new();
        *slot = Some(token.clone());
        Ok(token)
    }

    fn end(&self) {
        if let Ok(mut slot) = self.0.lock() {
            *slot = None;
        }
    }

    fn cancel(&self) {
        if let Ok(slot) = self.0.lock() {
            if let Some(token) = slot.as_ref() {
                token.cancel();
            }
        }
    }
}

/// Streamed to the setup panel. Both types are `konstruktor_core::remedy`'s — the
/// executor moved there so `konstruktor doctor --fix` runs the identical plan.
pub use konstruktor_core::remedy::{InstallLine, InstallOutcome};

/// Runs one of the fixed installers, streaming its output over `on_line`.
#[command]
pub async fn install_engine(
    state: tauri::State<'_, InstallState>,
    installer: InstallerId,
    on_line: Channel<InstallLine>,
) -> Result<InstallOutcome, String> {
    let token = state.begin()?;
    let outcome = konstruktor_core::remedy::install(installer, &token, &move |line| {
        let _ = on_line.send(line);
    })
    .await;
    state.end();
    outcome
}

#[command]
pub async fn cancel_install(state: tauri::State<'_, InstallState>) -> Result<(), String> {
    state.cancel();
    Ok(())
}

/// Launches the product behind a stopped daemon, and returns without waiting for it.
#[command]
pub async fn start_engine(target: StartTarget) -> Result<(), String> {
    konstruktor_core::remedy::launch(target).await
}

/// Restarts Windows after an installer asked for it. The panel confirms first.
#[command]
pub async fn restart_computer() -> Result<(), String> {
    konstruktor_core::remedy::restart_computer().await
}

// --- restore -----------------------------------------------------------------------

#[command]
pub fn read_backup_manifest(backup: String) -> Result<backup::BackupManifest, String> {
    restore::read_manifest(&PathBuf::from(backup)).map_err(|e| e.to_string())
}

/// What restoring `backup` into the hub at `path` would mean — the comparison the dialog
/// shows before asking for the hub's name. Never touches anything.
#[command]
pub async fn restore_plan(
    path: String,
    backup: String,
    method: restore::DbMethod,
    restore_postgres: bool,
    restore_minio: bool,
) -> Result<restore::RestorePlan, String> {
    restore::plan(&restore::RestoreRequest {
        dir: PathBuf::from(path),
        backup: PathBuf::from(backup),
        method,
        restore_postgres,
        restore_minio,
    })
    .await
    .map_err(|e| e.to_string())
}

/// The restore itself. Leaves the stack running — the health check needs it up — so
/// it is counted as started by this app, the way pressing Start would be.
#[command]
pub async fn restore_deployment(
    app: tauri::AppHandle,
    started: tauri::State<'_, StartedStacks>,
    path: String,
    backup: String,
    method: restore::DbMethod,
    restore_postgres: bool,
    restore_minio: bool,
    on_event: Channel<restore::RestoreEvent>,
) -> Result<restore::RestoreReport, String> {
    let request = restore::RestoreRequest {
        dir: PathBuf::from(&path),
        backup: PathBuf::from(backup),
        method,
        restore_postgres,
        restore_minio,
    };
    let result = restore::run(&request, &move |event| {
        let _ = on_event.send(event);
    })
    .await
    .map_err(|e| e.to_string());
    if result.is_ok() {
        started.started(&path);
    }
    crate::tray::poke(&app);
    result
}

#[cfg(test)]
mod wire_shape {
    use super::*;
    use konstruktor_core::config::hub::{build_hub_config, HubConfigOptions};
    use konstruktor_core::status::{ChannelView, ServiceView};

    /// The keys `src/api/types.ts` declares for each of these types.
    ///
    /// Nothing typechecks the frontend against Rust: a renamed or dropped field here
    /// compiles, ships, and shows up as an empty dashboard or a clipboard that copies
    /// `undefined`. These lists are the contract, and they are what makes it safe to move
    /// this module's derivations into `konstruktor-core` — the shape may not move with
    /// them.
    const HUB_STATUS: &[&str] = &[
        "profile",
        "authorized",
        "identifier",
        "authorized_at",
        "coord_server",
        "connected",
        "gateway_url",
        "admin_user",
        "admin_password",
        "services",
        "mesh_hostname",
        "advertised_port",
        "advertised_hosts",
        "channel",
        "storage",
    ];
    const SERVICE_VIEW: &[&str] = &["id", "name", "host", "url", "health_url", "image", "tag"];
    const CHANNEL_VIEW: &[&str] = &["tag", "tags"];

    fn keys(value: &serde_json::Value) -> Vec<String> {
        let mut found: Vec<String> = value
            .as_object()
            .expect("an object")
            .keys()
            .cloned()
            .collect();
        found.sort();
        found
    }

    fn sorted(names: &[&str]) -> Vec<String> {
        let mut names: Vec<String> = names.iter().map(|s| s.to_string()).collect();
        names.sort();
        names
    }

    fn a_status() -> HubStatus {
        let config = build_hub_config(&HubConfigOptions {
            device_id: "device".into(),
            coord_server: "go.arkitekt.live".into(),
            ..Default::default()
        });
        HubStatus {
            authorized: true,
            identifier: Some("lab-hub".into()),
            authorized_at: Some("2026-01-01T00:00:00Z".into()),
            coord_server: Some("go.arkitekt.live".into()),
            connected: Vec::new(),
            gateway_url: "http://localhost:7080".into(),
            admin_user: config.global_admin.clone(),
            admin_password: config.global_admin_password.clone(),
            services: vec![ServiceView {
                id: "rekuest".into(),
                name: "Rekuest".into(),
                host: "rekuest".into(),
                url: "http://localhost:7080/rekuest".into(),
                health_url: Some("http://localhost:7080/rekuest/ht?format=json".into()),
                image: Some("jhnnsrs/rekuest:next".into()),
                tag: Some("next".into()),
            }],
            channel: ChannelView {
                tag: Some("next".into()),
                tags: vec!["next".into()],
            },
            storage: konstruktor_core::config::hub::storage_mode_of(&config),
            mesh_hostname: None,
            advertised_port: 7080,
            advertised_hosts: Vec::new(),
            profile: profile::hub_profile(config),
        }
    }

    /// The three types Phase 4 moved into `konstruktor-core`. Each carries
    /// `rename_all = "camelCase"`, and each is read by a component that would silently
    /// render nothing if a key came back snake_case: `EngineSetupPanel` reads
    /// `needsReboot` and `stage`, `BugReportDialog` reads `issueUrl` and `logError`.
    #[test]
    fn the_moved_types_keep_their_camel_case_keys() {
        use konstruktor_core::remedy::{InstallLine, InstallOutcome};
        use konstruktor_core::report::BugReport;

        let line = serde_json::to_value(InstallLine {
            line: "brew install colima".into(),
            stderr: false,
            stage: true,
        })
        .expect("it serializes");
        assert_eq!(keys(&line), sorted(&["line", "stderr", "stage"]));

        let outcome = serde_json::to_value(InstallOutcome {
            ok: false,
            needs_reboot: true,
            cancelled: false,
            message: Some("winget wants a restart".into()),
        })
        .expect("it serializes");
        assert_eq!(
            keys(&outcome),
            sorted(&["ok", "needsReboot", "cancelled", "message"])
        );

        let report = serde_json::to_value(BugReport {
            service: "mikro".into(),
            repo: Some("https://github.com/arkitektio/mikro-server-next".into()),
            issue_url: Some("https://example.invalid/issues/new".into()),
            title: "mikro: ".into(),
            body: "### What happened".into(),
            redactions: 3,
            log_error: None,
        })
        .expect("it serializes");
        assert_eq!(
            keys(&report),
            sorted(&[
                "service",
                "repo",
                "issueUrl",
                "title",
                "body",
                "redactions",
                "logError",
            ])
        );
    }

    #[test]
    fn hub_status_serializes_the_keys_the_frontend_reads() {
        let value = serde_json::to_value(a_status()).expect("it serializes");
        assert_eq!(keys(&value), sorted(HUB_STATUS));
        assert_eq!(keys(&value["services"][0]), sorted(SERVICE_VIEW));
        assert_eq!(keys(&value["channel"]), sorted(CHANNEL_VIEW));
    }

    /// `profile` is passed through whole and the dashboard reads into it, so the envelope
    /// around the config has to survive too.
    #[test]
    fn the_profile_envelope_is_passed_through_whole() {
        let value = serde_json::to_value(a_status()).expect("it serializes");
        assert_eq!(
            keys(&value["profile"]),
            sorted(&["version", "kind", "backend", "config"])
        );
    }
}

// --- scheduled jobs ---------------------------------------------------------------------------

/// A hub's scheduled jobs and what wakes them. See `konstruktor_core::schedule`.
#[tauri::command]
pub async fn schedule_overview(
    path: String,
) -> Result<konstruktor_core::schedule::Overview, String> {
    konstruktor_core::schedule::overview(std::path::Path::new(&path))
        .await
        .map_err(|e| e.to_string())
}

/// Turn a job's running by itself on or off, or move it (`at`).
#[tauri::command]
pub async fn schedule_choose(
    path: String,
    service: String,
    job: String,
    enabled: bool,
    at: Option<String>,
) -> Result<Option<konstruktor_core::schedule::Planned>, String> {
    konstruktor_core::schedule::choose(
        std::path::Path::new(&path),
        &service,
        &job,
        enabled,
        at.as_deref(),
    )
    .await
    .map_err(|e| e.to_string())
}

/// Choose what wakes the hub's jobs: `container`, `host` or `off`. What was done, in lines.
#[tauri::command]
pub async fn schedule_mode(path: String, mode: String) -> Result<Vec<String>, String> {
    use konstruktor_core::config::hub::SchedulerMode;
    let mode = match mode.as_str() {
        "container" => SchedulerMode::Container,
        "host" => SchedulerMode::Host,
        "off" => SchedulerMode::Off,
        other => return Err(format!("`{other}` is not a scheduler mode")),
    };
    // A host timer calls the CLI, not this app: the one installed beside it.
    let exe = std::env::current_exe()
        .ok()
        .and_then(|app| app.parent().map(|dir| dir.join(if cfg!(windows) { "konstruktor.exe" } else { "konstruktor" })))
        .filter(|cli| cli.exists())
        .or_else(|| which_konstruktor())
        .ok_or("the `konstruktor` command is not installed, and a host timer calls it: install it, or choose the container")?;
    konstruktor_core::schedule::set_mode(std::path::Path::new(&path), mode, &exe, &|_| {})
        .await
        .map(|changed| changed.said)
        .map_err(|e| e.to_string())
}

/// The `konstruktor` CLI on the PATH, if there is one.
fn which_konstruktor() -> Option<std::path::PathBuf> {
    let name = if cfg!(windows) {
        "konstruktor.exe"
    } else {
        "konstruktor"
    };
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// Run one job now, under its lock, recorded beside the scheduled runs; the run.
#[tauri::command]
pub async fn schedule_run_now(
    path: String,
    service: String,
    job: String,
) -> Result<konstruktor_core::schedule::Run, String> {
    let dir = std::path::Path::new(&path);
    let config = konstruktor_core::profile::read_profile(dir)
        .map_err(|e| e.to_string())?
        .config;
    let description = konstruktor_core::contract::description_of(dir, &config, &service)
        .await
        .ok_or_else(|| {
            format!("`{service}` is not a service of this hub whose image describes itself")
        })?;
    let declared = description
        .jobs
        .get(&job)
        .ok_or_else(|| format!("`{service}` offers no job `{job}`"))?;
    let ran = konstruktor_core::schedule::run_job(
        dir,
        &service,
        &job,
        declared,
        konstruktor_core::schedule::Asked {
            trigger: konstruktor_core::schedule::Trigger::Manual,
            deadline: None,
            extra: &[],
        },
        &|_| {},
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok(ran.run)
}
