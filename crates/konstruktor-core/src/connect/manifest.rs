use serde::{Deserialize, Serialize};

use crate::config::hub::HubConfig;
use crate::hosts::HostCategory;

/// The hub manifest, as `deployments/next/mounts/lok` expects it.
///
/// Two shape gotchas worth knowing: a `ServiceManifest` carries no `name`, and
/// `HubManifest.identifier` must be unique inside the organization that accepts it.

/// A scope or a role, as the coordination server is told of it. The flags say which of them
/// stands for all of the service (and which role every member holds); unset, they are not sent.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub key: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_all_scope: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_admin_role: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_default_role: bool,
}

/// The scopes a service's image declared for it, as the manifest lists them.
fn declared_scopes(scopes: &[crate::contract::Scope]) -> Vec<ManifestEntry> {
    scopes
        .iter()
        .map(|scope| ManifestEntry {
            key: scope.key.clone(),
            description: scope.description.clone(),
            is_all_scope: scope.is_all_scope,
            ..ManifestEntry::default()
        })
        .collect()
}

/// The roles a service's image declared for it, as the manifest lists them.
fn declared_roles(roles: &[crate::contract::Role]) -> Vec<ManifestEntry> {
    roles
        .iter()
        .map(|role| ManifestEntry {
            key: role.key.clone(),
            description: role.description.clone(),
            is_admin_role: role.is_admin_role,
            is_default_role: role.is_default_role,
            ..ManifestEntry::default()
        })
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublicSource {
    pub kind: String,
    pub url: String,
}

/// How widely an advertised address is expected to work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AliasScope {
    Local,
    Network,
    Public,
    Ionscale,
}

/// `StagingAlias.scope` defaults to `local` server-side, which is too narrow for anything
/// this machine advertises: a LAN address claiming to be local would never be tried from
/// another machine.
///
/// This is the one place where the ten categories `hosts` distinguishes collapse onto the
/// four values the coordination server accepts. Keep it total, and keep it here: a
/// category that collapses earlier — a tailnet address indistinguishable from a public
/// one, which is what used to happen — is how the wrong scope reaches the wire.
pub fn alias_scope(host: &str, kind: HostCategory) -> AliasScope {
    // The literals first, whatever the category says: a hand-written `localhost` is local
    // even if nobody classified it.
    if matches!(host, "localhost" | "127.0.0.1" | "::1") {
        return AliasScope::Local;
    }
    // A tailnet name under a self-hosted ionscale does not end in `.ts.net`, so the
    // category is the reliable signal and this is only a backstop.
    if host.ends_with(".ts.net") {
        return AliasScope::Ionscale;
    }

    match kind {
        HostCategory::Loopback => AliasScope::Local,
        HostCategory::Mesh => AliasScope::Ionscale,
        // Not this hub's tailnet, so `ionscale` would be a lie — the coordination
        // server's peers are not on it. Only the machines sharing that tailnet can use
        // this, which is closer to a network address than anything else on offer.
        HostCategory::OtherMesh => AliasScope::Network,
        HostCategory::Public | HostCategory::VerifiedFqdn => AliasScope::Public,
        HostCategory::Private
        | HostCategory::MdnsName
        | HostCategory::BareHostname
        | HostCategory::Fqdn => AliasScope::Network,
        // Neither should ever be advertised. If one is, a scope nobody outside this
        // machine will try is the safe floor.
        HostCategory::Virtual | HostCategory::LinkLocal => AliasScope::Local,
    }
}

/// Where an advertised address works — one word for what [`AliasScope`] and `kind` split
/// between them, and what the coordination server hands apps as `reach`:
/// `loopback` this machine, `internal` only inside the hub's own network, `lan` the local
/// network, `mesh` the organization's mesh, `public` the internet.
///
/// Sent beside `kind` and `scope`, which a coordination server that predates it reads
/// instead (and which refuses a `kind` it does not know, so those stay what they were).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AliasReach {
    Loopback,
    Internal,
    Lan,
    Mesh,
    Public,
}

/// The reach of an address advertised at `scope`: what [`alias_scope`] decided, in the
/// coordination server's newer words. `local` only ever means loopback here — the in-network
/// alias says [`AliasReach::Internal`] itself, see [`internal_alias`] — and an address that is
/// local without being loopback (never advertised, see `alias_scope`) is at most the LAN's.
pub fn alias_reach(host: &str, scope: AliasScope) -> AliasReach {
    match scope {
        AliasScope::Local if is_loopback(host) => AliasReach::Loopback,
        AliasScope::Local | AliasScope::Network => AliasReach::Lan,
        AliasScope::Public => AliasReach::Public,
        AliasScope::Ionscale => AliasReach::Mesh,
    }
}

