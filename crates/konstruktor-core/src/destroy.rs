//! Removing a deployment completely: its containers, its data, its files, its entry.
//!
//! The other destructive paths each leave something standing on purpose — `down` keeps
//! the data, [`purge_data`] keeps the folder and the configuration, forgetting keeps
//! everything and only stops listing it. [`delete`] is the answer to "make it as if this
//! hub had never been created", and the reason both live in the core rather than in a
//! front end is that each is a sequence with an order that matters, not a single call.
//!
//! Where the data is depends on the profile's storage mode (`config::hub::StorageMode`).
//! With the default named volumes, `docker compose down --volumes` is what removes it;
//! with the folder opt-out the stack declares no data volumes and that command removes
//! nothing, so the directories are deleted from the host. [`purge_data`] does whichever
//! applies — it takes the stack down with its volumes *and* removes the directories a
//! folder-mode profile names — and it is the only place data is deleted from.
//!
//! An authorized hub is also listed on a coordination server this machine does not own.
//! [`delete`] takes it off that list first, as the hub itself — see [`crate::deregister`]
//! — and only then removes anything here: the login that can ask is in a volume the
//! local delete destroys, so afterwards nobody on this machine could. A server that
//! cannot be asked therefore stops the delete, unless the caller says
//! [`ServerSide::LeaveRegistered`].
//!
//! What it deliberately does **not** touch:
//!
//! * **Anything in the folder that Konstruktor did not write.** A deployment folder is
//!   whatever folder it was made in, a home directory included. [`delete`] removes what
//!   [`crate::owned`] names and nothing else; the folder itself goes only if that left it
//!   empty, and a home or root directory never does.
//! * **Images.** `docker compose down --rmi local` would take them, but images are shared
//!   between hubs and expensive to fetch again; removing them would slow down every other
//!   deployment on the machine to tidy up after one.
//! * **An engine's registration.** A plugin engine is an app on its coordination server,
//!   with a different login and no way to withdraw itself.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde::Serialize;

use crate::compose;
use crate::config::hub::HubConfig;
use crate::deregister::{self, ServerOutcome};
use crate::profile;
use crate::reclaim::{self, SkippedMount};
use crate::registry::{self, DeploymentRecord};

#[derive(Debug, thiserror::Error)]
pub enum DeleteError {
    #[error("Konstruktor does not know a deployment with this id")]
    UnknownDeployment,
    #[error("The deployment folder could not be resolved: {0}")]
    Unresolvable(String),
    #[error(
        "Refusing to delete `{0}`: that is not a deployment folder. \
         Remove the deployment from the list instead."
    )]
    NotADeployment(String),
    #[error(
        "Docker could not take the stack down, so nothing was deleted — the containers \
         and volumes would have been left with no folder to remove them from. {0}"
    )]
    ComposeFailed(String),
    #[error(
        "The hub could not be removed from its coordination server, so nothing was \
         deleted: {0}. Deleting it locally anyway leaves it listed there."
    )]
    NotDeregistered(String),
    #[error(
        "The hub's login for its coordination server could not be used on this machine, \
         so nothing was deleted: {0}"
    )]
    LoginUnavailable(String),
    #[error(
        "The hub is gone from its coordination server, but Docker could not take the \
         stack down, so nothing on this machine was deleted. Delete it again once Docker \
         works. {0}"
    )]
    ComposeFailedAfterDeregistering(String),
    #[error(
        "The stack was taken down, but not everything Konstruktor wrote could be removed: \
         {0}. Delete it again once that is sorted out."
    )]
    FilesNotRemoved(String),
    #[error("The stack was taken down, but this hub's data could not be removed: {0}")]
    DataNotRemoved(String),
    #[error("This hub's configuration could not be read, so its data could not be found: {0}")]
    ProfileUnreadable(String),
    #[error("Everything was removed, but the deployment list could not be saved: {0}")]
    RegistryNotSaved(String),
}

