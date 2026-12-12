use serde_norway::{Mapping, Value};

use crate::catalog::ServiceId;
use crate::config::hub::{
    DbBlock, HubConfig, LivekitBlock, PluginEngineBlock, RunsFrom, ServiceBlock,
    DB_COMPOSE_SERVICE, GRAPH_DB_COMPOSE_SERVICE, LIVEKIT_INTERNAL_PORT, TAKT_SOCKET_DIR,
    TAKT_SOCKET_PATH, TAKT_SOCKET_VOLUME,
};
use crate::config::mesh::{
    MESH_ENV_FILE, MESH_SOCKET as TAILSCALE_SOCKET, MESH_SOCKET_DIR as TAILSCALE_SOCKET_DIR,
    MESH_SOCKET_VOLUME as TAILSCALE_SOCKET_VOLUME, MESH_STATE_DIR,
};
use crate::credentials::CREDENTIALS_FILENAME;
use crate::generate::service::{list, map, s, secret_file, secret_path};
use crate::profile::HUB_CONFIG_FILENAME as PROFILE_FILENAME;

/// `docker-compose.yaml`, and the bucket manifest the storage init container reads.

fn empty_map() -> Value {
    Value::Mapping(Mapping::new())
}

fn insert(target: &mut Value, key: &str, value: Value) {
    if let Value::Mapping(m) = target {
        m.insert(Value::from(key), value);
    }
}

/// The bucket names a service declared, in the order it declared their purposes.
fn buckets_of(service: &ServiceBlock) -> Vec<String> {
    service.buckets.names()
}

