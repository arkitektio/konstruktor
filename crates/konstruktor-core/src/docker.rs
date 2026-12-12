//! Everything Konstruktor needs to know about the container engine on this machine.
//!
//! Both front ends share it: the wizard's first step and the CLI's `doctor` reach the
//! same verdict from the same probe.
//!
//! Every question here is asked through the engine's own CLI rather than its API socket.
//! A socket path is a guess that goes stale — Docker Desktop 4.13+ serves the user socket
//! from `~/.docker/run/docker.sock` and only creates `/var/run/docker.sock` when a setting
//! is on, and Colima, Rancher, OrbStack and Podman each have their own — whereas the CLI
//! resolves its own endpoint from its contexts. Asking the binary is the only lookup that
//! is correct on all of them, and it is what the rest of this crate already does for
//! `compose`.

use crate::paths::canonical as canonicalize;
use std::collections::HashMap;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::engine_probe::{self, Engine, EngineBrand, EngineKind};
use crate::remedy::{self, Platform, Prereqs, Remedy};

/// The oldest Compose that has every flag the generated stacks and the dashboard rely on
/// (`--ansi never`, `ps --format json`, `config --format json`). Older is refused rather
/// than failing later in a confusing place.
const MIN_COMPOSE: (u64, u64, u64) = (2, 20, 0);
/// Engine API 1.41 is Docker 20.10 — the first with compose v2 as a plugin. Podman
/// reports a compatible number.
const MIN_API: (u64, u64) = (1, 41);

/// A daemon round trip is the only call here that can block on a socket nobody is serving,
/// so every one of them is bounded. The dashboard polls the probe, so an unbounded call
/// would not hang once — it would pile up.
const DAEMON_TIMEOUT: Duration = Duration::from_secs(5);
/// Listing containers and resolving images walk more data; they get a little longer.
const QUERY_TIMEOUT: Duration = Duration::from_secs(10);
/// A restart is a different kind of wait: the engine sends SIGTERM and then waits out the
/// container's whole stop grace period — 10 seconds by default, and a compose file is free
/// to ask for more — before killing it and starting it again. Anything near the query
/// timeout would abandon perfectly ordinary restarts.
const RESTART_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Container {
    pub id: Option<String>,
    pub names: Option<Vec<String>>,
    /// The image reference the container was created from, as written in the compose
    /// file — a tag, e.g. `jhnnsrs/rekuest:next`.
    pub image: Option<String>,
    /// The resolved id of that image *at the moment the container was created*. It stops
    /// matching the tag's current id as soon as a newer image is pulled over the tag,
    /// which is how the dashboard knows an update is waiting to be applied.
    pub image_id: Option<String>,
    pub labels: Option<HashMap<String, String>>,
    /// The human sentence the engine writes for this container, e.g. "Up 2 hours".
    pub status: Option<String>,
    /// The machine-readable state, e.g. "running".
    pub state: Option<String>,
    /// `com.docker.compose.service` — what the dashboard groups by.
    pub service: Option<String>,
}

/// What we found when we looked for a container engine.
///
/// Every field is answered independently, because the three ways this can go wrong have
/// three different remedies: no CLI means "install Docker", a CLI without the compose
/// plugin means "install a newer Docker", and a CLI whose daemon does not answer means
/// "start Docker". Nothing here panics — "Docker is missing" is the ordinary case this
/// exists to report, not an error.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct DockerProbe {
    /// The engine binary is there.
    pub cli: bool,
    /// `docker --version`, e.g. "27.3.1".
    pub cli_version: Option<String>,
    /// `docker compose` is available — it is a plugin, and the CLI can exist without it.
    pub compose: bool,
    /// `docker compose version --short`, e.g. "2.29.7".
    pub compose_version: Option<String>,
    /// The daemon answered. Required to *run* anything.
    pub daemon: bool,
    /// The Engine API version the daemon reports.
    pub api_version: Option<String>,
    /// Total memory the daemon sees, in bytes.
    pub memory: Option<i64>,
    /// Why the daemon could not be reached, when it could not.
    pub error: Option<String>,
    /// Which engine this is about, so the UI can name it rather than assuming Docker.
    /// `None` when nothing was found at all.
    pub engine: Option<EngineKind>,
    /// Which product is behind it — what to tell the user to start, or update.
    pub brand: EngineBrand,
    /// The OS the probe ran on, so a UI needs no second opinion on what to recommend.
    pub platform: Platform,
    /// The verdict, so the front ends read it rather than each re-deriving the priority
    /// of the failures. Kept in step with [`DockerProbe::state`] by [`probe`].
    pub state: DockerState,
    /// What to do about it, primary first. Empty when ready.
    pub remedies: Vec<Remedy>,
}

