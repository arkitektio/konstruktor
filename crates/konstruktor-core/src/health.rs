//! Whether a hub that is up is actually *working*.
//!
//! "Running" is what the container list says, and it is not the same question. A service
//! whose migrations fail against a restored database comes up, crashes, and is restarted
//! by its policy — `running` most of the time, and useless all of it. So this asks three
//! things in turn: do the containers stay up over a short hold, does Postgres accept
//! connections, and does each service answer an HTTP request through the gateway. The
//! URL is the one the dashboard's health dot polls, so the two never disagree.
//!
//! Written for the restore, which has to say "your services are still fine" or "they are
//! not, and here is which"; nothing in it is restore-specific.

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::config::hub::{HubConfig, DB_COMPOSE_SERVICE};
use crate::connect::manifest::advertised_port;
use crate::docker::{self, Container};
use crate::engine_probe;
use crate::status::is_init_container;

/// How long to wait for every container to be running before giving up on that.
pub const CONTAINERS_TIMEOUT: Duration = Duration::from_secs(120);
/// How long the containers have to *stay* running before they count.
pub const HOLD: Duration = Duration::from_secs(10);
/// How long each service gets to answer through the gateway. Django's first request
/// after a restart runs migrations checks and warms caches; it is not quick.
pub const HTTP_TIMEOUT: Duration = Duration::from_secs(90);

/// The path every service answers a health check on, under its own prefix: `/lok/ht`.
///
/// `ht` and not `health`: it is `django-health-check` mounted by the service's own
/// `urls.py`, and it is the same route the manifest hands the coordination server as
/// each alias's `challenge` (see `connect::manifest`). Asking for `/health/` — which is
/// what this used to do — is a 404 on every service there has ever been, so the dot went
/// red on a hub that was working perfectly.
pub const HEALTH_PATH: &str = "ht";

/// Where one service answers a health check, through the gateway on this machine.
///
/// One builder because two callers have to agree: the restore's verification here, and
/// the dashboard's health dot in the app. `?format=json` asks the check for its verdict
/// as JSON rather than the HTML page it renders by default.
///
/// `path` is the service's own health route ([`HEALTH_PATH`] unless its image names
/// another: `ServiceBlock::health_path`).
pub fn health_url(scheme: &str, port: u16, host: &str, path: &str) -> String {
    format!("{scheme}://localhost:{port}/{host}/{path}?format=json")
}

/// What was found out about one service.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceHealth {
    /// The compose service — `rekuest`, or `db`.
    pub service: String,
    /// The last container state seen, e.g. `running`, `restarting`, `exited`.
    pub container_state: Option<String>,
    /// The container was seen leaving `running` during the hold — a crash loop, most
    /// likely, even if it happened to be `running` again at the last look.
    pub restarts_seen: bool,
    /// The HTTP status the service answered with through the gateway, when one was asked.
    pub http_status: Option<u16>,
    /// The URL that was asked, for the report.
    pub url: Option<String>,
    pub healthy: bool,
    /// One line for a person: why it is or is not healthy.
    pub detail: String,
}

/// One line of narration while the check runs.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
pub enum HealthEvent {
    Line {
        line: String,
    },
    /// One service's verdict is in.
    Checked {
        service: String,
        healthy: bool,
        detail: String,
    },
}