/// What deleting one deployment would take with it, worked out before anything is done.
#[derive(Debug, Clone, Serialize)]
pub struct DeletionPlan {
    /// The folder the deployment is in, canonicalized.
    pub path: String,
    /// What a delete removes from it, as paths: everything Konstruktor wrote there that is
    /// on disk now, and nothing else ([`crate::owned`]).
    pub removes: Vec<String>,
    /// The folder is a home or root directory. It stays whatever a delete leaves in it;
    /// any other folder goes with the deployment when nothing else is in it.
    pub folder_protected: bool,
    /// The hub's name, which is what the user is asked to type back.
    pub name: String,
    /// The source checkouts under `mounts/` that the lock says Konstruktor cloned, which
    /// go with the hub and may hold work that exists nowhere else.
    pub checkouts: Vec<String>,
    /// The deployment holds an identifier on a coordination server.
    pub was_authorized: bool,
    /// Deleting will take it off that server first: it is a hub, and it has the login to
    /// ask with. An authorized deployment without this stays listed there.
    pub will_deregister: bool,
    /// The coordination server it was authorized against, to be named in the warning.
    pub coord_server: Option<String>,
    /// The data directories a purge would remove, resolved. Named rather than guessed at
    /// by the UI: `db_data` and `rustfs_data` are defaults, not constants, and a profile
    /// in the wild can point somewhere else entirely.
    pub data_dirs: Vec<String>,
    /// Mounts neither a purge nor a delete will follow, and why.
    pub skipped: Vec<SkippedMount>,
    /// The hub is on a mesh. Its tailnet state is a named volume, so `down --volumes`
    /// destroys it — and the key that joined the mesh was single-use, so the hub cannot
    /// simply come back. Worth saying before either destructive action, not after.
    pub on_a_mesh: bool,
    /// Where the data is — the engine's volumes, which `down --volumes` removes, or
    /// directories in the folder, which are `data_dirs`. Decides what the dialogs say.
    pub storage: crate::config::hub::StorageMode,
}

/// What actually happened, step by step.
///
/// A bare `Result` would answer "did it work"; the question a user asks after a failed
/// delete is "what is still on my machine", and only a per-step account answers that.
#[derive(Debug, Clone, Serialize)]
pub struct Deletion {
    pub path: String,
    /// What became of the hub's entry on its coordination server.
    pub server: ServerOutcome,
    /// The containers, networks and volumes are gone.
    pub stack_removed: bool,
    /// Everything Konstruktor wrote into the folder is gone.
    pub files_removed: bool,
    /// The folder itself is gone: it held nothing else, and was not a home or a root.
    pub folder_removed: bool,
    /// The folder is a home or root directory, and was never going to be removed.
    pub folder_protected: bool,
    /// What the folder still holds, by name, when it stayed because it was not empty:
    /// nothing Konstruktor recognises as its own.
    pub left_behind: Vec<String>,
    /// Konstruktor no longer lists it.
    pub forgotten: bool,
}

/// Whether a folder is one a delete may remove once it is empty.
///
/// Never a reason to refuse the delete: a hub made in a home directory is deleted like
/// any other, file by file, and what this decides is only whether the folder it was in is
/// allowed to go afterwards. Pure, and separate from the filesystem, so the cases that
/// matter can be tested without building a directory tree for each one; `home` is passed
/// rather than looked up for the same reason.
///
/// The depth rule is the blunt one that catches what the named check misses: a folder
/// made for a deployment is at least two levels below the root (`/home/someone/MyHub`),
/// so keeping anything shallower costs nothing and rules out `/`, `/home` and `C:\`.
pub fn may_remove_folder(dir: &Path, home: Option<&Path>) -> bool {
    if home.is_some_and(|home| dir == home) {
        return false;
    }

    dir.components()
        .filter(|c| matches!(c, std::path::Component::Normal(_)))
        .count()
        >= 2
}