impl Default for Platform {
    fn default() -> Self {
        Platform::current()
    }
}

/// The engine reduced to the one thing a UI has to decide: what to tell the user next.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum DockerState {
    Ready,
    /// No engine binary is there at all — offer an install.
    #[default]
    Missing,
    /// The CLI is present but `compose` is not — offer a newer Docker.
    NoCompose,
    /// Everything is installed but the daemon is silent — say "start Docker".
    NoDaemon,
    /// Everything answers, but Compose or the engine predates what the generated stacks
    /// need — offer an update. After the daemon check, so the API version is known.
    TooOld,
}

impl DockerProbe {
    pub fn state(&self) -> DockerState {
        if !self.cli {
            DockerState::Missing
        } else if !self.compose {
            DockerState::NoCompose
        } else if !self.daemon {
            DockerState::NoDaemon
        } else if self.too_old() {
            DockerState::TooOld
        } else {
            DockerState::Ready
        }
    }

    /// Compose or the daemon predates what we generate. An unparseable version is not
    /// "too old": refusing to work over a banner we could not read would be a bug of
    /// ours, not a fault of theirs.
    fn too_old(&self) -> bool {
        let compose_old = self
            .compose_version
            .as_deref()
            .and_then(parse_version)
            .map(|v| v < MIN_COMPOSE)
            .unwrap_or(false);
        let api_old = self
            .api_version
            .as_deref()
            .and_then(parse_version)
            .map(|(major, minor, _)| (major, minor) < MIN_API)
            .unwrap_or(false);
        compose_old || api_old
    }

    /// Fills the derived fields — the verdict and its remedies — from the raw findings.
    pub fn finish(mut self) -> DockerProbe {
        self.platform = Platform::current();
        self.state = self.state();
        self.remedies = remedy::remedies(
            self.state,
            self.brand,
            self.engine,
            self.platform,
            &Prereqs::detect(self.platform),
        );
        self
    }

    pub fn is_ready(&self) -> bool {
        self.state() == DockerState::Ready
    }

    /// What to call this engine in a sentence, before we know which one it is.
    pub fn engine_label(&self) -> &'static str {
        self.engine.map(EngineKind::label).unwrap_or("Docker")
    }
}

/// Runs an engine command with a deadline, capturing its output.
///
/// `kill_on_drop` is what makes the timeout real: [`tokio::time::timeout`] only drops the
/// future, it does not reap the child, so without it a probe against a hung socket would
/// leave a `docker` process behind — once per poll, forever.
pub(crate) async fn run(
    cmd: &mut tokio::process::Command,
    timeout: Duration,
) -> Result<Output, String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    match tokio::time::timeout(timeout, cmd.output()).await {
        Ok(result) => result.map_err(|e| e.to_string()),
        Err(_) => Err(format!("timed out after {}s", timeout.as_secs())),
    }
}

/// The stderr of a failed command, or a generic line when it said nothing.
fn failure(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if stderr.is_empty() {
        format!("exited with {}", output.status)
    } else {
        stderr
    }
}

/// Runs a command that must produce JSON, and parses it.
pub(crate) async fn json(
    engine: &Engine,
    args: &[&str],
    timeout: Duration,
) -> Result<Value, String> {
    let output = run(engine.async_command().args(args), timeout).await?;
    if !output.status.success() {
        return Err(failure(&output));
    }
    serde_json::from_slice(&output.stdout).map_err(|e| e.to_string())
}