/// Runs the whole check. Never fails as such: a service that cannot be reached is a
/// result, not an error. The one thing that stops it is the engine not answering.
pub async fn check(
    dir: &Path,
    config: &HubConfig,
    on_event: &(dyn Fn(HealthEvent) + Send + Sync),
) -> Result<Vec<ServiceHealth>, String> {
    let path = dir.to_string_lossy().to_string();
    let say = |line: String| on_event(HealthEvent::Line { line });

    // --- 1. the containers, and that they stay up ------------------------------
    let mut seen_down: HashMap<String, bool> = HashMap::new();
    let mut last: HashMap<String, Container> = HashMap::new();
    let started = Instant::now();
    let mut all_up_since: Option<Instant> = None;

    say("Waiting for every container to be running…".into());
    loop {
        let containers = docker::list_deployment_containers(&path).await?;
        let counted: Vec<&Container> = containers
            .iter()
            .filter(|c| !is_init_container(c))
            .collect();

        let mut all_running = !counted.is_empty();
        for container in &counted {
            let name = container.service.clone().unwrap_or_default();
            let running = container.state.as_deref() == Some("running");
            // A container that was running and is not any more has crashed at least
            // once; that is remembered even if it is back by the next look.
            if let Some(previous) = last.get(&name) {
                if previous.state.as_deref() == Some("running") && !running {
                    seen_down.insert(name.clone(), true);
                }
            }
            if container.state.as_deref() == Some("restarting") {
                seen_down.insert(name.clone(), true);
            }
            all_running &= running;
            last.insert(name, (*container).clone());
        }

        if all_running {
            let since = *all_up_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= HOLD {
                break;
            }
        } else {
            all_up_since = None;
        }

        if started.elapsed() > CONTAINERS_TIMEOUT {
            say("Not every container came up in time.".into());
            break;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }

    // --- 2. postgres ------------------------------------------------------------
    let mut results = Vec::new();
    let servers = std::iter::once((DB_COMPOSE_SERVICE, &config.db)).chain(
        config
            .running_graph_db()
            .map(|graph| (crate::config::hub::GRAPH_DB_COMPOSE_SERVICE, graph)),
    );
    for (server, db) in servers {
        let db_ready = pg_isready(dir, server, &db.postgres_user).await;
        say(format!(
            "{} {}",
            if server == DB_COMPOSE_SERVICE {
                "Postgres"
            } else {
                "The graph server"
            },
            if db_ready {
                "accepts connections"
            } else {
                "is not accepting connections"
            }
        ));
        let state = last.get(server);
        let restarts = seen_down.get(server).copied().unwrap_or(false);
        let healthy = db_ready && !restarts;
        let detail = if !db_ready {
            "pg_isready did not succeed".to_string()
        } else if restarts {
            "accepts connections, but the container was seen going down".to_string()
        } else {
            "accepts connections".to_string()
        };
        let verdict = ServiceHealth {
            service: server.into(),
            container_state: state.and_then(|c| c.state.clone()),
            restarts_seen: restarts,
            http_status: None,
            url: None,
            healthy,
            detail: detail.clone(),
        };
        on_event(HealthEvent::Checked {
            service: server.into(),
            healthy,
            detail,
        });
        results.push(verdict);
    }

    // --- 3. every service, through the gateway ------------------------------------
    let port = advertised_port(config);
    let scheme = crate::config::hub::scheme_of(config);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .danger_accept_invalid_certs(true)
        .build()
        .map_err(|e| e.to_string())?;

    for id in config.enabled_services() {
        let block = config.service(id);
        let host = block.host.clone();
        let url = health_url(scheme, port, &host, block.health_path());
        let state = last.get(&host).and_then(|c| c.state.clone());
        let restarts = seen_down.get(&host).copied().unwrap_or(false);

        let status = wait_for_http(&client, &url).await;
        let answered = status.is_some_and(|s| (200..300).contains(&s));
        let healthy = answered && state.as_deref() == Some("running") && !restarts;
        let detail = match (status, restarts, state.as_deref()) {
            (None, _, Some("running")) => "did not answer through the gateway".to_string(),
            (None, _, Some(other)) => format!("container is {other}; nothing answered"),
            (None, _, None) => "no container".to_string(),
            (Some(s), true, _) => format!("answered {s}, but the container was seen going down"),
            (Some(s), false, _) if answered => format!("answered {s}"),
            (Some(s), false, _) => format!("answered {s} — not healthy"),
        };
        on_event(HealthEvent::Checked {
            service: host.clone(),
            healthy,
            detail: detail.clone(),
        });
        results.push(ServiceHealth {
            service: host,
            container_state: state,
            restarts_seen: restarts,
            http_status: status,
            url: Some(url),
            healthy,
            detail,
        });
    }

    // --- 4. takt: Rekuest's other half, judged by its image's own healthcheck -------
    // Rekuest's `ht` answers for takt as well, but only says "unhealthy"; this says which
    // half. Judged only where the compose file runs one: a hub whose files predate takt has
    // none until they are regenerated, and "no container" there is not a fault of the hub.
    if let Some(takt) = config
        .takt_host()
        .filter(|takt| crate::compose_file::declares_service(dir, takt))
    {
        let restarts = seen_down.get(&takt).copied().unwrap_or(false);
        let (state, verdict) = wait_for_container_health(&path, &takt).await;
        let healthy = verdict == Some(ContainerHealth::Healthy) && !restarts;
        let detail = match (verdict, restarts, state.as_deref()) {
            (_, _, None) => "no container".to_string(),
            (Some(ContainerHealth::Healthy), true, _) => {
                "healthy, but the container was seen going down".to_string()
            }
            (Some(ContainerHealth::Healthy), false, _) => "serving".to_string(),
            (Some(ContainerHealth::Unhealthy), _, _) => {
                "not serving: it waits for Rekuest's migrations, its database and redis".to_string()
            }
            (Some(ContainerHealth::Starting), _, _) => "still starting".to_string(),
            (None, _, Some(other)) => format!("container is {other}"),
        };
        on_event(HealthEvent::Checked {
            service: takt.clone(),
            healthy,
            detail: detail.clone(),
        });
        results.push(ServiceHealth {
            service: takt,
            container_state: state,
            restarts_seen: restarts,
            http_status: None,
            url: None,
            healthy,
            detail,
        });
    }

    // --- 5. every other container: the engine, sidecars, attached apps ---------------
    // Nothing above asks them, and a crash loop there is as much a fault of the hub.
    let mut others: Vec<&Container> = last
        .values()
        .filter(|c| {
            let name = c.service.as_deref().unwrap_or_default();
            !results.iter().any(|r| r.service == name)
        })
        .collect();
    others.sort_by_key(|c| c.service.clone());
    for container in others {
        let name = container.service.clone().unwrap_or_default();
        let restarts = seen_down.get(&name).copied().unwrap_or(false);
        let state = container.state.as_deref().unwrap_or("gone");
        let exited_cleanly = state == "exited"
            && docker::exited_with_error(container.status.as_deref()) == Some(false);
        if (state == "running" && !restarts) || exited_cleanly {
            continue;
        }
        let engine = config
            .plugin_engine
            .as_ref()
            .is_some_and(|engine| engine.host == name);
        let detail = match (engine, state) {
            (true, _) => format!(
                "{} — a refused login, most likely: `konstruktor hub connect --engine-key \
                 fresh` gives it a new key",
                if state == "running" {
                    "keeps restarting"
                } else {
                    "is not running"
                }
            ),
            (false, "running") => "keeps restarting".to_string(),
            (false, other) => format!("container is {other}"),
        };
        on_event(HealthEvent::Checked {
            service: name.clone(),
            healthy: false,
            detail: detail.clone(),
        });
        results.push(ServiceHealth {
            service: name,
            container_state: container.state.clone(),
            restarts_seen: restarts,
            http_status: None,
            url: None,
            healthy: false,
            detail,
        });
    }

    // --- 6. what shares a replaced container's network -----------------------------
    // A LiveKit left in a recreated sidecar's namespace runs and answers nothing; no
    // check above asks it.
    for stranded in crate::netns::stranded(dir).await {
        let detail = format!(
            "in a replaced {}'s network: reachable by nothing; `konstruktor start` moves it",
            stranded.owner
        );
        on_event(HealthEvent::Checked {
            service: stranded.service.clone(),
            healthy: false,
            detail: detail.clone(),
        });
        results.push(ServiceHealth {
            container_state: last.get(&stranded.service).and_then(|c| c.state.clone()),
            service: stranded.service,
            restarts_seen: false,
            http_status: None,
            url: None,
            healthy: false,
            detail,
        });
    }

    Ok(results)
}

/// What a container's own `healthcheck` last said, read off the status line the engine
/// writes (`Up 2 minutes (healthy)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContainerHealth {
    Starting,
    Healthy,
    Unhealthy,
}