/// Resolves and validates the folder a record points at, touching nothing.
///
/// Every guard is here rather than at the call site, and the caller is given an id rather
/// than being trusted with a path: the front end cannot ask for an arbitrary directory to
/// be removed, only for a deployment it can already see to be deleted.
pub fn plan(record: &DeploymentRecord) -> Result<(PathBuf, DeletionPlan), DeleteError> {
    let dir = std::fs::canonicalize(&record.path)
        .map_err(|e| DeleteError::Unresolvable(format!("{}: {e}", record.path)))?;

    // The one check that says "this is ours". A registry entry pointing somewhere that no
    // longer holds a deployment is a stale entry, not a licence to delete that folder.
    // What counts as a deployment is `profile::holds_a_deployment`'s to say, so that
    // resolving one and deleting one cannot disagree.
    let Some(kind) = profile::holds_a_deployment(&dir) else {
        return Err(DeleteError::NotADeployment(dir.display().to_string()));
    };

    // A profile that will not parse costs the preview its data directories, not the whole
    // plan: `delete` then removes what the fixed names and the lock say is ours.
    let profile = profile::read_profile(&dir).ok();
    let owned = crate::owned::of(&dir, kind, profile.as_ref().map(|p| &p.config));
    let found = profile
        .as_ref()
        .map(|profile| reclaim::data_dirs(&dir, &profile.config))
        .unwrap_or_default();
    let on_a_mesh = profile
        .as_ref()
        .and_then(|profile| profile.config.mesh.as_ref())
        .is_some_and(|mesh| mesh.enabled);

    let plan = DeletionPlan {
        path: dir.display().to_string(),
        removes: owned.present(&dir),
        folder_protected: !may_remove_folder(&dir, dirs::home_dir().as_deref()),
        name: record.name.clone(),
        checkouts: owned.checkouts(&dir),
        // Connected anywhere, by its credentials: a hub is created unconnected, and a
        // self-contained one is registered in its own coordination server — which goes with
        // the rest of it — and holds none.
        was_authorized: kind == profile::DeploymentKind::Hub
            && (crate::credentials::credentials_path(&dir).is_file()
                || dir.join(crate::deregister::DEREGISTERED_FILENAME).is_file()),
        // By the credentials rather than the record: they are what the server is asked
        // with, and a delete that already removed the hub there has moved them aside.
        will_deregister: kind == profile::DeploymentKind::Hub
            && crate::credentials::credentials_path(&dir).is_file(),
        coord_server: record.coord_server.clone(),
        data_dirs: found
            .removable
            .iter()
            .map(|p| p.display().to_string())
            .collect(),
        skipped: found.skipped,
        on_a_mesh,
        storage: profile
            .as_ref()
            .map(|profile| crate::config::hub::storage_mode_of(&profile.config))
            .unwrap_or_default(),
    };
    Ok((dir, plan))
}

/// Takes the stack down, including its volumes and anything left over from an earlier
/// shape of the compose file.
///
/// Blocking, and its output is kept: it is the only thing that explains a failure, and a
/// failure here stops the delete.
fn compose_down(dir: &Path, config: Option<&HubConfig>) -> Result<(), DeleteError> {
    // The apps the plugin engine started first: they are no part of the compose project,
    // and the hub's network cannot go while they are on it.
    crate::docker::remove_plugin_containers(dir).map_err(DeleteError::ComposeFailed)?;
    let output = crate::docker::command()
        .args(compose::down_everything())
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| DeleteError::ComposeFailed(format!("Could not run docker: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        return Err(DeleteError::ComposeFailed(if detail.is_empty() {
            "docker compose exited with an error.".to_string()
        } else {
            detail.to_string()
        }));
    }
    // `down --volumes` takes only the volumes a service mounts: not a retired cluster's.
    let project = compose::project_name(&dir.to_string_lossy());
    for retired in config
        .into_iter()
        .flat_map(|config| &config.db.retired)
        .filter(|r| !r.contains('/'))
    {
        let volume = format!("{project}_{retired}");
        let output = crate::docker::command()
            .args(["volume", "rm", &volume])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| DeleteError::ComposeFailed(format!("Could not run docker: {e}")))?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !output.status.success() && !stderr.contains("no such volume") {
            return Err(DeleteError::ComposeFailed(stderr.trim().to_string()));
        }
    }
    Ok(())
}