/// `enabled`, then the services taken out that keep their data — whose database and
/// buckets stay provisioned (see [`ServiceBlock::retained`]).
fn provisioned(config: &HubConfig, enabled: &[ServiceId]) -> Vec<ServiceId> {
    let mut out = enabled.to_vec();
    for id in config.provisioned_services() {
        if !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

/// Where a dev hub's checkouts live, relative to the deployment folder.
///
/// One folder per service, named after the service — `./mounts/rekuest` — so the folder
/// tells you which repository you are in without reading a remote.
pub const MOUNTS_DIR: &str = "mounts";

/// The checkout folder for one service, as compose writes it.
pub fn mount_path(service: &ServiceBlock) -> String {
    format!("./{MOUNTS_DIR}/{}", service.host)
}

/// Where a service's config is mounted: `config.yaml` where the service runs, which is
/// where it looks for it when nothing says otherwise.
const CONFIG_IN_THE_WORKSPACE: &str = "/workspace/config.yaml";
/// Where it is mounted for a service that runs from a folder somebody named, outside that
/// folder — and the variable every service reads the path of its config from.
const CONFIG_BESIDE_A_FOLDER: &str = "/hub/config.yaml";
const CONFIG_FILE_VARIABLE: &str = "ARKITEKT_CONFIG_FILE";

fn compose_service(
    config: &HubConfig,
    service: &ServiceBlock,
    said: &crate::contract::Said,
) -> Value {
    // The config file is mounted *inside* the workspace, so on a dev hub the source mount
    // is the parent of the config mount. Docker resolves nested binds outermost-first
    // regardless of the order they are declared, so the config still lands on top of the
    // checkout rather than being hidden by it — but the two are written in that order
    // anyway, because reading them the other way round invites the wrong conclusion.
    //
    // The source is mounted where the image says its code sits. The config stays where
    // every service looks for it — `config.yaml` where it runs — with one exception: a
    // folder somebody named is theirs, used where it is, and a file mounted *into* it
    // would be created in it by the engine, as root, if it were not there. Such a
    // service is told where its config is instead, and nothing is put into the folder —
    // by the service either: it is mounted read-only, so that what runs in the container
    // (as root, as a rule) leaves no file of its own in somebody's working tree.
    let mut volumes = Vec::new();
    let in_place = match (service.mount_github, service.runs_from()) {
        (true, Some(RunsFrom::Folder(folder))) => {
            volumes.push(s(&format!("{folder}:{}:ro", service.source_path())));
            true
        }
        (true, _) => {
            volumes.push(s(&format!(
                "{}:{}",
                mount_path(service),
                service.source_path()
            )));
            false
        }
        (false, _) => false,
    };
    volumes.push(s(&format!(
        "./configs/{}.yaml:{}",
        service.host,
        if in_place {
            CONFIG_BESIDE_A_FOLDER
        } else {
            CONFIG_IN_THE_WORKSPACE
        }
    )));
    // Each secret the service declared, as a file only it is handed.
    for name in service.secrets.keys() {
        volumes.push(s(&format!(
            "./{}:{}:ro",
            secret_file(service, name),
            secret_path(service, name)
        )));
    }
    // Rekuest reaches takt's internal API through the socket in the volume the two share.
    if service.host == config.rekuest().host && config.takt_image().is_some() {
        volumes.push(s(&format!("{TAKT_SOCKET_VOLUME}:{TAKT_SOCKET_DIR}")));
    }

    let mut entries = vec![(
        "image",
        s(service
            .image
            .as_deref()
            .expect("a service without an image is never emitted")),
    )];
    // How a service is started is its image's to say (`serve`, or `debug` when asked for;
    // nothing in the GUI turns debug on). No command is written for an image that was not
    // asked — and its own only says what it is, so a hub is never written without asking.
    if let Some(command) = said
        .get(&service.host)
        .and_then(|said| said.command(service.debug))
    {
        entries.push((
            "command",
            list(command.iter().map(|part| s(part)).collect()),
        ));
    }
    if in_place {
        entries.push((
            "environment",
            map(vec![(CONFIG_FILE_VARIABLE, s(CONFIG_BESIDE_A_FOLDER))]),
        ));
    }
    entries.extend(vec![
        // By the profile's own names: the object storage was renamed from `minio` to
        // `rustfs`. See `infrastructure` for what each is waited on for.
        ("depends_on", dependencies(config, service)),
        ("stop_grace_period", s("2s")),
        ("volumes", list(volumes)),
        (
            "deploy",
            map(vec![(
                "restart_policy",
                map(vec![
                    ("condition", s("on-failure")),
                    ("delay", s("10s")),
                    ("max_attempts", Value::from(10)),
                    ("window", s("300s")),
                ]),
            )]),
        ),
    ]);
    map(entries)
}

/// One entry of a `depends_on` map: wait for `service` to be in `condition`.
pub(crate) fn after<'a>(service: &'a str, condition: &str) -> (&'a str, Value) {
    (service, map(vec![("condition", s(condition))]))
}

/// What something that uses the database, the Redis and — when `stores` — the object
/// store is started after, as a `depends_on` map.
///
/// Not merely *started*, for the two that have a moment between running and usable:
///
/// - the database has to be **healthy** ([`database_healthcheck`]): a service whose first
///   act is to open a connection would otherwise crash into its restart policy on every
///   cold start, and takt's own health check would count the wait against it;
/// - the bucket job has to have **completed**: it is the one-off container that creates
///   the buckets and the services' own user in the store, and a service started before it
///   has finished finds neither.
///
/// The Redis and the store itself only have to be started: both listen at once.
///
/// This orders `compose up`. It is not in the way of what is done to one service at a
/// time: Konstruktor's own preparation starts the database alone and runs each job with
/// `--no-deps`, an update recreates a service with `--no-deps`, and `stop` and `restart`
/// do not read conditions at all.
pub(crate) fn infrastructure(
    config: &HubConfig,
    database: bool,
    redis: bool,
    stores: bool,
) -> Vec<(&str, Value)> {
    let mut out = Vec::new();
    if database {
        out.push(after(DB_COMPOSE_SERVICE, "service_healthy"));
    }
    if redis {
        out.push(after(&config.local_redis.host, "service_started"));
    }
    if stores {
        out.push(after(&config.minio.host, "service_started"));
        out.push(after(
            &config.minio.init_container_host,
            "service_completed_successfully",
        ));
    }
    out
}

/// The infrastructure a service is started after: each part only for a service that
/// declared it uses it — which is also exactly what the file then holds, and a dependency
/// on a service that is not in the file is an error compose refuses the whole project
/// over.
fn dependencies(config: &HubConfig, service: &ServiceBlock) -> Value {
    let mut waits = infrastructure(
        config,
        !service.database_names_on(DB_COMPOSE_SERVICE).is_empty(),
        service.redis_config.is_some(),
        service.uses_datalayer(),
    );
    if !service.graph_databases.is_empty() {
        waits.insert(0, after(GRAPH_DB_COMPOSE_SERVICE, "service_healthy"));
    }
    map(waits)
}

/// How compose tells that the database takes connections: `pg_isready`, over TCP.
///
/// Over TCP on purpose. While a new cluster is being initialised the image runs a
/// temporary server that listens on its socket only — to create the databases — and
/// answers there before the real one is up; on the loopback address only the server that
/// stays answers. Asked often, since everything else in the stack waits on it.
fn database_healthcheck(config: &HubConfig) -> Value {
    healthcheck_of(&config.db)
}

fn healthcheck_of(db: &DbBlock) -> Value {
    map(vec![
        (
            "test",
            list(vec![
                s("CMD"),
                s("pg_isready"),
                s("-h"),
                s("127.0.0.1"),
                s("-U"),
                s(&db.postgres_user),
            ]),
        ),
        ("interval", s("3s")),
        ("timeout", s("5s")),
        ("retries", Value::from(40)),
    ])
}

/// The compose service Rekuest's reaper ran as, before takt took its work over.
///
/// Nothing generates it any more. It is named only to recognise a hub whose files predate
/// takt: such a hub runs a compose file with this service and without takt's, and must be
/// regenerated before its Rekuest can move to an image that expects takt.
pub fn legacy_reaper_host(config: &HubConfig) -> String {
    format!("{}-reaper", config.rekuest().host)
}

/// The compose services that move with `service` when its image moves, and are restarted
/// with it when its config changes: takt, for Rekuest. The two are one release and read one
/// config file.
pub fn companions(config: &HubConfig, service: &str) -> Vec<String> {
    if service == config.rekuest().host {
        config.takt_host().into_iter().collect()
    } else {
        Vec::new()
    }
}

/// The service `companion` moves with, if it is one: Rekuest, for takt.
/// Compose services that run another's image, and whose: `(follower, leader)`. Not in the
/// stack's images of their own, they are pinned to whatever build the leader is.
pub fn image_followers(config: &HubConfig) -> Vec<(String, String)> {
    match (config.running_coord(), config.running_lok()) {
        (Some(coord), Some(lok)) if coord.mesh.is_some() => vec![(
            crate::generate::coord::RECONCILER_HOST.to_string(),
            lok.host.clone(),
        )],
        _ => Vec::new(),
    }
}

pub fn companion_of(config: &HubConfig, companion: &str) -> Option<String> {
    (config.takt_host().as_deref() == Some(companion)).then(|| config.rekuest().host.clone())
}

/// takt: its own image, Rekuest's config (read-only: the same file, mounted where the image
/// looks for it) and the volume its internal socket lives in, which only Rekuest mounts
/// too — no source mount, no object storage. Its health is the
/// image's own `HEALTHCHECK` (`takt healthcheck`), which only passes once Rekuest has
/// migrated, so it depends on Rekuest having started — and on the database being healthy,
/// like everything that opens a connection to it.
fn takt_service(config: &HubConfig, image: &str) -> Value {
    let rekuest = config.rekuest();
    map(vec![
        ("image", s(image)),
        ("depends_on", {
            let mut waits = infrastructure(config, true, true, false);
            waits.push(after(&rekuest.host, "service_started"));
            map(waits)
        }),
        ("stop_grace_period", s("2s")),
        // The internal API is not on the port agents reach: only Rekuest mounts this socket.
        (
            "environment",
            map(vec![(
                "TAKT_INTERNAL_BIND",
                s(&format!("unix:{TAKT_SOCKET_PATH}")),
            )]),
        ),
        (
            "volumes",
            list(vec![
                s(&format!(
                    "./configs/{}.yaml:/workspace/config.yaml:ro",
                    rekuest.host
                )),
                s(&format!("{TAKT_SOCKET_VOLUME}:{TAKT_SOCKET_DIR}")),
            ]),
        ),
        (
            "deploy",
            map(vec![(
                "restart_policy",
                map(vec![
                    ("condition", s("on-failure")),
                    ("delay", s("10s")),
                    ("max_attempts", Value::from(10)),
                    ("window", s("300s")),
                ]),
            )]),
        ),
    ])
}

/// Where LiveKit's config is mounted inside its container.
const LIVEKIT_CONFIG_PATH: &str = "/etc/livekit.yaml";

/// Whether the hub publishes nothing on this machine: a mesh-only hub, reached through its
/// tailnet node alone.
/// The gateway's mounts: its Caddyfile, and the certificate it serves HTTPS with when it has one.
fn gateway_volumes(config: &HubConfig) -> Value {
    let mut volumes = vec![s("./configs/Caddyfile:/etc/caddy/Caddyfile")];
    if config.served_certificate().is_some() {
        volumes.push(s(&format!(
            "./{}:{}:ro",
            crate::tls::FOLDER_DIR,
            crate::tls::CONTAINER_DIR
        )));
    }
    if obtains_certificates(config) {
        volumes.push(s(&format!("{CADDY_DATA_VOLUME}:/data")));
    }
    list(volumes)
}

/// The volume a gateway that obtains its certificates keeps them in, with its ACME account:
/// without it every recreate would ask the CA again, and Let's Encrypt limits how often.
pub const CADDY_DATA_VOLUME: &str = "caddy_data";

/// Whether the gateway obtains a certificate itself, over ACME.
pub fn obtains_certificates(config: &HubConfig) -> bool {
    config
        .public_site()
        .is_some_and(|site| matches!(site.tls, crate::config::hub::PublicTls::Acme { .. }))
}

/// Every name the gateway answers to on the stack's networks: its own, and the public names
/// it serves — so a container beside it (ionskale fetching Lok's OpenID configuration)
/// reaches them here, with the certificate they are served with, rather than through an
/// address the host may not route back to itself.
pub fn gateway_aliases(config: &HubConfig) -> Vec<String> {
    std::iter::once(config.gateway.host.clone())
        .chain(
            config
                .public_site()
                .into_iter()
                .flat_map(|site| site.names()),
        )
        .collect()
}

/// The gateway's networks: a plain list, unless it has public names to answer to there.
fn gateway_networks(config: &HubConfig) -> Value {
    let networks = [config.internal_network.as_str(), "default"];
    if config.public_site().is_none() {
        return list(networks.iter().map(|n| s(n)).collect());
    }
    // Its own name it has as the service it is; the public ones are aliases.
    let aliases: Vec<Value> = gateway_aliases(config)
        .iter()
        .skip(1)
        .map(|a| s(a))
        .collect();
    map(networks
        .iter()
        .map(|network| (*network, map(vec![("aliases", list(aliases.clone()))])))
        .collect())
}

/// The two ports LiveKit's media flows on, as whoever owns its network publishes them: none
/// on a mesh-only hub.
fn livekit_media_ports(config: &HubConfig, livekit: &LivekitBlock) -> Vec<Value> {
    if publishes_nothing(config) {
        return Vec::new();
    }
    vec![
        s(&format!("{0}:{0}", livekit.rtc_tcp_port)),
        s(&format!("{0}:{0}/udp", livekit.rtc_udp_port)),
    ]
}

fn publishes_nothing(config: &HubConfig) -> bool {
    config
        .mesh
        .as_ref()
        .is_some_and(|m| m.enabled && m.mesh_only)
}

/// `configs/livekit.yaml`: what the media server reads instead of `--dev`'s fixed key.
///
/// The key names are LiveKit's own (`config-sample.yaml`). `use_external_ip` is off on
/// purpose: it has LiveKit ask a STUN server for this machine's public address and
/// announce that, which is the one address the media ports are not reachable on. It
/// announces [`LivekitBlock::node_ip`] instead — or, without one, the container's own
/// address, which only this machine can reach.
///
/// `on_mesh`: LiveKit shares the mesh sidecar's network. Left to itself it offers no
/// candidate on a tailnet (CGNAT) address; told to take every address, it offers the
/// sidecar's tailnet one beside the others, which is the one media reaches over the mesh.
///
/// `webhook_url`: where LiveKit posts its room, participant and track changes — Lovekit,
/// inside the stack ([`lovekit_webhook_url`]). Each post is signed with the one key pair,
/// which Lovekit verifies with, so calls end and streams go live without anyone polling.
pub fn build_livekit_config(livekit: &LivekitBlock, on_mesh: bool, webhook_url: &str) -> Value {
    let mut rtc = vec![
        ("tcp_port", Value::from(livekit.rtc_tcp_port)),
        ("udp_port", Value::from(livekit.rtc_udp_port)),
        ("use_external_ip", Value::from(false)),
    ];
    if on_mesh {
        rtc.push(("ips", map(vec![("includes", list(vec![s("0.0.0.0/0")]))])));
    }
    if let Some(ip) = livekit.node_ip.as_deref().filter(|ip| !ip.is_empty()) {
        rtc.push(("node_ip", s(ip)));
    }
    map(vec![
        ("port", Value::from(LIVEKIT_INTERNAL_PORT)),
        ("rtc", map(rtc)),
        (
            "keys",
            map(vec![(livekit.api_key.as_str(), s(&livekit.api_secret))]),
        ),
        (
            "webhook",
            map(vec![
                ("api_key", s(&livekit.api_key)),
                ("urls", list(vec![s(webhook_url)])),
            ]),
        ),
    ])
}

/// Where Lovekit takes LiveKit's webhooks: its own route, behind its script name, on its
/// port inside the stack — LiveKit reaches it by name, mesh sidecar's network or not.
pub fn lovekit_webhook_url(lovekit: &ServiceBlock) -> String {
    format!(
        "http://{0}:{1}/{0}/livekit/webhook",
        lovekit.host, lovekit.internal_port
    )
}

/// LiveKit: someone else's image, its config, and the two ports its media flows on.
///
/// Those are published as they are — LiveKit announces the port it listens on, so the two
/// sides of the mapping must match — and by this container rather than the gateway: the
/// media never passes through it. A mesh-only hub publishes nothing, here as elsewhere.
///
/// On a hub with a mesh LiveKit moves into the sidecar's network, as the gateway does: the
/// tailnet interface is then its own, which is what lets media reach it over the mesh. Its
/// ports are the sidecar's to publish there ([`livekit_media_ports`]).
fn livekit_service(config: &HubConfig, livekit: &LivekitBlock) -> Value {
    let mut service = vec![
        ("image", s(&livekit.image)),
        ("command", list(vec![s("--config"), s(LIVEKIT_CONFIG_PATH)])),
    ];
    if let Some(mesh) = config.mesh.as_ref().filter(|mesh| mesh.enabled) {
        service.extend([
            ("network_mode", s(&format!("service:{}", mesh.host))),
            // Healthy, not just started: LiveKit reads its interfaces once, when it starts,
            // and the tailnet one is there only once the sidecar has joined. `restart`, for
            // the gateway's reason: a recreated sidecar takes the network with it.
            (
                "depends_on",
                map(vec![(
                    mesh.host.as_str(),
                    map(vec![
                        ("condition", s("service_healthy")),
                        ("restart", Value::from(true)),
                    ]),
                )]),
            ),
        ]);
    } else {
        service.push(("ports", list(livekit_media_ports(config, livekit))));
    }
    service.extend([
        ("stop_grace_period", s("2s")),
        (
            "volumes",
            list(vec![s(&format!(
                "./configs/{}.yaml:{LIVEKIT_CONFIG_PATH}:ro",
                livekit.host
            ))]),
        ),
        (
            "deploy",
            map(vec![(
                "restart_policy",
                map(vec![
                    ("condition", s("on-failure")),
                    ("delay", s("10s")),
                    ("max_attempts", Value::from(10)),
                    ("window", s("300s")),
                ]),
            )]),
        ),
    ]);
    map(service)
}

/// The bucket + user manifest the init container (`rustfs_init`) reads. `None` when nothing declares a bucket.
pub fn build_minio_init(config: &HubConfig, enabled: &[ServiceId]) -> Option<Value> {
    let buckets: Vec<String> = provisioned(config, enabled)
        .iter()
        .flat_map(|id| buckets_of(config.service(*id)))
        .chain(
            config
                .running_lok()
                .map(|lok| lok.media_bucket.bucket_name.clone()),
        )
        .collect();

    if buckets.is_empty() {
        return None;
    }

    Some(map(vec![
        (
            "buckets",
            list(
                buckets
                    .iter()
                    .map(|name| map(vec![("name", s(name))]))
                    .collect(),
            ),
        ),
        (
            "users",
            list(vec![map(vec![
                ("access_key", s(&config.minio.access_key)),
                ("name", s("Default User")),
                ("policies", list(vec![s("readwrite")])),
                ("secret_key", s(&config.minio.secret_key)),
            ])]),
        ),
    ]))
}

pub fn build_compose(
    config: &HubConfig,
    enabled: &[ServiceId],
    said: &crate::contract::Said,
) -> Value {
    let mut services = Value::Mapping(Mapping::new());

    // --- infrastructure -------------------------------------------------------
    let provisioned = provisioned(config, enabled);
    let lok = config.running_lok();
    // Every database of every service, as the hub calls it. Each is a plain identifier
    // (`config::hub::database_name`), which the image's init script relies on: it writes
    // these into SQL as they stand.
    let databases: Vec<String> = provisioned
        .iter()
        .flat_map(|id| config.service(*id).database_names_on(DB_COMPOSE_SERVICE))
        .chain(lok.map(|lok| lok.db.clone()))
        .chain(
            config
                .running_coord()
                .and_then(|coord| coord.mesh.as_ref())
                .map(|mesh| mesh.db.clone()),
        )
        .collect();

    if !databases.is_empty() {
        insert(
            &mut services,
            DB_COMPOSE_SERVICE,
            map(vec![
                ("image", s(&config.db.image)),
                (
                    "environment",
                    map(vec![
                        ("POSTGRES_MULTIPLE_DATABASES", s(&databases.join(","))),
                        ("POSTGRES_PASSWORD", s(&config.db.postgres_password)),
                        ("POSTGRES_USER", s(&config.db.postgres_user)),
                    ]),
                ),
                ("healthcheck", database_healthcheck(config)),
                (
                    "volumes",
                    list(vec![s(&format!(
                        "{}:/var/lib/postgresql/data",
                        // JavaScript's `||` falls through on the empty string, so a blank
                        // mount means "use the named volume", not "mount nothing".
                        non_empty(config.db.mount.as_deref()).unwrap_or(&config.db.volume_name)
                    ))]),
                ),
            ]),
        );
    }

    // The graph server, only while a running service keeps a database on it.
    let graph_databases: Vec<String> = provisioned
        .iter()
        .flat_map(|id| {
            config
                .service(*id)
                .database_names_on(GRAPH_DB_COMPOSE_SERVICE)
        })
        .collect();
    if let Some(graph) = config
        .running_graph_db()
        .filter(|_| !graph_databases.is_empty())
    {
        insert(
            &mut services,
            GRAPH_DB_COMPOSE_SERVICE,
            map(vec![
                ("image", s(&graph.image)),
                (
                    "environment",
                    map(vec![
                        ("POSTGRES_MULTIPLE_DATABASES", s(&graph_databases.join(","))),
                        ("POSTGRES_PASSWORD", s(&graph.postgres_password)),
                        ("POSTGRES_USER", s(&graph.postgres_user)),
                    ]),
                ),
                ("healthcheck", healthcheck_of(graph)),
                (
                    "volumes",
                    list(vec![s(&format!(
                        "{}:/var/lib/postgresql/data",
                        non_empty(graph.mount.as_deref()).unwrap_or(&graph.volume_name)
                    ))]),
                ),
            ]),
        );
    }

    if !enabled.is_empty() || lok.is_some() {
        insert(
            &mut services,
            &config.local_redis.host,
            map(vec![("image", s(&config.local_redis.image))]),
        );
    }

    let has_buckets = lok.is_some()
        || provisioned
            .iter()
            .any(|id| !buckets_of(config.service(*id)).is_empty());

    if has_buckets {
        insert(
            &mut services,
            &config.minio.host,
            map(vec![
                ("image", s(&config.minio.image)),
                // RustFS reads everything from the environment; there is no `server /data`
                // command as MinIO had. The root credentials are the admin account the
                // init container provisions the services' own user with.
                (
                    "environment",
                    map(vec![
                        ("RUSTFS_ACCESS_KEY", s(&config.minio.root_user)),
                        ("RUSTFS_SECRET_KEY", s(&config.minio.root_password)),
                        ("RUSTFS_VOLUMES", s("/data")),
                        (
                            "RUSTFS_ADDRESS",
                            s(&format!(":{}", config.minio.internal_port)),
                        ),
                    ]),
                ),
                // The image runs as uid 10001 and leaves `/data` as it finds it. A bind
                // mount the engine created is root's, and a restore copies the buckets
                // back as root, so as 10001 the server dies on `Permission denied` before
                // it listens. MinIO ran as root; so does this.
                ("user", s("0:0")),
                ("stop_grace_period", s("2s")),
                (
                    "volumes",
                    list(vec![s(&format!(
                        "{}:/data",
                        non_empty(config.minio.mount.as_deref())
                            .unwrap_or(&config.minio.volume_name)
                    ))]),
                ),
            ]),
        );

        insert(
            &mut services,
            &config.minio.init_container_host,
            map(vec![
                ("image", s(&config.minio.init_container_image)),
                (
                    "volumes",
                    list(vec![s(&format!(
                        "./configs/{}.yaml:/workspace/config.yaml",
                        config.minio.init_container_host
                    ))]),
                ),
                ("stop_grace_period", s("2s")),
                (
                    "environment",
                    map(vec![
                        ("RUSTFS_ACCESS_KEY", s(&config.minio.root_user)),
                        ("RUSTFS_SECRET_KEY", s(&config.minio.root_password)),
                        (
                            "RUSTFS_HOST",
                            s(&format!(
                                "http://{}:{}",
                                config.minio.host, config.minio.internal_port
                            )),
                        ),
                    ]),
                ),
                (
                    "depends_on",
                    map(vec![(
                        config.minio.host.as_str(),
                        map(vec![("condition", s("service_started"))]),
                    )]),
                ),
            ]),
        );
    }

    // --- the coordination server, on a hub that runs its own -------------------
    if let Some(lok) = lok {
        insert(
            &mut services,
            &lok.host,
            crate::generate::lok::lok_compose_service(config, lok, said),
        );
    }

    // --- the mesh a self-contained hub runs itself ------------------------------
    if let Some(mesh) = config.running_local_mesh() {
        insert(
            &mut services,
            &mesh.host,
            crate::generate::local_mesh::ionskale_service(mesh),
        );
    }

    // --- what a coordination server runs beside Lok ---------------------------
    if let (Some(coord), Some(lok)) = (config.running_coord(), lok) {
        use crate::generate::coord;
        insert(
            &mut services,
            &coord.kontrol.host,
            coord::kontrol_service(coord),
        );
        if let Some(mesh) = &coord.mesh {
            insert(
                &mut services,
                &mesh.host,
                coord::ionskale_service(config, coord, mesh),
            );
            // Only what Lok's image names is run in it.
            if let Some(job) = said
                .get(&lok.host)
                .and_then(|said| said.jobs.get(coord::RECONCILE_JOB))
            {
                insert(
                    &mut services,
                    coord::RECONCILER_HOST,
                    coord::reconciler_service(config, lok, &job.command),
                );
            }
        }
    }

    // --- the services themselves ---------------------------------------------
    for id in enabled {
        let service = config.service(*id);
        insert(
            &mut services,
            &service.host,
            compose_service(config, service, said),
        );
    }
    if enabled.contains(&ServiceId::Rekuest) {
        if let (Some(takt), Some(image)) = (config.takt_host(), config.takt_image()) {
            insert(&mut services, &takt, takt_service(config, &image));
        }
    }

    // --- the model provider, when this hub runs its own -----------------------
    //
    // Upstream's generator has no such service: `ollama_config: {kind: local}` names a
    // provider and stops there. This is the one place the generated stack deliberately
    // goes beyond what the Python CLI produces, and it only does so when somebody asked
    // for it — a hub that did not is byte-identical to upstream's output.
    if let Some(ollama) = config.running_ollama() {
        insert(
            &mut services,
            &ollama.host,
            map(vec![
                ("image", s(&ollama.image)),
                // Models are pulled at runtime and are gigabytes each, so the volume is
                // the point of the service — without it every restart re-downloads them.
                (
                    "volumes",
                    list(vec![s(&format!("{}:/root/.ollama", ollama.volume_name))]),
                ),
            ]),
        );
    }

    // --- the collector, when this hub runs its own ----------------------------
    //
    // Beyond upstream too, and only when the operator asked for it. Its page is published
    // on the loopback address alone: it shows every operation of the hub to whoever opens
    // it, so reaching it from elsewhere is a tunnel the operator opens knowingly.
    if let Some(telemetry) = config.running_telemetry() {
        let mut service = vec![("image", s(&telemetry.image))];
        if let Some(port) = telemetry.exposed_ui_port {
            service.push((
                "ports",
                list(vec![s(&format!("127.0.0.1:{port}:{}", telemetry.ui_port))]),
            ));
        }
        service.push(("restart", s("unless-stopped")));
        insert(&mut services, &telemetry.host, map(service));
    }

    // --- Lovekit's media server, while Lovekit runs ---------------------------
    //
    // Beyond upstream, like the model provider above: its generator has no LiveKit, and
    // a hub without Lovekit is byte-identical to what it writes.
    let livekit = config
        .running_livekit()
        .filter(|_| enabled.contains(&ServiceId::Lovekit));
    if let Some(livekit) = livekit {
        insert(
            &mut services,
            &livekit.host,
            livekit_service(config, livekit),
        );
    }

    // --- gateway, and the mesh sidecar when there is one ----------------------
    let mut ports: Vec<Value> = Vec::new();
    if let Some(port) = config.gateway.exposed_http_port {
        ports.push(s(&format!("{port}:80")));
    }
    if let Some(port) = config.gateway.exposed_https_port {
        ports.push(s(&format!("{port}:443")));
    }
    // LiveKit's signalling is the gateway's to serve, on a port of its own — the same
    // inside and out, since that is the port every alias of it names.
    if let Some(livekit) = livekit.filter(|_| !publishes_nothing(config)) {
        ports.push(s(&format!("{0}:{0}", livekit.signal_port)));
        // And over TLS, where the gateway has a certificate.
        if config.served_certificate().is_some() {
            ports.push(s(&format!("{0}:{0}", livekit.signal_tls_port)));
        }
    }

    let mesh = config.mesh.as_ref().filter(|m| m.enabled);
    // LiveKit shares the sidecar's network on a hub with a mesh: its media ports are
    // published there, beside the gateway's.
    if let Some(livekit) = livekit.filter(|_| mesh.is_some()) {
        ports.extend(livekit_media_ports(config, livekit));
    }
    let reporter = config.reporter.as_ref().filter(|r| r.enabled);
    // The sidecar's LocalAPI socket, shared so the reporter can say what the tailnet
    // calls this node. Only when there is a reporter to read it.
    let share_socket = mesh.is_some() && reporter.is_some();

    if let Some(mesh) = mesh {
        // The sidecar holds the network namespace and the gateway moves into it, which is
        // what puts the hub on the tailnet under its own name rather than behind whatever
        // address the host happens to have. The published ports move with it: docker binds
        // them on the namespace's owner, and `network_mode: service:` forbids declaring
        // `ports` or `networks` on the member.
        let mut environment: Vec<(&str, Value)> = mesh
            .sidecar_environment()
            .into_iter()
            .map(|(key, value)| (key, s(&value)))
            .collect();
        if share_socket {
            environment.push(("TS_SOCKET", s(TAILSCALE_SOCKET)));
        }
        if config.running_local_mesh().is_some() {
            environment.extend(
                crate::generate::local_mesh::sidecar_environment()
                    .into_iter()
                    .map(|(key, value)| (key, s(&value))),
            );
        }
        let mut sidecar_volumes = vec![
            s(&format!("{}:{}", mesh.volume_name, MESH_STATE_DIR)),
            s("/dev/net/tun:/dev/net/tun"),
        ];
        if share_socket {
            sidecar_volumes.push(s(&format!(
                "{TAILSCALE_SOCKET_VOLUME}:{TAILSCALE_SOCKET_DIR}"
            )));
        }
        if config.running_local_mesh().is_some() {
            sidecar_volumes.extend(
                crate::generate::local_mesh::sidecar_volumes()
                    .iter()
                    .map(|volume| s(volume)),
            );
        }

        // A member of the sidecar's namespace has no name of its own on the network, so
        // the sidecar answers to the gateway's too: plugin apps and services beside the
        // stack reach Caddy as `gateway` whether or not the hub is on a mesh.
        let gateway_alias = || {
            map(vec![(
                "aliases",
                list(gateway_aliases(config).iter().map(|a| s(a)).collect()),
            )])
        };
        let networks = map(vec![
            (config.internal_network.as_str(), gateway_alias()),
            ("default", gateway_alias()),
        ]);

        let mut sidecar = vec![
            ("image", s(&mesh.image)),
            ("hostname", s(&mesh.hostname)),
            ("environment", map(environment)),
            // The key, kept out of this file. See `MESH_ENV_FILE`.
            ("env_file", list(vec![s(MESH_ENV_FILE)])),
        ];
        // A mesh-only hub publishes nothing, and an empty `ports:` is noise.
        if !ports.is_empty() {
            sidecar.push(("ports", list(ports.clone())));
        }
        // On the tailnet once it has an address there: what LiveKit waits for.
        if livekit.is_some() {
            sidecar.push((
                "healthcheck",
                map(vec![
                    (
                        "test",
                        list(vec![s("CMD"), s("tailscale"), s("ip"), s("-4")]),
                    ),
                    ("interval", s("2s")),
                    ("timeout", s("5s")),
                    ("retries", Value::from(60)),
                ]),
            ));
        }
        sidecar.extend([
            ("networks", networks),
            ("volumes", list(sidecar_volumes)),
            ("cap_add", list(vec![s("net_admin"), s("sys_module")])),
            // Not `unless-stopped`: the sidecar should recover from its own crashes, but
            // never come back on its own after the daemon or the host restarts — the app
            // is what decides whether a stack is running.
            ("restart", s("on-failure")),
        ]);

        insert(&mut services, &mesh.host, map(sidecar));

        insert(
            &mut services,
            &config.gateway.host,
            map(vec![
                ("image", s(&config.gateway.image)),
                ("network_mode", s(&format!("service:{}", mesh.host))),
                // `restart`: the gateway lives in the sidecar's network namespace, and a
                // sidecar that is recreated or restarts takes that namespace with it —
                // leaving Caddy running in a dead one, reachable by nothing, until it too
                // is restarted.
                (
                    "depends_on",
                    map(vec![(
                        mesh.host.as_str(),
                        map(vec![
                            ("condition", s("service_started")),
                            ("restart", Value::from(true)),
                        ]),
                    )]),
                ),
                ("volumes", gateway_volumes(config)),
            ]),
        );
    } else {
        insert(
            &mut services,
            &config.gateway.host,
            map(vec![
                ("image", s(&config.gateway.image)),
                ("ports", list(ports)),
                ("networks", gateway_networks(config)),
                ("volumes", gateway_volumes(config)),
            ]),
        );
    }

    // --- the health reporter ---------------------------------------------------
    // Tells the coordination server the hub is alive, as the hub — see `hubhealth`. It
    // reaches the gateway by name on the default network, and reads the grant and the
    // profile it needs from the folder, read-only.
    if let Some(reporter) = reporter {
        let mut mounts = vec![
            s(&format!(
                "./{CREDENTIALS_FILENAME}:/seed/{CREDENTIALS_FILENAME}:ro"
            )),
            s(&format!("./{PROFILE_FILENAME}:/seed/{PROFILE_FILENAME}:ro")),
            s(&format!("{}:/state", reporter.volume_name)),
        ];
        if share_socket {
            mounts.push(s(&format!(
                "{TAILSCALE_SOCKET_VOLUME}:{TAILSCALE_SOCKET_DIR}:ro"
            )));
        }
        insert(
            &mut services,
            &reporter.host,
            map(vec![
                ("image", s(&reporter.image)),
                ("command", list(vec![s("hub-report")])),
                ("volumes", list(mounts)),
                ("depends_on", list(vec![s(&config.gateway.host)])),
                // Same reasoning as the sidecar: recover from a crash, but never start on
                // its own behind the app's back.
                ("restart", s("on-failure")),
            ]),
        );
    }

    // --- the scheduler -----------------------------------------------------------
    // Wakes the jobs the hub runs by itself (`schedule serve`), each run as `compose run`
    // through the host's engine. The folder is mounted at its own path: the compose file's
    // bind mounts are resolved against the folder compose runs in and then mounted by the
    // host's engine, so any other path would mount nothing. As the operator's user, so the
    // lock and record files it writes stay theirs; with the socket's group, to reach it.
    if let Some(scheduler) = config.running_scheduler_container() {
        if let Some(path) = scheduler.path.as_deref() {
            let mut fields = vec![
                ("image", s(&scheduler.image)),
                (
                    "command",
                    list(vec![s("schedule"), s("serve"), s("--in"), s(path)]),
                ),
                ("working_dir", s(path)),
                (
                    "volumes",
                    list(vec![
                        s(&format!("{path}:{path}")),
                        s(&format!("{0}:{0}", scheduler.socket)),
                        // The hub's local time: schedules are written in it.
                        s("/etc/localtime:/etc/localtime:ro"),
                    ]),
                ),
                // A job's container may outlive a restart of this one; it is the job's
                // lock, not this process, that keeps two runs apart.
                ("restart", s("unless-stopped")),
            ];
            if let Some(user) = &scheduler.user {
                fields.push(("user", s(user)));
                // No home for the user in the image; the Docker CLI wants one.
                fields.push(("environment", map(vec![("HOME", s("/tmp"))])));
            }
            if let Some(group) = scheduler.socket_group {
                fields.push(("group_add", list(vec![s(&group.to_string())])));
            }
            insert(&mut services, &scheduler.host, map(fields));
        }
    }

    // --- the plugin engine ------------------------------------------------------
    // Runs the apps the organization installs, beside the hub: it is handed the engine's
    // socket and starts each app on the hub's network, where the app reaches the hub as
    // the gateway, as the engine itself does.
    if let Some(engine) = config.running_plugin_engine() {
        insert(
            &mut services,
            &engine.host,
            plugin_engine_service(config, engine),
        );
    }

    // --- volumes and networks -------------------------------------------------
    // Only the mounts that are *not* bind mounts need a named volume declared.
    let mut volumes = Value::Mapping(Mapping::new());
    if non_empty(config.db.mount.as_deref()).is_none() {
        insert(&mut volumes, &config.db.volume_name, empty_map());
    }
    // A cluster moved off stays declared: the way back, and gone with the hub's volumes.
    for retired in config.db.retired.iter().filter(|r| !r.contains('/')) {
        insert(&mut volumes, retired, empty_map());
    }
    // Declared while the profile holds one, running or not: it may still hold rows.
    if let Some(graph) = &config.graph_db {
        if non_empty(graph.mount.as_deref()).is_none() {
            insert(&mut volumes, &graph.volume_name, empty_map());
        }
    }
    if non_empty(config.minio.mount.as_deref()).is_none() {
        insert(&mut volumes, &config.minio.volume_name, empty_map());
    }
    if let Some(mesh) = mesh {
        // The node identity has to survive `docker compose down`, or every restart rejoins
        // the tailnet as a new machine — and the pre-auth key is single-use.
        insert(&mut volumes, &mesh.volume_name, empty_map());
    }
    if config.running_local_mesh().is_some() {
        insert(
            &mut volumes,
            crate::config::local_mesh::DATA_VOLUME,
            empty_map(),
        );
        insert(
            &mut volumes,
            crate::config::local_mesh::KEYS_VOLUME,
            empty_map(),
        );
    }
    if let Some(ollama) = config.running_ollama() {
        insert(&mut volumes, &ollama.volume_name, empty_map());
    }
    if let Some(reporter) = reporter {
        insert(&mut volumes, &reporter.volume_name, empty_map());
    }
    if let Some(engine) = config.running_plugin_engine() {
        insert(&mut volumes, &engine.volume_name, empty_map());
    }
    if share_socket {
        insert(&mut volumes, TAILSCALE_SOCKET_VOLUME, empty_map());
    }
    if enabled.contains(&ServiceId::Rekuest) && config.takt_image().is_some() {
        insert(&mut volumes, TAKT_SOCKET_VOLUME, empty_map());
    }
    if obtains_certificates(config) {
        insert(&mut volumes, CADDY_DATA_VOLUME, empty_map());
    }

    // A coordination server is a server: everything it runs comes back on its own.
    if config.running_coord().is_some() {
        crate::generate::coord::keep_running(
            &mut services,
            &[config.minio.init_container_host.as_str()],
        );
    }

    map(vec![
        ("services", services),
        (
            "networks",
            map(vec![(
                config.internal_network.as_str(),
                map(vec![
                    ("driver", s("bridge")),
                    ("name", s(&config.internal_network)),
                ]),
            )]),
        ),
        ("volumes", volumes),
    ])
}

/// `secrets/plugin_engine.env`: the engine's mandate key, kept out of the compose file.
pub const PLUGIN_ENGINE_ENV_FILE: &str = "secrets/plugin_engine.env";

/// Where the engine's session lives inside its container: arkitekt keeps it under the
/// user's state directory, which `XDG_STATE_HOME` moves onto the volume.
const PLUGIN_ENGINE_STATE_DIR: &str = "/state";

/// Where the engine logs in, and where it tells the apps it starts to: its own
/// coordination server on a self-contained hub, reached through the gateway on the hub's
/// network, and the coordination server the hub was accepted by everywhere else.
pub fn plugin_engine_fakts_url(config: &HubConfig) -> String {
    if config.running_lok().is_some() {
        let scheme = if config.gateway.ssl { "https" } else { "http" };
        format!("{scheme}://{}", config.gateway.host)
    } else {
        config.coord_server.trim().trim_end_matches('/').to_string()
    }
}

/// The plugin engine's compose service. See [`PluginEngineBlock`].
fn plugin_engine_service(config: &HubConfig, engine: &PluginEngineBlock) -> Value {
    let fakts_url = plugin_engine_fakts_url(config);
    let mut environment = vec![
        ("FAKTS_URL", s(&fakts_url)),
        // What the apps it starts are pointed at: where it logged in itself.
        ("ARKITEKT_GATEWAY", s(&fakts_url)),
        ("ARKITEKT_NETWORK", s(&config.internal_network)),
        ("KABINET_DEPLOYER_ID", s(&engine.deployer_id)),
        ("ARKITEKT_HEADLESS", s("1")),
        (
            "DOCKER_HOST",
            s(&format!("unix://{}", engine.container_socket)),
        ),
        ("XDG_STATE_HOME", s(PLUGIN_ENGINE_STATE_DIR)),
    ];
    // The device its token is pinned to: the hub's.
    if let Some(device_id) = &config.device_id {
        environment.push(("ARKITEKT_DEVICE_ID", s(device_id)));
    }
    // Inside the stack the gateway answers plain HTTP, on a network only the stack's
    // containers are on; fakts sends a credential there only when told it may.
    if fakts_url.starts_with("http://") {
        environment.push(("FAKTS_ALLOW_INSECURE_TRANSPORT", s("1")));
    }

    let mut depends_on = vec![s(&config.gateway.host)];
    if let Some(lok) = config.running_lok() {
        depends_on.push(s(&lok.host));
    }
    for id in [ServiceId::Kabinet, ServiceId::Rekuest] {
        depends_on.push(s(&config.service(id).host));
    }

    map(vec![
        ("image", s(&engine.image)),
        ("command", list(vec![s("arkitekt"), s("run"), s("prod")])),
        ("environment", map(environment)),
        (
            "env_file",
            list(vec![s(&format!("./{PLUGIN_ENGINE_ENV_FILE}"))]),
        ),
        (
            "volumes",
            list(vec![
                s(&format!(
                    "{}:{}",
                    engine
                        .host_socket
                        .as_deref()
                        .unwrap_or(&engine.container_socket),
                    engine.container_socket
                )),
                s(&format!("{}:{PLUGIN_ENGINE_STATE_DIR}", engine.volume_name)),
            ]),
        ),
        ("networks", list(vec![s(&config.internal_network)])),
        ("depends_on", list(depends_on)),
        // Like the reporter: recover from a crash, never start behind the app's back.
        ("restart", s("on-failure")),
    ])
}

/// JavaScript's `a || b`: an empty string falls through, not just null.
fn non_empty(value: Option<&str>) -> Option<&str> {
    value.filter(|v| !v.is_empty())
}