/// Reads a list of JSON objects out of engine output.
///
/// The two engines disagree on the shape: Docker's `--format json` writes one object per
/// line, Podman's writes a single array. `inspect` writes an array on both. Accepting
/// either here means no call site has to care which engine it is talking to.
fn json_list(stdout: &[u8]) -> Vec<Value> {
    let text = String::from_utf8_lossy(stdout);
    let text = text.trim();
    if text.is_empty() {
        return Vec::new();
    }

    if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(text) {
        return items;
    }

    text.lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// The arguments for a throwaway container that gives a tree back to its owner.
///
/// The engine daemon runs as root and creates bind-mount targets as root, so the data
/// directories a hub keeps inside its folder end up owned by root and by whatever uid the
/// container wrote as. A desktop user cannot then delete them. The daemon is the only
/// thing on this machine with the authority to undo that, so we borrow it: a container
/// that does nothing but `chown`, over a mount of the tree in question.
///
/// It chowns rather than deletes, on purpose. The removal stays on the host, where every
/// guard in `destroy` still applies; a container running `rm -rf` as root over a
/// caller-supplied path is a far worse thing to get wrong.
///
/// `None` when the path cannot be expressed as a `--mount` argument — see below. The
/// caller reports that rather than inventing an escaping scheme.
///
/// Why each flag:
///
/// * `--mount` rather than `-v`, because `-v host:/target` splits on colons and a
///   deployment folder is named by the user. `--mount` has its own unquotable character,
///   the comma, which is what the `None` is for.
/// * `--entrypoint chown`, because every candidate image has an entrypoint of its own.
///   The engine resolves it through the container's `PATH`, so the bare name avoids
///   guessing between `/bin/chown` and `/usr/bin/chown`.
/// * `-Rh`: `-R` for the tree, `-h` to act on a symlink itself. Both GNU and busybox
///   `chown -R` default to `-P`, so it will not follow a link out of `/target`.
/// * `--user 0:0`, because an image is free to declare a non-root `USER`, and the whole
///   point is to act as root.
/// * `--network none` and `--read-only`, because nothing here needs either. A bind mount
///   stays writable under `--read-only`, which covers only the container's own layer.
/// * `--pull=never`, so a destructive action the user is watching can never turn into a
///   silent image download over a slow link.
pub fn chown_args(host_path: &str, image: &str, uid: u32, gid: u32) -> Option<Vec<String>> {
    // `--mount` takes comma-separated key=value pairs and offers no quoting, so a comma in
    // the path would be read as the start of another option. A newline is refused for the
    // same reason: it cannot survive the round trip intact.
    if host_path.contains(',') || host_path.contains('\n') {
        return None;
    }

    Some(
        [
            "run",
            "--rm",
            "--network",
            "none",
            "--read-only",
            "--pull=never",
            "--user",
            "0:0",
            "--entrypoint",
            "chown",
            "--mount",
            &format!("type=bind,source={host_path},target=/target"),
            image,
            "-Rh",
            &format!("{uid}:{gid}"),
            "/target",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
    )
}

/// Whether an image is already on this machine.
///
/// `image inspect` rather than reading a `run` failure for "Unable to find image": the
/// exit status is the same answer, and it does not depend on the daemon's locale or on
/// wording that changes between versions.
pub fn image_present(image: &str) -> bool {
    engine_probe::command()
        .args(["image", "inspect", image])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// Runs a command that must not touch the daemon, so it stays fast and cannot hang.
/// `None` means the binary could not be executed at all.
fn probe_command(engine: &Engine, args: &[&str]) -> Option<String> {
    let output = engine.command().args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

/// The version out of a `… version` banner, wherever in the line it sits.
///
/// The banners put it in different places — `Docker version 27.3.1, build ce122…` against
/// `Docker Compose version v5.1.3` — so this looks for the first token that actually looks
/// like a version rather than counting words. Counting words is what the first cut did,
/// and it reported Compose's version as the literal string "version".
pub(crate) fn parse_cli_version(line: &str) -> Option<String> {
    line.split_whitespace()
        .map(|token| token.trim_end_matches(','))
        .find(|token| {
            let digits = token.strip_prefix('v').unwrap_or(token);
            digits.starts_with(|c: char| c.is_ascii_digit())
        })
        .map(str::to_string)
}

/// `2.29.7`, `v2.29.7`, `2.29.7-desktop.1` and `1.47` all become comparable numbers.
pub(crate) fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    let core = text.trim().trim_start_matches('v');
    let core = core
        .split(|c: char| c == '-' || c == '+' || c == ' ')
        .next()?;
    let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
    let major = parts.next()??;
    let minor = parts.next().flatten().unwrap_or(0);
    let patch = parts.next().flatten().unwrap_or(0);
    Some((major, minor, patch))
}

/// The API version out of a `version --format '{{json .}}'` payload.
///
/// Docker reports the daemon's under `Server.ApiVersion`; Podman, which is its own client
/// and server, reports `Client.APIVersion`. Both spellings of the key are in the wild.
pub(crate) fn parse_api_version(version: &Value) -> Option<String> {
    [
        "/Server/ApiVersion",
        "/Server/APIVersion",
        "/Client/APIVersion",
        "/Client/ApiVersion",
    ]
    .into_iter()
    .filter_map(|path| version.pointer(path))
    .find_map(Value::as_str)
    .map(str::to_string)
}

/// Total memory out of an `info --format '{{json .}}'` payload — Docker capitalises its
/// keys, Podman nests the same number under a lowercase `host`.
pub(crate) fn parse_mem_total(info: &Value) -> Option<i64> {
    ["/MemTotal", "/host/memTotal"]
        .into_iter()
        .filter_map(|path| info.pointer(path))
        .find_map(Value::as_i64)
}

pub async fn probe() -> DockerProbe {
    let mut probe = DockerProbe::default();

    // Which engine, and where. This prefers one whose daemon answers, so a machine with
    // both Docker and Podman installed uses the one that is actually running — and it
    // hands back the `info` it had to fetch to find out, so the daemon is asked once.
    let Some(found) = engine_probe::discover(DAEMON_TIMEOUT).await else {
        // Nothing installed. `Missing` is the verdict, and it is not an error.
        return probe.finish();
    };
    let engine = found.engine;

    probe.engine = Some(engine.kind);
    probe.brand = found.brand;
    probe.cli = true;
    probe.cli_version = probe_command(&engine, &["--version"])
        .as_deref()
        .and_then(parse_cli_version);

    // `compose version` is answered by the CLI itself and needs no daemon, so a stopped
    // engine still reports it. `--short` is not understood by the earliest Compose v2
    // builds, and a failed parse there would report a working Compose as missing — which
    // is a hard block with a download link attached. Plain `compose version` is the
    // fallback.
    if let Some(version) = probe_command(&engine, &["compose", "version", "--short"]) {
        probe.compose = true;
        probe.compose_version = Some(version);
    } else if let Some(line) = probe_command(&engine, &["compose", "version"]) {
        probe.compose = true;
        probe.compose_version = parse_cli_version(&line);
    }

    match found.info {
        Some(info) => {
            probe.daemon = true;
            probe.memory = parse_mem_total(&info);
            // Only now, and only for the display: the API version is the one thing the
            // daemon check did not already answer, and it is not worth a wait when the
            // daemon is down.
            probe.api_version = json(
                &engine,
                &["version", "--format", "{{json .}}"],
                DAEMON_TIMEOUT,
            )
            .await
            .ok()
            .as_ref()
            .and_then(parse_api_version);
        }
        None => probe.error = found.error,
    }

    probe.finish()
}

/// Where the daemon's socket is on the daemon's side of things, for the deployer's bind
/// mount — or `None` to keep the engine's classic path.
///
/// Only Linux asks. Everywhere else the daemon runs in a VM, and the path the CLI's
/// context names is on the *host*: mounting it inside the VM would mount nothing. On
/// Linux the two are the same filesystem, and a rootless daemon really does serve from
/// `$XDG_RUNTIME_DIR/docker.sock` rather than `/var/run/docker.sock`.
pub async fn host_socket(engine: &Engine) -> Option<String> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let args: &[&str] = match engine.kind {
        EngineKind::Docker => &[
            "context",
            "inspect",
            "--format",
            "{{.Endpoints.docker.Host}}",
        ],
        EngineKind::Podman => &["info", "--format", "{{.Host.RemoteSocket.Path}}"],
    };
    let output = run(engine.async_command().args(args), DAEMON_TIMEOUT)
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    socket_path(&text, engine.kind.container_socket())
}

/// The path out of an endpoint, when it is a local socket somewhere other than the
/// default. `tcp://` and `ssh://` endpoints have no path to mount.
pub(crate) fn socket_path(endpoint: &str, default: &str) -> Option<String> {
    let path = endpoint.strip_prefix("unix://").unwrap_or(endpoint);
    if !path.starts_with('/') || path == default {
        return None;
    }
    Some(path.to_string())
}

/// The containers belonging to the compose project in `path`.
///
/// The generated stack carries no `arkitekt.*` labels — it is a plain compose project —
/// so its containers are identified by the directory compose was run in, which stays
/// stable even when two deployments would derive the same project name.
///
/// Two calls, because neither alone has everything: `ps` knows the human status sentence
/// ("Up 2 hours") and nothing else knows it, while `inspect` is the only one that gives
/// the labels as a map and the resolved image id. `ps --format json` flattens labels into
/// a comma-joined string that cannot be parsed back, and omits the image id entirely.
/// Whether a container's status says it exited with an error: a code other than 0, or
/// than a stop's signal (137, 143). `None` when it did not exit.
pub fn exited_with_error(status: Option<&str>) -> Option<bool> {
    let code = status?.strip_prefix("Exited (")?.split(')').next()?;
    Some(!matches!(code.trim(), "0" | "137" | "143"))
}

pub async fn list_deployment_containers(path: &str) -> Result<Vec<Container>, String> {
    // The sync accessor, not `discover`: this runs behind a dashboard that has already
    // probed, so the answer is cached. On a cold path it costs one `--version` and no
    // daemon round trip, which is short enough to do on the runtime thread.
    let engine = engine_probe::engine();

    let dir = canonicalize(path).map_err(|e| e.to_string())?;
    let filter = format!(
        "label=com.docker.compose.project.working_dir={}",
        dir.to_string_lossy()
    );

    let listed = run(
        engine
            .async_command()
            .args(["ps", "-a", "--filter", &filter, "--format", "{{json .}}"]),
        QUERY_TIMEOUT,
    )
    .await?;
    if !listed.status.success() {
        return Err(failure(&listed));
    }

    // The status sentence, keyed by the id `ps` prints — which is truncated, so the
    // lookup below matches on prefix against the full id `inspect` gives.
    let summaries: Vec<(String, Option<String>)> = json_list(&listed.stdout)
        .iter()
        .filter_map(|row| {
            let id = ["ID", "Id", "ContainerID"]
                .into_iter()
                .find_map(|key| row.get(key).and_then(Value::as_str))?;
            let status = row
                .get("Status")
                .and_then(Value::as_str)
                .map(str::to_string);
            Some((id.to_string(), status))
        })
        .collect();

    if summaries.is_empty() {
        // `inspect` with no arguments is an error, not an empty answer.
        return Ok(Vec::new());
    }

    let ids: Vec<&str> = summaries.iter().map(|(id, _)| id.as_str()).collect();
    let mut args = vec!["inspect"];
    args.extend_from_slice(&ids);
    let inspected = run(engine.async_command().args(&args), QUERY_TIMEOUT).await?;
    if !inspected.status.success() {
        return Err(failure(&inspected));
    }

    Ok(json_list(&inspected.stdout)
        .iter()
        .map(|c| container_from_inspect(c, &summaries))
        .collect())
}

/// One `inspect` payload as the dashboard wants it.
///
/// The two image fields are easy to swap and fail silently if you do: `Config.Image` is
/// the tag the compose file wrote, `Image` is the id it resolved to when the container was
/// created. The dashboard compares the latter against the tag's *current* id to spot an
/// update that was pulled but never applied.
fn container_from_inspect(c: &Value, summaries: &[(String, Option<String>)]) -> Container {
    let id = c.get("Id").and_then(Value::as_str).map(str::to_string);

    let labels: Option<HashMap<String, String>> = c
        .pointer("/Config/Labels")
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string())))
                .collect()
        });

    // `inspect` gives the single name, with the leading slash the API's vector also
    // carries. Both are kept as they are: the dashboard renders what it is given.
    let names = c
        .get("Name")
        .and_then(Value::as_str)
        .map(|name| vec![name.to_string()]);

    let status = id.as_ref().and_then(|full| {
        summaries
            .iter()
            .find(|(short, _)| full.starts_with(short.as_str()))
            .and_then(|(_, status)| status.clone())
    });

    Container {
        service: labels
            .as_ref()
            .and_then(|l| l.get("com.docker.compose.service").cloned()),
        id,
        names,
        image: c
            .pointer("/Config/Image")
            .and_then(Value::as_str)
            .map(str::to_string),
        image_id: c.get("Image").and_then(Value::as_str).map(str::to_string),
        status,
        state: c
            .pointer("/State/Status")
            .and_then(Value::as_str)
            .map(str::to_string),
        labels,
    }
}