/// Whether a delete also takes the hub off its coordination server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerSide {
    /// Ask the server first, and delete nothing here if it does not agree.
    Deregister,
    /// Delete locally and leave the hub listed — for a server that is gone for good, or
    /// one that cannot remove hubs.
    LeaveRegistered,
}

/// Deletes one deployment, entirely.
///
/// The order is the whole point:
///
/// 1. the coordination server, for a hub that was authorized — the login it is asked
///    with lives in a volume, so it can only be asked while the volumes are still there;
/// 2. compose down, with volumes — it reads the compose file out of the folder, so it can
///    only run while the folder is still there;
/// 3. what Konstruktor wrote into the folder, and the folder itself if that emptied it;
/// 4. the registry entry.
///
/// A failure at step 1 or 2 **aborts**, leaving everything on this machine exactly as it
/// was. Deleting the files while the containers are still up is the one mistake here
/// that cannot be undone from inside the app — the stack would keep running with nothing
/// left to stop it by — and deleting the volumes of a hub the server would not let go of
/// leaves it listed there with no login left to remove it. Being unable to delete a hub
/// while Docker is off is merely inconvenient.
pub async fn delete(id: &str, server: ServerSide) -> Result<Deletion, DeleteError> {
    let mut store = registry::load();
    let record = store
        .deployments
        .iter()
        .find(|d| d.id == id)
        .ok_or(DeleteError::UnknownDeployment)?
        .clone();

    let (dir, plan) = plan(&record)?;

    // Read before the stack goes down and long before the files do: the images are in
    // the profile, and the profile is one of the files we are about to remove — as is the
    // lock that says which the others are. A profile that will not parse is not fatal
    // here — the delete simply loses its ability to repair ownership, and says so if it
    // then hits one.
    let config = profile::read_profile(&dir)
        .ok()
        .map(|profile| profile.config);
    let images = config
        .as_ref()
        .map(reclaim::repair_images)
        .unwrap_or_default();
    let kind = profile::holds_a_deployment(&dir)
        .ok_or_else(|| DeleteError::NotADeployment(dir.display().to_string()))?;
    let may_go = !plan.folder_protected;

    let outcome = match (plan.will_deregister, server) {
        (false, _) => ServerOutcome::NotRegistered,
        (true, ServerSide::LeaveRegistered) => ServerOutcome::LeftRegistered,
        // Told apart because the remedies differ: a server that will not do it can be
        // left behind, a login this machine could not get at is a reason to try again.
        (true, ServerSide::Deregister) => {
            deregister::deregister(&dir)
                .await
                .map_err(|e| match e.is_local() {
                    true => DeleteError::LoginUnavailable(e.to_string()),
                    false => DeleteError::NotDeregistered(e.to_string()),
                })?
        }
    };

    // Blocking, both of them, and long: a dev hub's checkouts take a while to remove.
    let removed = dir.clone();
    let cleared = tokio::task::spawn_blocking(move || {
        compose_down(&removed, config.as_ref()).map_err(|error| match (outcome, error) {
            (
                ServerOutcome::Removed | ServerOutcome::AlreadyGone,
                DeleteError::ComposeFailed(detail),
            ) => DeleteError::ComposeFailedAfterDeregistering(detail),
            (_, error) => error,
        })?;

        // Named thing by named thing, never the folder: whatever else is in it was there
        // before us or put there since, and is not ours. Worked out only now, because
        // asking the server can itself leave something here — the rescued login of a hub
        // with no reporter to hand it to.
        let owned = crate::owned::of(&removed, kind, config.as_ref());
        crate::owned::remove(&removed, &owned, may_go, &images)
            .map_err(DeleteError::FilesNotRemoved)
    })
    .await
    .map_err(|e| DeleteError::FilesNotRemoved(e.to_string()))??;

    store.deployments.retain(|d| d.id != id);
    registry::save(&store).map_err(|e| DeleteError::RegistryNotSaved(e.to_string()))?;

    Ok(Deletion {
        path: dir.display().to_string(),
        server: outcome,
        stack_removed: true,
        files_removed: true,
        folder_removed: cleared.folder_removed,
        folder_protected: plan.folder_protected,
        left_behind: cleared.left_behind,
        forgotten: true,
    })
}