fn container_health(status: &str) -> Option<ContainerHealth> {
    if status.contains("(healthy)") {
        Some(ContainerHealth::Healthy)
    } else if status.contains("(unhealthy)") {
        Some(ContainerHealth::Unhealthy)
    } else if status.contains("(health: starting)") {
        Some(ContainerHealth::Starting)
    } else {
        None
    }
}

/// Polls one compose service until its healthcheck has a verdict or the deadline passes:
/// its last container state and that verdict.
async fn wait_for_container_health(
    path: &str,
    service: &str,
) -> (Option<String>, Option<ContainerHealth>) {
    let started = Instant::now();
    loop {
        let found = docker::list_deployment_containers(path)
            .await
            .ok()
            .and_then(|all| {
                all.into_iter()
                    .find(|c| c.service.as_deref() == Some(service))
            });
        let state = found.as_ref().and_then(|c| c.state.clone());
        let verdict = found
            .as_ref()
            .and_then(|c| c.status.as_deref())
            .and_then(container_health);
        let settled = matches!(
            verdict,
            Some(ContainerHealth::Healthy | ContainerHealth::Unhealthy)
        );
        if settled || found.is_none() || started.elapsed() > HTTP_TIMEOUT {
            return (state, verdict);
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

/// GETs until a non-5xx answer or the deadline. A 502/503 is the gateway saying the
/// service is not there yet, so it is retried rather than reported.
async fn wait_for_http(client: &reqwest::Client, url: &str) -> Option<u16> {
    let started = Instant::now();
    let mut last: Option<u16> = None;
    loop {
        if let Ok(response) = client.get(url).send().await {
            let status = response.status().as_u16();
            last = Some(status);
            if status < 500 {
                return last;
            }
        }
        if started.elapsed() > HTTP_TIMEOUT {
            return last;
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

async fn pg_isready(dir: &Path, server: &str, user: &str) -> bool {
    engine_probe::engine()
        .async_command()
        .args(["compose", "exec", "-T", server, "pg_isready", "-U", user])
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_healthcheck_off_the_status_line() {
        assert_eq!(
            container_health("Up 2 minutes (healthy)"),
            Some(ContainerHealth::Healthy)
        );
        assert_eq!(
            container_health("Up 5 minutes (unhealthy)"),
            Some(ContainerHealth::Unhealthy)
        );
        assert_eq!(
            container_health("Up 10 seconds (health: starting)"),
            Some(ContainerHealth::Starting)
        );
        assert_eq!(container_health("Up 2 hours"), None);
    }
}