/// What the local engine currently holds for one image reference.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ImageState {
    /// The reference as the compose file spells it, e.g. `jhnnsrs/rekuest:next`.
    pub image: String,
    /// The compose service this image belongs to, so the UI can line it up with the
    /// containers it already lists.
    pub service: String,
    /// Whether the engine has it at all. `false` means nothing has pulled it yet.
    pub present: bool,
    /// The id the tag resolves to *now*. Compared against a running container's
    /// `image_id` to tell "a newer image is pulled but not running yet".
    pub image_id: Option<String>,
    /// When that image was built, as the engine reports it.
    pub created: Option<String>,
    /// `RepoDigests` — the registry digests this image was pulled as, e.g.
    /// `jhnnsrs/rekuest@sha256:…`. What an upstream check compares against.
    #[serde(default)]
    pub repo_digests: Vec<String>,
}

/// Resolves every image the stack declares against the local engine.
///
/// Nothing here pulls or contacts a registry: this answers "what is on this machine",
/// which is all that is needed to spot an update that was downloaded but never applied.
/// Whether something *newer* exists upstream is a different question, and a registry
/// query this deliberately does not make.
pub async fn image_states(images: &[(String, String)]) -> Result<Vec<ImageState>, String> {
    let engine = engine_probe::engine();

    let mut states = Vec::with_capacity(images.len());
    for (service, image) in images {
        // A missing image is the ordinary case before the first pull, not an error: a
        // non-zero exit here means "not on this machine", which is the answer.
        let inspected = run(
            engine.async_command().args(["image", "inspect", image]),
            QUERY_TIMEOUT,
        )
        .await
        .ok()
        .filter(|output| output.status.success())
        .map(|output| json_list(&output.stdout))
        .and_then(|items| items.into_iter().next());

        states.push(ImageState {
            image: image.clone(),
            service: service.clone(),
            present: inspected.is_some(),
            image_id: inspected
                .as_ref()
                .and_then(|i| i.get("Id"))
                .and_then(Value::as_str)
                .map(str::to_string),
            created: inspected
                .as_ref()
                .and_then(|i| i.get("Created"))
                .and_then(Value::as_str)
                .map(str::to_string),
            repo_digests: inspected
                .as_ref()
                .and_then(|i| i.get("RepoDigests"))
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
        });
    }
    Ok(states)
}