/// What a data purge removed, and what it deliberately did not.
#[derive(Debug, Clone, Serialize)]
pub struct DataPurge {
    pub path: String,
    /// The containers and networks are gone; the stack has to be started again.
    pub stack_removed: bool,
    /// The data directories that are gone.
    pub removed: Vec<String>,
    /// Mounts left alone, and why — an absolute or escaping mount in a hand-edited
    /// profile is reported, never followed.
    pub skipped: Vec<SkippedMount>,
}

/// Removes the resolved data directories, and reports what happened to each.
///
/// Split out from [`purge_data`] so it can be tested: everything above it shells out to
/// Docker, and this is the half that decides what is deleted.
///
/// A failure on one directory does not stop the others. The question a user asks after a
/// failed purge is "what is still on my machine", and only finishing the job and then
/// reporting per-directory answers it.
fn purge_dirs(dir: &Path, config: &HubConfig) -> (Vec<String>, Vec<String>) {
    let found = reclaim::data_dirs(dir, config);
    let images = reclaim::repair_images(config);

    let mut removed = Vec::new();
    let mut failures = Vec::new();
    for target in found.removable {
        match reclaim::remove_tree(&target, dir, &images) {
            Ok(()) => removed.push(target.display().to_string()),
            Err(e) => failures.push(e.to_string()),
        }
    }
    (removed, failures)
}