fn is_loopback(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StagingAlias {
    pub id: String,
    pub name: String,
    /// Empty only on a [`mesh_alias`], and then left out of the JSON: the coordination
    /// server fills it in from the tailnet node.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host: String,
    pub port: u16,
    pub path: Option<String>,
    pub ssl: bool,
    pub challenge: Option<String>,
    pub kind: String,
    pub scope: AliasScope,
    /// Where it works; see [`AliasReach`]. Left out of the JSON when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reach: Option<AliasReach>,
    /// Only true for addresses the coordination server could health check itself.
    pub public: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceManifest {
    pub identifier: String,
    pub version: String,
    pub description: Option<String>,
    pub logo: Option<String>,
    pub roles: Vec<ManifestEntry>,
    pub scopes: Vec<ManifestEntry>,
    pub node_id: Option<String>,
    pub instance_id: String,
    pub public_sources: Vec<PublicSource>,
    /// The instance's raw Ed25519 public key, base64. The coordination server stores it and
    /// publishes it in the hub's trust bundle; the private half never leaves the instance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub challenge_key: Option<String>,
    /// What users set in Lok for it; Lok resolves them when the instance asks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub settings: Vec<crate::contract::Setting>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceRequest {
    pub identifier: String,
    /// The service's name in the hub (`mikro`): the audience tokens for it carry, beside the
    /// hub's `uid`. The hub names its services; the coordination server records the names.
    pub name: String,
    pub description: Option<String>,
    pub manifest: ServiceManifest,
    pub aliases: Vec<StagingAlias>,
}

/// What a client the hub runs itself is allowed to be: Lok's `Manifest`, as far as the
/// token it is approved with is pinned to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientManifest {
    pub identifier: String,
    /// The coordination server pins the token to no version, so the hub's next release of
    /// the app logs in on it too.
    pub version: String,
    pub scopes: Vec<String>,
    pub requirements: Vec<ClientRequirement>,
    /// The device the client runs on, which the token is pinned to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientRequirement {
    pub key: String,
    pub service: String,
}

/// A client the hub runs beside its services and asks to be approved with it — the
/// plugin engine. Approving the hub gives it a mandate key: the one proposed here, which
/// Konstruktor has already written into the client's environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientRequest {
    pub identifier: String,
    pub description: Option<String>,
    pub manifest: ClientManifest,
    pub mandate_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HubManifest {
    /// The hub's identity: the uuid it generated for itself ([`HubConfig::uid`]).
    pub uid: String,
    pub identifier: String,
    pub description: Option<String>,
    pub logo: Option<String>,
    pub instances: Vec<InstanceRequest>,
    pub clients: Vec<ClientRequest>,
    /// Ask the coordination server to mint a tailnet pre-auth key for this hub while it
    /// accepts it. Whoever approves decides whether to grant one, so the envelope can come
    /// back without a key even when this is set.
    pub request_auth_key: bool,
    /// The certificate the gateway serves, when it serves HTTPS ([`crate::tls`]). The
    /// coordination server hands it to the hub's apps, which trust exactly it for the hub's
    /// aliases. Left out, the hub is a plain-HTTP hub.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_certificate: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HubStartRequest {
    pub hub: HubManifest,
    pub expiration_time_seconds: u64,
}

/// The gateway port clients should reach these services on.
pub fn advertised_port(config: &HubConfig) -> u16 {
    if config.gateway.ssl {
        config.gateway.exposed_https_port.unwrap_or(443)
    } else {
        config.gateway.exposed_http_port.unwrap_or(80)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdvertisedHost {
    pub host: String,
    pub kind: HostCategory,
}

/// Turns the chosen hosts into the aliases one service instance advertises.
///
/// `reachable` is the subset an external prober actually reached. It is the only thing
/// that may set `public`, because that flag invites the coordination server to health
/// check the alias itself — and a hub on a LAN address it cannot reach would then look
/// permanently unhealthy.
pub fn build_aliases(
    hosts: &[AdvertisedHost],
    port: u16,
    ssl: bool,
    path: &str,
    reachable: &[String],
) -> Vec<StagingAlias> {
    hosts
        .iter()
        .map(|h| StagingAlias {
            id: h.host.clone(),
            name: h.host.clone(),
            host: h.host.clone(),
            port,
            path: Some(path.to_string()),
            ssl,
            challenge: Some(crate::health::HEALTH_PATH.to_string()),
            kind: "absolute".to_string(),
            scope: alias_scope(&h.host, h.kind),
            reach: Some(alias_reach(&h.host, alias_scope(&h.host, h.kind))),
            // Nothing here is guaranteed to be reachable from the coordination server, so
            // it must not try to health check anything a probe has not confirmed.
            public: reachable.contains(&h.host),
        })
        .collect()
}

/// `StagingAlias.kind` for the placeholder the coordination server resolves.
pub const MESH_ALIAS_KIND: &str = "mesh";

/// The alias a hub on a mesh declares for its tailnet node, without knowing its address.
///
/// Nothing on this machine can name it: the tailnet interface lives in the sidecar's
/// network namespace, where no host scan reaches, and the name the node finally gets —
/// deduplicated by ionscale, under a MagicDNS domain only the server knows — is the
/// coordination server's to say. So the hub declares *that* it is on the mesh, with the
/// port and path the gateway serves there, and the server fills in the host from the
/// node that registered with the key it minted — so no host is sent at all.
///
/// The port is the gateway's own, not the host-published one — on the tailnet, Caddy is
/// reached inside the sidecar's namespace, where no port mapping applies.
pub fn mesh_alias(ssl: bool, path: &str) -> StagingAlias {
    StagingAlias {
        id: MESH_ALIAS_KIND.to_string(),
        name: MESH_ALIAS_KIND.to_string(),
        host: String::new(),
        port: if ssl { 443 } else { 80 },
        path: Some(path.to_string()),
        ssl,
        challenge: Some(crate::health::HEALTH_PATH.to_string()),
        kind: MESH_ALIAS_KIND.to_string(),
        scope: AliasScope::Ionscale,
        reach: Some(AliasReach::Mesh),
        // The coordination server can health check this itself once it has resolved it;
        // until then there is nothing to check.
        public: false,
    }
}

/// The gateway as the containers on the hub's own docker network reach it — plugin
/// apps an engine or Kabinet starts beside the stack. Same port reasoning as
/// [`mesh_alias`]: inside the network nothing is mapped. `local` is the scope that fits
/// best of the four: nothing outside this machine can use it.
pub fn internal_alias(host: &str, ssl: bool, path: &str) -> StagingAlias {
    StagingAlias {
        id: "internal".to_string(),
        name: "internal".to_string(),
        host: host.to_string(),
        port: if ssl { 443 } else { 80 },
        path: Some(path.to_string()),
        ssl,
        challenge: Some(crate::health::HEALTH_PATH.to_string()),
        kind: "absolute".to_string(),
        scope: AliasScope::Local,
        // Only inside the hub's own network. A coordination server that reads `reach` keeps
        // it as such; one that predates it sees the `absolute` kind it always did.
        reach: Some(AliasReach::Internal),
        public: false,
    }
}

#[derive(Debug, Clone, Default)]
pub struct HubManifestOptions {
    /// Unique within the organization that accepts the hub.
    pub identifier: String,
    pub description: Option<String>,
    /// Stable per-machine id, so a re-authorized hub is recognised as the same node.
    pub node_id: Option<String>,
    pub hosts: Vec<AdvertisedHost>,
    /// Of `hosts`, the ones an external probe reached. Empty unless somebody checked.
    pub reachable_hosts: Vec<String>,
    pub request_auth_key: bool,
    /// The hub is — or is about to be — on a mesh. Adds a [`mesh_alias`] to every
    /// instance.
    pub mesh_alias: bool,
    /// The gateway's name on the hub's docker network, for plugin apps running beside
    /// it. Adds an [`internal_alias`] to every instance. Set for a mesh-only hub, where
    /// it is the only non-tailnet address advertised.
    pub internal_host: Option<String>,
    pub expiration_seconds: Option<u64>,
    /// What the services' own images said of themselves, by compose service
    /// ([`crate::contract`]). An instance is registered as what its image says it is, with
    /// the scopes and roles it declares there — so a service that has not described itself
    /// is not in the manifest at all, and whoever builds one asks the images first
    /// ([`crate::contract::undescribed`] names the ones that did not answer).
    pub described: std::collections::BTreeMap<String, crate::contract::Description>,
}

/// The manifest identifier the object store is advertised under, as upstream names it.
pub const S3_MANIFEST: &str = "live.arkitekt.s3";

/// The manifest identifier Lovekit's media server is advertised under. It is LiveKit's
/// own, not one of ours: what an app requires beside `live.arkitekt.lovekit` to connect
/// the rooms Lovekit hands it tokens for.
pub const LIVEKIT_MANIFEST: &str = "io.livekit.livekit";

/// Where LiveKit's signalling is reached: the gateway's dedicated port for it, at the root —
/// see [`crate::config::hub::LivekitBlock`]. In TLS on its own port where the hub has a
/// certificate and the alias is an HTTPS one; in plain HTTP otherwise (the plain fallbacks,
/// the mesh, a hub without a certificate).
///
/// The port is the same on every alias. On this machine's networks it is published as it
/// is; on the tailnet and inside the stack's network nothing is mapped, and the gateway
/// listens on that very port. No challenge of its own is named: a client probes the
/// default path, which the gateway hands to LiveKit's root (`generate::caddy`).
fn livekit_alias(
    alias: StagingAlias,
    livekit: &crate::config::hub::LivekitBlock,
    tls: bool,
) -> StagingAlias {
    let secure = tls && alias.ssl;
    StagingAlias {
        port: if secure {
            livekit.signal_tls_port
        } else {
            livekit.signal_port
        },
        path: None,
        ssl: secure,
        challenge: None,
        ..alias
    }
}

/// The same address in plain HTTP, beside its HTTPS alias on a hub with a certificate: for the
/// apps that predate the certificate, which do not know to trust it and would find no address
/// they could use. An app that knows the certificate does not use these ([`crate::tls`]).
pub fn plain_fallback(alias: StagingAlias) -> StagingAlias {
    StagingAlias {
        id: format!("{}+http", alias.id),
        name: format!("{}+http", alias.name),
        ..alias
    }
}

/// The clients this hub runs itself and asks to be approved with it: the plugin engine,
/// when it wants one — before it runs, which it does once approved. Approving the hub then
/// approves the engine, with the token the engine's environment already holds.
pub fn client_requests(config: &HubConfig, device_id: Option<&str>) -> Vec<ClientRequest> {
    use crate::config::hub::PLUGIN_ENGINE_IDENTIFIER;
    config
        .wanted_plugin_engine()
        .map(|engine| ClientRequest {
            identifier: engine.host.clone(),
            description: Some(
                "Runs the apps this organization installs, as containers beside the hub"
                    .to_string(),
            ),
            manifest: ClientManifest {
                identifier: PLUGIN_ENGINE_IDENTIFIER.to_string(),
                version: engine.version(),
                scopes: engine.scopes(),
                requirements: engine.requirements(),
                device_id: device_id.map(str::to_string),
            },
            mandate_key: engine.mandate_key.clone(),
        })
        .into_iter()
        .collect()
}

pub fn build_hub_request(config: &HubConfig, options: &HubManifestOptions) -> HubStartRequest {
    let ssl = config.gateway.ssl;
    let port = advertised_port(config);
    // A hub with its certificate serves HTTPS: each address in TLS first, then in plain HTTP
    // for the apps that predate the certificate. The mesh stays plain — it is encrypted
    // itself, and the certificate cannot name the tailnet node, whose name is the
    // coordination server's to give.
    let certificate = config.served_certificate();
    let tls = certificate.is_some();
    let plain_port = config.gateway.exposed_http_port.unwrap_or(80);

    // Every address the hub is reached at, for one path on the gateway: the chosen hosts,
    // the tailnet node, and the gateway's in-network name.
    let aliases_at = |path: &str| {
        let mut aliases = build_aliases(&options.hosts, port, ssl, path, &options.reachable_hosts);
        if tls {
            aliases.extend(
                build_aliases(
                    &options.hosts,
                    plain_port,
                    false,
                    path,
                    &options.reachable_hosts,
                )
                .into_iter()
                .map(plain_fallback),
            );
        }
        if options.mesh_alias {
            aliases.push(mesh_alias(ssl && !tls, path));
        }
        if let Some(host) = options.internal_host.as_deref().filter(|h| !h.is_empty()) {
            aliases.push(internal_alias(host, ssl, path));
            if tls {
                aliases.push(plain_fallback(internal_alias(host, false, path)));
            }
        }
        aliases
    };

    let mut instances: Vec<InstanceRequest> = config
        .enabled_services()
        .into_iter()
        .filter_map(|id| {
            let block = config.service(id);
            let said = options.described.get(&block.host)?;
            let known = id.known();
            // Its health check, where its image says it answers one.
            let aliases = aliases_at(&block.host)
                .into_iter()
                .map(|alias| StagingAlias {
                    challenge: Some(said.health_path().to_string()),
                    ..alias
                })
                .collect();
            let summary = (!said.summary.trim().is_empty()).then(|| said.summary.clone());

            Some(InstanceRequest {
                name: block.host.clone(),
                // What the catalogue calls it, where it has a word for it; the image's own
                // name otherwise.
                identifier: known
                    .map(|known| known.name.to_string())
                    .unwrap_or_else(|| said.name.clone()),
                description: summary.clone(),
                manifest: ServiceManifest {
                    identifier: said.identifier.clone(),
                    // The release its image is; the reporter corrects it once it runs.
                    version: said
                        .version
                        .clone()
                        .unwrap_or_else(|| crate::contract::NO_VERSION.to_string()),
                    description: summary,
                    logo: None,
                    roles: declared_roles(&said.needs.roles),
                    scopes: declared_scopes(&said.needs.scopes),
                    node_id: options.node_id.clone(),
                    instance_id: "default".to_string(),
                    // Where its code is, when its image says: listed as what the
                    // coordination server knows how to show, a repository on GitHub.
                    public_sources: said
                        .source
                        .iter()
                        .filter(|source| source.repository.contains("github.com"))
                        .map(|source| PublicSource {
                            kind: "github".to_string(),
                            url: source.repository.clone(),
                        })
                        .collect(),
                    challenge_key: block
                        .instance_key_pair
                        .as_ref()
                        .and_then(crate::secrets::raw_public_key_b64),
                    settings: said.needs.settings.clone(),
                },
                aliases,
            })
        })
        .collect();

    // The object store, as a datalayer of its own — what upstream's generator registers
    // as `live.arkitekt.s3`. Clients are handed presigned URLs for its buckets and need to
    // know where the store is; the services' own configs only say where *they* reach it,
    // on the stack's private network.
    //
    // No path: S3 clients address buckets path-style from the store's root, and the
    // gateway routes every bucket at its own root — `/mikromedia`, `/kabinetmedia`. The
    // challenge is the store's health check, through the `/rustfs` prefix the gateway
    // strips.
    if config.minio.enabled {
        let aliases = aliases_at("")
            .into_iter()
            .map(|alias| StagingAlias {
                path: None,
                challenge: Some(crate::generate::caddy::S3_CHALLENGE.to_string()),
                ..alias
            })
            .collect();
        instances.push(InstanceRequest {
            name: "s3".to_string(),
            identifier: "S3".to_string(),
            description: Some("Object storage for the hub's services".to_string()),
            manifest: ServiceManifest {
                identifier: S3_MANIFEST.to_string(),
                version: crate::contract::NO_VERSION.to_string(),
                description: Some("Local S3 / RustFS object storage datalayer".to_string()),
                logo: None,
                roles: Vec::new(),
                scopes: Vec::new(),
                node_id: options.node_id.clone(),
                instance_id: "default".to_string(),
                public_sources: Vec::new(),
                // The store is not a service of the trust bundle: it signs nothing.
                challenge_key: None,
                settings: Vec::new(),
            },
            aliases,
        });
    }

    // Lovekit's media server, as an instance of its own: an app connects a room to it
    // directly, with a token Lovekit hands out, so it has to know where it is. On the mesh
    // as well as on this machine's networks — the signalling is the gateway's there too,
    // and a client on the mesh relays its media through the node it reaches it by, to
    // LiveKit in the sidecar's network (`generate::compose::livekit_service`).
    if let Some(livekit) = config.running_livekit() {
        let aliases = aliases_at("")
            .into_iter()
            .map(|alias| livekit_alias(alias, livekit, tls))
            .collect();
        instances.push(InstanceRequest {
            name: "livekit".to_string(),
            identifier: "LiveKit".to_string(),
            description: Some("The media server Lovekit's rooms are hosted on".to_string()),
            manifest: ServiceManifest {
                identifier: LIVEKIT_MANIFEST.to_string(),
                version: crate::contract::NO_VERSION.to_string(),
                description: Some("LiveKit media server for live audio and video".to_string()),
                logo: None,
                roles: Vec::new(),
                scopes: Vec::new(),
                node_id: options.node_id.clone(),
                instance_id: "default".to_string(),
                public_sources: Vec::new(),
                // Not ours, and not in the trust bundle: it signs nothing.
                challenge_key: None,
                settings: Vec::new(),
            },
            aliases,
        });
    }

    HubStartRequest {
        hub: HubManifest {
            identifier: options.identifier.clone(),
            uid: config.uid.clone(),
            description: options.description.clone(),
            logo: None,
            instances,
            clients: client_requests(config, options.node_id.as_deref()),
            request_auth_key: options.request_auth_key,
            tls_certificate: certificate.map(|certificate| certificate.cert_pem.clone()),
        },
        expiration_time_seconds: options.expiration_seconds.unwrap_or(600),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::ServiceId;
    use crate::config::hub::{build_hub_config, HubConfigOptions};
    use crate::support;

    /// Manifest options carrying what the catalogue's services say of themselves.
    fn described() -> HubManifestOptions {
        HubManifestOptions {
            described: support::said(),
            ..Default::default()
        }
    }

    #[test]
    fn scopes_an_address_by_how_far_it_reaches() {
        // The literals win over whatever category came with them.
        assert_eq!(
            alias_scope("localhost", HostCategory::Private),
            AliasScope::Local
        );
        assert_eq!(
            alias_scope("127.0.0.1", HostCategory::Private),
            AliasScope::Local
        );
        assert_eq!(
            alias_scope("hub.tail1234.ts.net", HostCategory::Private),
            AliasScope::Ionscale
        );

        assert_eq!(
            alias_scope("127.0.0.53", HostCategory::Loopback),
            AliasScope::Local
        );
        assert_eq!(
            alias_scope("10.0.0.4", HostCategory::Private),
            AliasScope::Network
        );
        assert_eq!(
            alias_scope("140.78.80.150", HostCategory::Public),
            AliasScope::Public
        );

        // The bug this table exists for: a tailnet address is not a public one.
        assert_eq!(
            alias_scope("100.116.108.106", HostCategory::Mesh),
            AliasScope::Ionscale
        );

        assert_eq!(
            alias_scope("hub.local", HostCategory::MdnsName),
            AliasScope::Network
        );
        assert_eq!(
            alias_scope("hub", HostCategory::BareHostname),
            AliasScope::Network
        );
        assert_eq!(
            alias_scope("hub.example.org", HostCategory::Fqdn),
            AliasScope::Network
        );
        assert_eq!(
            alias_scope("hub.example.org", HostCategory::VerifiedFqdn),
            AliasScope::Public
        );

        // Never advertised, but if one slips through it must not be offered to peers.
        assert_eq!(
            alias_scope("172.17.0.1", HostCategory::Virtual),
            AliasScope::Local
        );
        assert_eq!(
            alias_scope("169.254.1.1", HostCategory::LinkLocal),
            AliasScope::Local
        );
    }

    /// The wire vocabulary is fixed at four values, and the server that validates them is
    /// not in this repository. This makes "we cannot accidentally send a fifth" a test
    /// rather than a habit.
    #[test]
    fn every_category_maps_onto_a_scope_the_server_knows() {
        const KNOWN: [&str; 4] = ["local", "network", "public", "ionscale"];

        for scope in [
            AliasScope::Local,
            AliasScope::Network,
            AliasScope::Public,
            AliasScope::Ionscale,
        ] {
            let json = serde_json::to_string(&scope).expect("serializes");
            assert!(
                KNOWN.contains(&json.trim_matches('"')),
                "unexpected scope {json}"
            );
        }

        for kind in [
            HostCategory::Loopback,
            HostCategory::Private,
            HostCategory::Mesh,
            HostCategory::Public,
            HostCategory::Virtual,
            HostCategory::LinkLocal,
            HostCategory::MdnsName,
            HostCategory::BareHostname,
            HostCategory::Fqdn,
            HostCategory::VerifiedFqdn,
        ] {
            let scope = alias_scope("hub.example.org", kind);
            let json = serde_json::to_string(&scope).expect("serializes");
            assert!(
                KNOWN.contains(&json.trim_matches('"')),
                "{kind:?} produced {json}"
            );
        }
    }

    /// The gateway is one socket, so an alias is reachable or it is not — the service
    /// path does not enter into it, and a probe of one alias settles them all.
    #[test]
    fn marks_an_alias_public_only_when_a_probe_confirmed_it() {
        let hosts = vec![
            AdvertisedHost {
                host: "140.78.80.150".to_string(),
                kind: HostCategory::Public,
            },
            AdvertisedHost {
                host: "10.0.0.4".to_string(),
                kind: HostCategory::Private,
            },
        ];

        let unconfirmed = build_aliases(&hosts, 80, false, "mikro", &[]);
        assert!(unconfirmed.iter().all(|a| !a.public));

        let confirmed = build_aliases(&hosts, 80, false, "mikro", &["140.78.80.150".to_string()]);
        assert!(confirmed[0].public);
        assert!(!confirmed[1].public);
    }

    /// A service that is switched on with nothing to run — one outside the catalogue that
    /// was never given its image — is not advertised: it would register an instance
    /// nothing serves.
    #[test]
    fn advertises_only_the_services_that_actually_run() {
        let mut config = support::hub(&HubConfigOptions {
            services: Some(vec![ServiceId::Mikro]),
            ..Default::default()
        });
        config.service_mut(ServiceId::Lovekit).enabled = true;
        config.service_mut(ServiceId::Lovekit).image = None;
        let request = build_hub_request(&config, &described());

        let ids: Vec<&str> = request
            .hub
            .instances
            .iter()
            .map(|i| i.manifest.identifier.as_str())
            .collect();
        assert!(ids.contains(&"live.arkitekt.rekuest"));
        assert!(ids.contains(&"live.arkitekt.mikro"));
        assert!(!ids.iter().any(|i| i.contains("lovekit")), "{ids:?}");
        assert!(!ids.contains(&LIVEKIT_MANIFEST), "{ids:?}");
    }

    /// What a service is registered as, and with what, is its image's to say. One that
    /// was not asked is not registered at all, rather than under a guess.
    #[test]
    fn an_instance_is_what_its_image_says_it_is() {
        let config = support::hub(&HubConfigOptions {
            services: Some(vec![ServiceId::Mikro]),
            ..Default::default()
        });
        let request = build_hub_request(&config, &described());
        let mikro = request
            .hub
            .instances
            .iter()
            .find(|i| i.manifest.identifier == "live.arkitekt.mikro")
            .expect("mikro is registered");
        // The catalogue's display name and repository, the image's own line and scopes.
        assert_eq!(mikro.identifier, "Mikro");
        assert_eq!(
            mikro.description.as_deref(),
            Some("Microscopy data management and analysis")
        );
        assert_eq!(
            mikro.manifest.public_sources[0].url,
            "https://github.com/arkitektio/mikro-server-next"
        );
        let scopes: Vec<&str> = mikro
            .manifest
            .scopes
            .iter()
            .map(|s| s.key.as_str())
            .collect();
        assert!(scopes.contains(&"mikro_read"), "{scopes:?}");
        assert!(mikro.manifest.challenge_key.is_some());
        // An image of no release is of no version; a release's is its own.
        assert_eq!(mikro.manifest.version, crate::contract::NO_VERSION);
        let mut released = described();
        for said in released.described.values_mut() {
            said.version = Some("15.9.1".to_string());
        }
        let request = build_hub_request(&config, &released);
        assert!(request
            .hub
            .instances
            .iter()
            .any(|i| i.manifest.identifier == "live.arkitekt.mikro"
                && i.manifest.version == "15.9.1"));

        let nothing_said = build_hub_request(&config, &HubManifestOptions::default());
        assert!(nothing_said
            .hub
            .instances
            .iter()
            .all(|i| !i.manifest.identifier.contains("mikro")));
    }

    /// An app needs both to hold a room: Lovekit for the token, LiveKit to connect it to.
    /// The media server is advertised on its own port, at the root, wherever the hub is.
    #[test]
    fn a_hub_with_lovekit_advertises_its_media_server() {
        let config = support::hub(&HubConfigOptions {
            services: Some(vec![ServiceId::Mikro, ServiceId::Lovekit]),
            ..Default::default()
        });
        let request = build_hub_request(
            &config,
            &HubManifestOptions {
                hosts: vec![AdvertisedHost {
                    host: "10.0.0.4".to_string(),
                    kind: HostCategory::Private,
                }],
                mesh_alias: true,
                internal_host: Some("gateway".to_string()),
                ..described()
            },
        );

        let of = |identifier: &str| {
            request
                .hub
                .instances
                .iter()
                .find(|i| i.manifest.identifier == identifier)
        };
        assert!(of("live.arkitekt.lovekit").is_some());
        let livekit = of(LIVEKIT_MANIFEST).expect("the media server is advertised");
        let kinds: Vec<&str> = livekit.aliases.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(kinds, ["10.0.0.4", "mesh", "internal"]);
        for alias in &livekit.aliases {
            assert_eq!(alias.port, 2756, "{alias:?}");
            assert!(!alias.ssl && alias.path.is_none() && alias.challenge.is_none());
        }
        assert!(livekit.manifest.challenge_key.is_none());

        // And a hub without Lovekit says nothing about one.
        let plain = build_hub_config(&HubConfigOptions::default());
        let request = build_hub_request(&plain, &HubManifestOptions::default());
        assert!(request
            .hub
            .instances
            .iter()
            .all(|i| i.manifest.identifier != LIVEKIT_MANIFEST));
    }

    #[test]
    fn asks_for_a_mesh_key_only_when_told_to() {
        let config = build_hub_config(&HubConfigOptions::default());

        assert!(
            !build_hub_request(&config, &HubManifestOptions::default())
                .hub
                .request_auth_key
        );
        assert!(
            build_hub_request(
                &config,
                &HubManifestOptions {
                    request_auth_key: true,
                    ..Default::default()
                }
            )
            .hub
            .request_auth_key
        );
    }

    /// A hub on a mesh cannot name its own tailnet address, so it declares a placeholder
    /// per instance for the coordination server to resolve — and a hub off the mesh
    /// sends exactly what it always did.
    #[test]
    fn declares_a_mesh_alias_only_for_a_hub_on_a_mesh() {
        let config = build_hub_config(&HubConfigOptions::default());
        let hosts = vec![AdvertisedHost {
            host: "10.0.0.4".to_string(),
            kind: HostCategory::Private,
        }];

        let off = build_hub_request(
            &config,
            &HubManifestOptions {
                hosts: hosts.clone(),
                ..Default::default()
            },
        );
        assert!(off
            .hub
            .instances
            .iter()
            .all(|i| i.aliases.iter().all(|a| a.kind != MESH_ALIAS_KIND)));

        let on = build_hub_request(
            &config,
            &HubManifestOptions {
                hosts,
                mesh_alias: true,
                ..Default::default()
            },
        );
        for instance in &on.hub.instances {
            let mesh: Vec<_> = instance
                .aliases
                .iter()
                .filter(|a| a.kind == MESH_ALIAS_KIND)
                .collect();
            assert_eq!(mesh.len(), 1, "{}", instance.identifier);
            let alias = mesh[0];
            // The server fills the host in; on the wire the key is absent, not empty.
            let json = serde_json::to_value(alias).expect("serializes");
            assert!(json.get("host").is_none(), "{json}");
            assert_eq!(json["kind"], "mesh");
            assert_eq!(alias.scope, AliasScope::Ionscale);
            assert_eq!(alias.port, if config.gateway.ssl { 443 } else { 80 });
            assert!(!alias.public);
            // The LAN alias is still there beside it.
            assert!(instance.aliases.iter().any(|a| a.host == "10.0.0.4"));
        }
    }

    /// The object store is advertised as a datalayer of its own, as upstream does: every
    /// address the services have, at the gateway's root, challenged on the store's health.
    #[test]
    fn advertises_the_object_store_as_an_s3_datalayer() {
        let config = build_hub_config(&HubConfigOptions::default());
        let request = build_hub_request(
            &config,
            &HubManifestOptions {
                hosts: vec![AdvertisedHost {
                    host: "10.0.0.4".to_string(),
                    kind: HostCategory::Private,
                }],
                mesh_alias: true,
                ..Default::default()
            },
        );

        let s3 = request
            .hub
            .instances
            .iter()
            .find(|i| i.manifest.identifier == S3_MANIFEST)
            .expect("an S3 instance");
        let hosts: Vec<(&str, &str)> = s3
            .aliases
            .iter()
            .map(|a| (a.kind.as_str(), a.host.as_str()))
            .collect();
        assert_eq!(hosts, vec![("absolute", "10.0.0.4"), (MESH_ALIAS_KIND, "")]);
        for alias in &s3.aliases {
            // Buckets are routed at the gateway's root; a path would put every presigned
            // URL under a prefix nothing serves.
            let json = serde_json::to_value(alias).unwrap();
            assert_eq!(json["path"], serde_json::Value::Null, "{json}");
            assert_eq!(alias.challenge.as_deref(), Some("rustfs/health"));
        }
    }

    /// Mesh-only: the tailnet node and the gateway's in-network name, nothing else.
    #[test]
    fn a_mesh_only_hub_advertises_the_mesh_and_the_internal_gateway() {
        let config = build_hub_config(&HubConfigOptions::default());
        let request = build_hub_request(
            &config,
            &HubManifestOptions {
                mesh_alias: true,
                internal_host: Some("gateway".to_string()),
                ..Default::default()
            },
        );

        for instance in &request.hub.instances {
            let shape: Vec<(&str, &str, AliasScope)> = instance
                .aliases
                .iter()
                .map(|a| (a.kind.as_str(), a.host.as_str(), a.scope))
                .collect();
            assert_eq!(
                shape,
                vec![
                    (MESH_ALIAS_KIND, "", AliasScope::Ionscale),
                    ("absolute", "gateway", AliasScope::Local),
                ],
                "{}",
                instance.identifier
            );
        }
    }

    /// Every hub declares its in-network name besides its other addresses, so plugins an
    /// attached engine starts on the hub's network are told the one address they can reach
    /// — on every instance, the object store included.
    #[test]
    fn every_instance_carries_the_internal_gateway_alongside_the_rest() {
        let config = build_hub_config(&HubConfigOptions::default());
        let request = build_hub_request(
            &config,
            &HubManifestOptions {
                hosts: vec![AdvertisedHost {
                    host: "10.0.0.4".to_string(),
                    kind: HostCategory::Private,
                }],
                internal_host: Some("gateway".to_string()),
                ..Default::default()
            },
        );

        assert!(request
            .hub
            .instances
            .iter()
            .any(|i| i.manifest.identifier == S3_MANIFEST));
        for instance in &request.hub.instances {
            assert!(
                instance.aliases.iter().any(|a| a.host == "10.0.0.4"),
                "{}",
                instance.identifier
            );
            let internal = instance
                .aliases
                .iter()
                .find(|a| a.host == "gateway")
                .unwrap_or_else(|| panic!("{} has no internal alias", instance.identifier));
            assert_eq!(internal.scope, AliasScope::Local);
        }
    }

    /// What a service's image declares is what the coordination server is told — and of a
    /// service whose image has not spoken, nothing is told at all.
    #[test]
    fn a_service_that_described_itself_is_announced_with_its_own_scopes() {
        use crate::contract::{Description, Needs, Role, Scope};

        let config = build_hub_config(&HubConfigOptions::default());
        let said = Description {
            contract: 1,
            name: "mikro".into(),
            needs: Needs {
                scopes: vec![
                    Scope {
                        key: "mikro_annotate".into(),
                        description: "Annotate images.".into(),
                        ..Scope::default()
                    },
                    Scope {
                        key: "mikro_all".into(),
                        description: "Do everything in Mikro.".into(),
                        is_all_scope: true,
                    },
                ],
                roles: vec![Role {
                    key: "mikro_admin".into(),
                    description: "Full control of Mikro.".into(),
                    is_admin_role: true,
                    ..Role::default()
                }],
                ..Needs::default()
            },
            identifier: "live.arkitekt.mikro".into(),
            ..Description::default()
        };
        let request = build_hub_request(
            &config,
            &HubManifestOptions {
                described: [("mikro".to_string(), said)].into(),
                ..Default::default()
            },
        );
        let scopes = |identifier: &str| -> Vec<String> {
            request
                .hub
                .instances
                .iter()
                .find(|instance| instance.manifest.identifier == identifier)
                .map(|instance| {
                    instance
                        .manifest
                        .scopes
                        .iter()
                        .map(|s| s.key.clone())
                        .collect()
                })
                .unwrap_or_default()
        };
        assert_eq!(
            scopes("live.arkitekt.mikro"),
            ["mikro_annotate", "mikro_all"]
        );
        // Its catch-alls are said as such, and a flag that is not set is not sent at all.
        let mikro = &request
            .hub
            .instances
            .iter()
            .find(|instance| instance.manifest.identifier == "live.arkitekt.mikro")
            .unwrap()
            .manifest;
        let sent = serde_json::to_value(mikro).unwrap();
        assert_eq!(
            sent["scopes"],
            serde_json::json!([
                {"key": "mikro_annotate", "description": "Annotate images."},
                {"key": "mikro_all", "description": "Do everything in Mikro.", "is_all_scope": true},
            ])
        );
        assert_eq!(
            sent["roles"],
            serde_json::json!([{"key": "mikro_admin", "description": "Full control of Mikro.", "is_admin_role": true}])
        );
        assert!(request
            .hub
            .instances
            .iter()
            .all(|instance| instance.manifest.identifier != "live.arkitekt.fluss"));
    }

    /// A hub with its certificate: every address in TLS first, then in plain HTTP for the apps
    /// that predate the certificate; the mesh plain; LiveKit over TLS on a port of its own;
    /// the certificate sent with the manifest.
    #[test]
    fn a_hub_with_a_certificate_serves_tls_beside_plain_http() {
        let mut config = support::hub(&HubConfigOptions {
            services: Some(vec![ServiceId::Mikro, ServiceId::Lovekit]),
            ssl: true,
            ..Default::default()
        });
        let at = vec!["10.0.0.4".to_string()];
        assert!(config.place_certificate(&at).expect("a certificate"));
        // The same addresses again: the same certificate, not a rotation.
        assert!(!config.place_certificate(&at).expect("a certificate"));

        let request = build_hub_request(
            &config,
            &HubManifestOptions {
                hosts: vec![AdvertisedHost {
                    host: "10.0.0.4".to_string(),
                    kind: HostCategory::Private,
                }],
                mesh_alias: true,
                internal_host: Some("gateway".to_string()),
                ..described()
            },
        );
        let certificate = config.gateway.certificate.as_ref().expect("placed");
        assert_eq!(
            request.hub.tls_certificate.as_deref(),
            Some(certificate.cert_pem.as_str())
        );
        assert!(certificate.hosts.contains(&"10.0.0.4".to_string()));
        assert!(certificate.hosts.contains(&"gateway".to_string()));

        let shape = |identifier: &str| -> Vec<(String, bool, u16)> {
            request
                .hub
                .instances
                .iter()
                .find(|i| i.manifest.identifier.contains(identifier))
                .expect("advertised")
                .aliases
                .iter()
                .map(|a| (a.id.clone(), a.ssl, a.port))
                .collect()
        };
        let https = advertised_port(&config);
        let http = config.gateway.exposed_http_port.unwrap_or(80);
        let owned = |v: &[(&str, bool, u16)]| -> Vec<(String, bool, u16)> {
            v.iter()
                .map(|(id, ssl, port)| (id.to_string(), *ssl, *port))
                .collect()
        };
        assert_eq!(
            shape("mikro"),
            owned(&[
                ("10.0.0.4", true, https),
                ("10.0.0.4+http", false, http),
                ("mesh", false, 80),
                ("internal", true, 443),
                ("internal+http", false, 80),
            ])
        );
        assert_eq!(
            shape(LIVEKIT_MANIFEST),
            owned(&[
                ("10.0.0.4", true, 2759),
                ("10.0.0.4+http", false, 2756),
                ("mesh", false, 2756),
                ("internal", true, 2759),
                ("internal+http", false, 2756),
            ])
        );

        // New addresses: a new certificate.
        assert!(config
            .place_certificate(&["10.0.0.5".to_string()])
            .expect("a certificate"));
    }

    /// A plain-HTTP hub — `ssl` off — has no certificate, sends none, and advertises exactly
    /// what it always did.
    #[test]
    fn a_plain_http_hub_has_no_certificate() {
        let mut config = support::hub(&HubConfigOptions::default());
        assert!(!config.gateway.ssl);
        assert!(!config
            .place_certificate(&["10.0.0.4".to_string()])
            .expect("nothing to make"));
        assert!(config.gateway.certificate.is_none());
        let request = build_hub_request(&config, &described());
        assert!(request.hub.tls_certificate.is_none());
        let json = serde_json::to_value(&request.hub).expect("serializes");
        assert!(json.get("tls_certificate").is_none(), "{json}");
    }

    /// Every alias says where it works, in the coordination server's newer words, beside the
    /// kind and scope an older one reads: the in-network one is internal.
    #[test]
    fn every_alias_says_its_reach() {
        let config = build_hub_config(&HubConfigOptions::default());
        let request = build_hub_request(
            &config,
            &HubManifestOptions {
                hosts: vec![
                    AdvertisedHost {
                        host: "localhost".to_string(),
                        kind: HostCategory::Loopback,
                    },
                    AdvertisedHost {
                        host: "10.0.0.4".to_string(),
                        kind: HostCategory::Private,
                    },
                    AdvertisedHost {
                        host: "140.78.80.150".to_string(),
                        kind: HostCategory::Public,
                    },
                    AdvertisedHost {
                        host: "100.116.108.106".to_string(),
                        kind: HostCategory::Mesh,
                    },
                ],
                mesh_alias: true,
                internal_host: Some("gateway".to_string()),
                ..described()
            },
        );
        let instance = request.hub.instances.first().expect("an instance");
        let reaches: Vec<(&str, Option<AliasReach>)> = instance
            .aliases
            .iter()
            .map(|a| (a.id.as_str(), a.reach))
            .collect();
        assert_eq!(
            reaches,
            [
                ("localhost", Some(AliasReach::Loopback)),
                ("10.0.0.4", Some(AliasReach::Lan)),
                ("140.78.80.150", Some(AliasReach::Public)),
                ("100.116.108.106", Some(AliasReach::Mesh)),
                ("mesh", Some(AliasReach::Mesh)),
                ("internal", Some(AliasReach::Internal)),
            ]
        );
        // The older words stay what they were: a server that predates `reach` refuses a
        // kind it does not know.
        let internal = instance
            .aliases
            .iter()
            .find(|a| a.id == "internal")
            .unwrap();
        assert_eq!(
            (internal.kind.as_str(), internal.scope),
            ("absolute", AliasScope::Local)
        );
        let json = serde_json::to_value(internal).expect("serializes");
        assert_eq!(json["reach"], "internal");
    }
}