/// A label of an image on this machine, e.g. `org.opencontainers.image.version`. `image`
/// is anything the engine resolves: a reference, or an image id. `None` when the image is
/// not here or carries no such label.
pub async fn image_label(image: &str, label: &str) -> Option<String> {
    let engine = engine_probe::engine();
    let output = run(
        engine.async_command().args(["image", "inspect", image]),
        QUERY_TIMEOUT,
    )
    .await
    .ok()
    .filter(|output| output.status.success())?;

    json_list(&output.stdout)
        .into_iter()
        .next()?
        .get("Config")?
        .get("Labels")?
        .get(label)?
        .as_str()
        .map(str::to_string)
        .filter(|value| !value.is_empty())
}

/// The Postgres major an image would run, from the `PG_MAJOR` environment variable.
///
/// The official Postgres images set it, and anything derived from them inherits it —
/// `jhnnsrs/daten` does. That makes the major readable without starting a container,
/// which matters because the two places that need it must not have side effects: a
/// restore *plan*, and the check before an update recreates the database.
///
/// `None` when the image is not on this machine or sets no such variable. Callers must
/// treat that as "could not tell", never as "compatible" — an image that does not say is
/// not an image that agrees.
pub async fn image_pg_major(image: &str) -> Option<u32> {
    image_env(image, "PG_MAJOR")
        .await
        .and_then(|major| major.trim().parse::<u32>().ok())
}