/// Deletes a hub's data, and leaves the hub.
///
/// Keyed by id like [`delete`], so it goes through the same [`plan`] guards and no caller
/// can name a directory to be removed. What survives is everything that is not data: the
/// folder, `hub_config.yaml`, the credentials, `docker-compose.yaml`, `configs/` and a dev
/// hub's `mounts/` — by construction, since the only paths removed are the ones
/// `reclaim::resolve_mount` handed back.
///
/// The containers come down first and that is not optional: the data directories cannot
/// be removed from under a running Postgres.
///
/// The directories are **resolved before** the stack is taken down, so a profile that
/// names something we will not touch is reported without having stopped the hub for
/// nothing.
pub fn purge_data(id: &str) -> Result<DataPurge, DeleteError> {
    let store = registry::load();
    let record = store
        .deployments
        .iter()
        .find(|d| d.id == id)
        .ok_or(DeleteError::UnknownDeployment)?
        .clone();

    let (dir, _) = plan(&record)?;

    // No fallback to hardcoded `db_data` / `rustfs_data` if this fails. Guessing which
    // directories to remove recursively is exactly what the guards exist to prevent.
    let profile =
        profile::read_profile(&dir).map_err(|e| DeleteError::ProfileUnreadable(e.to_string()))?;
    let config = profile.config;

    let skipped = reclaim::data_dirs(&dir, &config).skipped;

    compose_down(&dir, Some(&config))?;

    let (removed, failures) = purge_dirs(&dir, &config);
    if !failures.is_empty() {
        return Err(DeleteError::DataNotRemoved(failures.join("; ")));
    }

    Ok(DataPurge {
        path: dir.display().to_string(),
        stack_removed: true,
        removed,
        skipped,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_home_directory_is_never_removed() {
        let home = Path::new("/home/someone");
        assert!(!may_remove_folder(home, Some(home)));
    }

    #[test]
    fn neither_is_the_root_or_anything_directly_under_it() {
        for shallow in ["/", "/home", "/opt"] {
            assert!(
                !may_remove_folder(Path::new(shallow), None),
                "{shallow} should have been kept"
            );
        }
    }

    /// A scratch directory of our own, since there is no `tempfile` here and this needs a
    /// real path for `canonicalize` and `holds_a_hub` to have anything to say.
    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "konstruktor-destroy-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        dir
    }

    fn record_at(dir: &Path) -> DeploymentRecord {
        DeploymentRecord {
            id: "abc".into(),
            name: "MyHub".into(),
            path: dir.display().to_string(),
            kind: "hub".into(),
            project: "myhub".into(),
            created_at: "2026-01-01T00:00:00Z".into(),
            last_generated_at: None,
            coord_server: None,
            identifier: None,
        }
    }

    /// The guard that matters most: a registry entry can outlive the folder it names, or
    /// name one the user has since put something else in. Neither is a licence to delete
    /// it recursively.
    #[test]
    fn refuses_a_folder_that_holds_no_hub() {
        let dir = scratch("no-hub");
        std::fs::write(dir.join("holiday-photos.txt"), "not a hub").unwrap();

        let outcome = plan(&record_at(&dir));
        assert!(
            matches!(outcome, Err(DeleteError::NotADeployment(_))),
            "expected a refusal, got {outcome:?}"
        );
        assert!(dir.exists(), "planning must never remove anything");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn plans_a_real_deployment_folder_without_touching_it() {
        let dir = scratch("real-hub");
        std::fs::write(dir.join(crate::profile::HUB_CONFIG_FILENAME), "{}").unwrap();
        // No service of this profile runs from a checkout, so this one is somebody's own.
        std::fs::create_dir_all(dir.join("mounts").join("rekuest")).unwrap();

        // Connected: the coordination server's login is in the folder.
        std::fs::write(dir.join(crate::credentials::CREDENTIALS_FILENAME), "{}").unwrap();
        let mut record = record_at(&dir);
        record.identifier = Some("mylab".into());

        let (resolved, plan) = plan(&record).expect("a real hub folder plans");
        assert_eq!(resolved, std::fs::canonicalize(&dir).unwrap());
        assert_eq!(plan.name, "MyHub");
        assert!(plan.checkouts.is_empty(), "{:?}", plan.checkouts);
        assert!(plan.was_authorized);
        assert!(dir.exists());

        std::fs::remove_dir_all(&dir).ok();
    }

    /// What decides whether the server is asked is the login in the folder, not the
    /// registry's memory of an authorization.
    #[test]
    fn a_hub_deregisters_only_while_it_holds_its_credentials() {
        let dir = scratch("deregisters");
        std::fs::write(dir.join(crate::profile::HUB_CONFIG_FILENAME), "{}").unwrap();

        let mut record = record_at(&dir);
        record.identifier = Some("mylab".into());
        record.coord_server = Some("go.arkitekt.live".into());

        let (_, before) = plan(&record).expect("plans");
        assert!(!before.will_deregister);
        assert_eq!(before.coord_server.as_deref(), Some("go.arkitekt.live"));

        std::fs::write(dir.join(crate::credentials::CREDENTIALS_FILENAME), "{}").unwrap();
        let (_, after) = plan(&record).expect("plans");
        assert!(after.will_deregister);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// A plugin engine has no profile — one deployer container, no `hub_config.yaml` —
    /// and deleting one has to work all the same.
    #[test]
    fn plans_an_engine_folder_by_its_compose_file() {
        let dir = scratch("engine");
        std::fs::write(dir.join("docker-compose.yaml"), "services: {}").unwrap();

        let mut record = record_at(&dir);
        record.kind = "engine".into();
        record.name = "MyEngine".into();

        let (_, plan) = plan(&record).expect("an engine folder plans");
        assert_eq!(plan.name, "MyEngine");
        assert!(plan.checkouts.is_empty());
        assert!(dir.exists(), "planning must never remove anything");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// The half of the purge that decides what is deleted, over a folder laid out like a
    /// real deployment. Everything that is not data has to survive it — this is the test
    /// that would catch a purge that started eating the configuration or a dev hub's
    /// checkouts.
    #[test]
    fn purges_the_data_and_nothing_else() {
        use crate::config::hub::{build_hub_config, HubConfigOptions};

        let dir = scratch("purge");
        for data in ["db_data", "rustfs_data"] {
            std::fs::create_dir_all(dir.join(data)).unwrap();
            std::fs::write(dir.join(data).join("some.db"), "rows").unwrap();
        }
        std::fs::create_dir_all(dir.join("configs")).unwrap();
        std::fs::write(dir.join("configs").join("Caddyfile"), "caddy").unwrap();
        std::fs::create_dir_all(dir.join("mounts").join("rekuest")).unwrap();
        std::fs::write(dir.join("mounts").join("rekuest").join("main.py"), "src").unwrap();
        std::fs::write(dir.join(crate::profile::HUB_CONFIG_FILENAME), "{}").unwrap();
        std::fs::write(dir.join("hub_credentials.json"), "{}").unwrap();
        std::fs::write(dir.join("docker-compose.yaml"), "services: {}").unwrap();

        // The folder mode: with the default volumes there would be no directory to
        // purge, and `compose down --volumes` would be doing this instead.
        let config = build_hub_config(&HubConfigOptions {
            storage: crate::config::hub::StorageMode::DeploymentFolder,
            ..Default::default()
        });
        let (removed, failures) = purge_dirs(&dir, &config);

        assert!(failures.is_empty(), "{failures:?}");
        assert_eq!(removed.len(), 2);
        assert!(!dir.join("db_data").exists());
        assert!(!dir.join("rustfs_data").exists());

        for survivor in [
            crate::profile::HUB_CONFIG_FILENAME,
            "hub_credentials.json",
            "docker-compose.yaml",
        ] {
            assert!(
                dir.join(survivor).exists(),
                "{survivor} must survive a purge"
            );
        }
        assert!(dir.join("configs").join("Caddyfile").exists());
        assert!(
            dir.join("mounts").join("rekuest").join("main.py").exists(),
            "a dev hub's checkouts are not data and must survive"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// The desktop app is handed errors as text, and offers "delete locally anyway" by how
    /// this one begins — `serverRefusedDeletion` in `src/api/index.ts`.
    #[test]
    fn the_server_refusal_reads_the_way_the_app_recognises_it() {
        let refusal = DeleteError::NotDeregistered("it did not answer".into()).to_string();
        assert!(
            refusal.starts_with("The hub could not be removed from its coordination server"),
            "{refusal}"
        );
    }

    /// The home check is an exact match, not a prefix: `MyHub` living *inside* the home
    /// directory is the normal case, and a folder whose name merely starts the same way
    /// is somebody else's business but still shaped like a deployment.
    #[test]
    fn only_the_home_directory_itself_is_protected() {
        let home = Path::new("/home/someone");
        assert!(may_remove_folder(
            Path::new("/home/someone/MyHub"),
            Some(home)
        ));
        assert!(may_remove_folder(
            Path::new("/home/someone-else"),
            Some(home)
        ));
        assert!(may_remove_folder(Path::new("/srv/hubs/MyHub"), Some(home)));
    }

    /// A hub made in a home directory is planned like any other — it used to be refused,
    /// and could then not be deleted at all — and the plan names only what is ours.
    #[test]
    fn a_plan_names_what_konstruktor_wrote_and_nothing_else() {
        let dir = scratch("names");
        let dir = std::fs::canonicalize(&dir).unwrap();
        std::fs::write(dir.join(crate::profile::HUB_CONFIG_FILENAME), "{}").unwrap();
        std::fs::write(dir.join("docker-compose.yaml"), "services: {}").unwrap();
        std::fs::write(dir.join("holiday-photos.txt"), "not a hub").unwrap();

        let (_, plan) = plan(&record_at(&dir)).expect("plans");
        let named = |name: &str| dir.join(name).display().to_string();
        assert_eq!(
            plan.removes,
            [
                named("docker-compose.yaml"),
                named(crate::profile::HUB_CONFIG_FILENAME)
            ]
        );
        assert!(!plan.folder_protected);

        std::fs::remove_dir_all(&dir).ok();
    }
}