/// The exact Postgres version an image would run (`PG_VERSION`: `19~beta3-1.pgdg13+1`).
pub async fn image_pg_version(image: &str) -> Option<String> {
    image_env(image, "PG_VERSION").await
}

async fn image_env(image: &str, key: &str) -> Option<String> {
    let prefix = format!("{key}=");
    let engine = engine_probe::engine();
    let output = run(
        engine.async_command().args(["image", "inspect", image]),
        QUERY_TIMEOUT,
    )
    .await
    .ok()
    .filter(|output| output.status.success())?;

    json_list(&output.stdout)
        .into_iter()
        .next()?
        .get("Config")?
        .get("Env")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .find_map(|entry| entry.strip_prefix(prefix.as_str()))
        .map(str::to_string)
}

pub async fn restart_container(container_id: &str) -> Result<(), String> {
    let engine = engine_probe::engine();
    let output = run(
        engine.async_command().args(["restart", container_id]),
        RESTART_TIMEOUT,
    )
    .await?;

    if !output.status.success() {
        return Err(failure(&output));
    }
    // A restarted mesh sidecar has a new namespace; what shares it stays in the old one.
    let dir = engine
        .async_command()
        .args([
            "inspect",
            "--format",
            "{{index .Config.Labels \"com.docker.compose.project.working_dir\"}}",
            container_id,
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|dir| !dir.is_empty());
    if let Some(dir) = dir {
        crate::netns::rejoin(std::path::Path::new(&dir), &|_| {}).await?;
    }
    Ok(())
}

/// A plain `Command` for the discovered engine — what every call site that shells out to
/// `docker …` uses instead of naming the binary itself.
pub fn command() -> Command {
    engine_probe::command()
}

/// The label the plugin engine marks the containers it starts with, valued with its
/// `KABINET_DEPLOYER_ID` — the hub's [`crate::config::hub::PluginEngineBlock::deployer_id`].
pub const PLUGIN_LABEL: &str = "arkitekt.live.kabinet";

/// Removes the containers the plugin engine of the hub in `dir` started, and says how many.
///
/// They are the engine's, not the hub's compose project's, so `compose down` leaves them
/// running — attached to the hub's network, which it then cannot remove. A hub without an
/// engine, or a folder without a profile, has none.
pub fn remove_plugin_containers(dir: &std::path::Path) -> Result<usize, String> {
    let Ok(profile) = crate::profile::read_profile(dir) else {
        return Ok(0);
    };
    let Some(engine) = profile.config.plugin_engine.as_ref() else {
        return Ok(0);
    };
    let filter = format!("label={PLUGIN_LABEL}={}", engine.deployer_id);
    let listed = command()
        .args(["ps", "-aq", "--filter", &filter])
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("Could not run docker: {e}"))?;
    if !listed.status.success() {
        return Err(String::from_utf8_lossy(&listed.stderr).trim().to_string());
    }
    let ids: Vec<String> = String::from_utf8_lossy(&listed.stdout)
        .split_whitespace()
        .map(str::to_string)
        .collect();
    if ids.is_empty() {
        return Ok(0);
    }
    let removed = command()
        .args(["rm", "-f"])
        .args(&ids)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("Could not run docker: {e}"))?;
    if !removed.status.success() {
        return Err(String::from_utf8_lossy(&removed.stderr).trim().to_string());
    }
    Ok(ids.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both banners, because they put the version in different positions — the reason
    /// this looks for a version-shaped token instead of counting words.
    #[test]
    fn reads_the_version_out_of_either_docker_banner() {
        assert_eq!(
            parse_cli_version("Docker version 27.3.1, build ce1223035a").as_deref(),
            Some("27.3.1")
        );
        assert_eq!(
            parse_cli_version("Docker Compose version v5.1.3").as_deref(),
            Some("v5.1.3")
        );
        assert_eq!(parse_cli_version("nothing version-shaped here"), None);
    }

    #[test]
    fn each_failure_gets_its_own_verdict() {
        let ready = DockerProbe {
            cli: true,
            compose: true,
            daemon: true,
            ..Default::default()
        };
        assert_eq!(ready.state(), DockerState::Ready);

        assert_eq!(DockerProbe::default().state(), DockerState::Missing);
        assert_eq!(
            DockerProbe {
                cli: true,
                ..Default::default()
            }
            .state(),
            DockerState::NoCompose
        );
        assert_eq!(
            DockerProbe {
                cli: true,
                compose: true,
                ..Default::default()
            }
            .state(),
            DockerState::NoDaemon
        );
    }

    /// An engine that answers but predates what the stacks need is its own verdict,
    /// after the daemon check — the update advice depends on knowing the API version.
    #[test]
    fn an_old_engine_is_told_to_update_not_reinstalled() {
        let old_compose = DockerProbe {
            cli: true,
            compose: true,
            compose_version: Some("v2.5.0".into()),
            daemon: true,
            api_version: Some("1.47".into()),
            ..Default::default()
        };
        assert_eq!(old_compose.state(), DockerState::TooOld);

        let old_api = DockerProbe {
            cli: true,
            compose: true,
            compose_version: Some("2.29.7".into()),
            daemon: true,
            api_version: Some("1.40".into()),
            ..Default::default()
        };
        assert_eq!(old_api.state(), DockerState::TooOld);

        let current = DockerProbe {
            cli: true,
            compose: true,
            compose_version: Some("2.20.0".into()),
            daemon: true,
            api_version: Some("1.41".into()),
            ..Default::default()
        };
        assert_eq!(current.state(), DockerState::Ready);

        // A banner we could not parse is not held against anybody.
        let odd = DockerProbe {
            cli: true,
            compose: true,
            compose_version: Some("unknown".into()),
            daemon: true,
            ..Default::default()
        };
        assert_eq!(odd.state(), DockerState::Ready);
    }

    #[test]
    fn reads_versions_in_every_spelling() {
        assert_eq!(parse_version("2.29.7"), Some((2, 29, 7)));
        assert_eq!(parse_version("v2.29.7"), Some((2, 29, 7)));
        assert_eq!(parse_version("2.29.7-desktop.1"), Some((2, 29, 7)));
        assert_eq!(parse_version("1.47"), Some((1, 47, 0)));
        assert_eq!(parse_version("latest"), None);
    }

    /// The deployer mounts the socket where the daemon serves it; a rootless daemon does
    /// not serve at the classic path, and a remote endpoint has no path at all.
    #[test]
    fn a_rootless_socket_is_mounted_from_where_it_is() {
        assert_eq!(
            socket_path("unix:///run/user/1000/docker.sock", "/var/run/docker.sock").as_deref(),
            Some("/run/user/1000/docker.sock")
        );
        assert_eq!(
            socket_path("unix:///var/run/docker.sock", "/var/run/docker.sock"),
            None
        );
        assert_eq!(
            socket_path("tcp://10.0.0.2:2375", "/var/run/docker.sock"),
            None
        );
        assert_eq!(socket_path("", "/var/run/docker.sock"), None);
    }

    /// The finished probe carries its verdict and something to do about it, so neither
    /// front end has to work either out.
    #[test]
    fn a_finished_probe_carries_its_remedies() {
        let missing = DockerProbe::default().finish();
        assert_eq!(missing.state, DockerState::Missing);
        assert!(!missing.remedies.is_empty());
        assert!(missing.remedies[0].primary);

        let ready = DockerProbe {
            cli: true,
            compose: true,
            daemon: true,
            ..Default::default()
        }
        .finish();
        assert_eq!(ready.state, DockerState::Ready);
        assert!(ready.remedies.is_empty());
    }

    /// A missing binary is reported ahead of a silent daemon: sending somebody whose
    /// Docker is merely stopped to a download page wastes their time.
    #[test]
    fn a_missing_binary_outranks_a_silent_daemon() {
        assert_eq!(DockerProbe::default().state(), DockerState::Missing);
    }

    /// The timeout has to actually reap the child. `tokio::time::timeout` only drops the
    /// future; without `kill_on_drop` the abandoned process keeps running, and since the
    /// dashboard polls the probe that would leak one process per tick.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_timed_out_command_leaves_no_process_behind() {
        let mut cmd = tokio::process::Command::new("/bin/sleep");
        cmd.arg("30");
        let started = std::time::Instant::now();
        let result = run(&mut cmd, Duration::from_millis(200)).await;

        assert!(result.is_err(), "the deadline should have been hit");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the wait ended with the deadline, not with the command"
        );

        // The child is killed as the future drops, so nothing is left holding the sleep.
        let survivors = std::process::Command::new("pgrep")
            .args(["-f", "^/bin/sleep 30$"])
            .output()
            .expect("pgrep");
        assert!(
            survivors.stdout.is_empty(),
            "an abandoned child outlived its timeout"
        );
    }

    /// Docker writes one JSON object per line, Podman writes an array, and `inspect`
    /// writes an array on both. Every call site takes whichever it is given.
    #[test]
    fn reads_both_json_shapes() {
        let lines = br#"{"ID":"abc"}
{"ID":"def"}"#;
        assert_eq!(json_list(lines).len(), 2);

        let array = br#"[{"Id":"abc"},{"Id":"def"}]"#;
        assert_eq!(json_list(array).len(), 2);

        assert!(json_list(b"").is_empty());
        assert!(json_list(b"   \n ").is_empty());
    }

    /// Docker puts the daemon's API version under `Server`; Podman, which is its own
    /// server, puts it under `Client` and spells the key differently.
    #[test]
    fn reads_the_api_version_from_either_engine() {
        let docker: Value = serde_json::from_str(
            r#"{"Server":{"ApiVersion":"1.47"},"Client":{"ApiVersion":"1.47"}}"#,
        )
        .unwrap();
        assert_eq!(parse_api_version(&docker).as_deref(), Some("1.47"));

        let podman: Value =
            serde_json::from_str(r#"{"Client":{"APIVersion":"5.2.2"},"Server":null}"#).unwrap();
        assert_eq!(parse_api_version(&podman).as_deref(), Some("5.2.2"));

        assert_eq!(parse_api_version(&Value::Null), None);
    }

    #[test]
    fn reads_total_memory_from_either_engine() {
        let docker: Value = serde_json::from_str(r#"{"MemTotal":16777216}"#).unwrap();
        assert_eq!(parse_mem_total(&docker), Some(16777216));

        let podman: Value = serde_json::from_str(r#"{"host":{"memTotal":8388608}}"#).unwrap();
        assert_eq!(parse_mem_total(&podman), Some(8388608));
    }

    /// The two image fields are the ones that break quietly when swapped: `Config.Image`
    /// is the tag, `Image` is the id the dashboard compares to spot a pulled update.
    #[test]
    fn maps_an_inspect_payload_onto_the_dashboards_fields() {
        let payload: Value = serde_json::from_str(
            r#"{
                "Id": "1234567890abcdef1234567890abcdef",
                "Name": "/hub-rekuest-1",
                "Image": "sha256:deadbeef",
                "State": {"Status": "running"},
                "Config": {
                    "Image": "jhnnsrs/rekuest:next",
                    "Labels": {"com.docker.compose.service": "rekuest"}
                }
            }"#,
        )
        .unwrap();

        let summaries = vec![("1234567890ab".to_string(), Some("Up 2 hours".to_string()))];
        let container = container_from_inspect(&payload, &summaries);

        assert_eq!(container.image.as_deref(), Some("jhnnsrs/rekuest:next"));
        assert_eq!(container.image_id.as_deref(), Some("sha256:deadbeef"));
        assert_eq!(container.state.as_deref(), Some("running"));
        // Matched on prefix, because `ps` truncates the id and `inspect` does not.
        assert_eq!(container.status.as_deref(), Some("Up 2 hours"));
        assert_eq!(container.service.as_deref(), Some("rekuest"));
        // The leading slash is what the API's name vector carried too.
        assert_eq!(
            container.names.as_deref(),
            Some(["/hub-rekuest-1".to_string()].as_slice())
        );
    }
}
