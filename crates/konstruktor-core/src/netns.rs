//! Containers in another's network namespace (`network_mode: service:<owner>`): the
//! gateway and LiveKit in the mesh sidecar's. Docker pins that to the owner's container
//! id, so a recreated owner — or one restarted in place, which gets a fresh namespace
//! under the same id — leaves them running in its old, dead one: `running`, reachable by
//! nothing. Compose's `depends_on.restart` does not move them; [`rejoin`] does.

use std::path::Path;
use std::time::{Duration, Instant};

use chrono::{DateTime, FixedOffset};
use serde::Serialize;

use crate::compose::ComposeLine;
use crate::compose_file::COMPOSE_FILENAME;

/// How long an owner gets to report healthy before its tenants are recreated anyway.
const OWNER_HEALTHY_TIMEOUT: Duration = Duration::from_secs(120);

/// A container left in a namespace its owner no longer has.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Stranded {
    pub service: String,
    pub owner: String,
    pub running: bool,
}

/// Every `(service, owner)` the compose file gives `network_mode: service:<owner>`.
pub fn tenants(dir: &Path) -> Vec<(String, String)> {
    std::fs::read_to_string(dir.join(COMPOSE_FILENAME))
        .ok()
        .and_then(|text| tenants_in(&text))
        .unwrap_or_default()
}

fn tenants_in(text: &str) -> Option<Vec<(String, String)>> {
    let doc: serde_norway::Value = serde_norway::from_str(text).ok()?;
    let services = doc.get("services")?.as_mapping()?;
    Some(
        services
            .iter()
            .filter_map(|(name, service)| {
                let owner = service
                    .get("network_mode")?
                    .as_str()?
                    .strip_prefix("service:")?;
                Some((name.as_str()?.to_string(), owner.to_string()))
            })
            .collect(),
    )
}

/// One container of the project, as far as this module cares.
#[derive(Debug, Clone)]
struct Row {
    service: String,
    id: String,
    network_mode: String,
    running: bool,
    started: Option<DateTime<FixedOffset>>,
}

/// The tenant containers not in their owner's current namespace. None when an owner has
/// no container: `up` creates it and its tenants together.
pub async fn stranded(dir: &Path) -> Vec<Stranded> {
    let tenants = tenants(dir);
    if tenants.is_empty() {
        return Vec::new();
    }
    stranded_in(&tenants, &rows(dir).await)
}

fn stranded_in(tenants: &[(String, String)], rows: &[Row]) -> Vec<Stranded> {
    let mut out: Vec<Stranded> = Vec::new();
    for (service, owner) in tenants {
        let Some(owner) = rows.iter().find(|r| &r.service == owner) else {
            continue;
        };
        for row in rows.iter().filter(|r| &r.service == service) {
            let Some(joined) = row.network_mode.strip_prefix("container:") else {
                continue;
            };
            // Same id, but the owner restarted since this started: its namespace is new.
            let older = row.running
                && owner.running
                && matches!((row.started, owner.started), (Some(t), Some(o)) if t < o);
            if (joined != owner.id || older) && !out.iter().any(|s| &s.service == service) {
                out.push(Stranded {
                    service: service.clone(),
                    owner: owner.service.clone(),
                    running: row.running,
                });
            }
        }
    }
    out
}

async fn rows(dir: &Path) -> Vec<Row> {
    let engine = crate::engine_probe::engine();
    let Some(ids) = engine
        .async_command()
        .args(["compose", "ps", "--all", "--quiet"])
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .split_whitespace()
                .map(String::from)
                .collect::<Vec<_>>()
        })
        .filter(|ids| !ids.is_empty())
    else {
        return Vec::new();
    };
    let format = "{{index .Config.Labels \"com.docker.compose.service\"}}\t\
                  {{index .Config.Labels \"com.docker.compose.oneoff\"}}\t\
                  {{.Id}}\t{{.HostConfig.NetworkMode}}\t{{.State.Running}}\t{{.State.StartedAt}}";
    let Some(out) = engine
        .async_command()
        .args(["inspect", "--format", format])
        .args(&ids)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .ok()
        .filter(|o| o.status.success())
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut parts = line.split('\t');
            let (service, oneoff, id, network_mode, running, started) = (
                parts.next()?,
                parts.next()?,
                parts.next()?,
                parts.next()?,
                parts.next()?,
                parts.next()?,
            );
            // A `compose run` container is a job's, not the service's.
            (oneoff != "True").then(|| Row {
                service: service.to_string(),
                id: id.to_string(),
                network_mode: network_mode.to_string(),
                running: running == "true",
                started: DateTime::parse_from_rfc3339(started).ok(),
            })
        })
        .collect()
}

/// Moves every stranded tenant into its owner's current namespace: a running one is
/// recreated, a stopped one removed (the next `up` creates it). Returns what it moved.
pub async fn rejoin(
    dir: &Path,
    on_line: &(dyn Fn(ComposeLine) + Send + Sync),
) -> Result<Vec<String>, String> {
    let stranded = stranded(dir).await;
    if stranded.is_empty() {
        return Ok(Vec::new());
    }
    let say = |line: String| on_line(ComposeLine { line, stderr: true });
    let names = |running: bool| -> Vec<String> {
        stranded
            .iter()
            .filter(|s| s.running == running)
            .map(|s| s.service.clone())
            .collect()
    };
    let (running, stopped) = (names(true), names(false));
    say(format!(
        "{} {} in a replaced container's network; moving {} into the current one.",
        stranded
            .iter()
            .map(|s| s.service.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        if stranded.len() == 1 { "is" } else { "are" },
        if stranded.len() == 1 { "it" } else { "them" },
    ));
    if !stopped.is_empty() {
        let mut argv: Vec<String> = ["compose", "rm", "--force"].map(String::from).into();
        argv.extend(stopped);
        crate::compose::run_streamed(dir, argv, on_line).await?;
    }
    if !running.is_empty() {
        // `--no-deps` skips `condition: service_healthy`, and LiveKit reads its interfaces
        // once at start: wait for the owner's tailnet address ourselves.
        let mut owners: Vec<&str> = stranded
            .iter()
            .filter(|s| s.running)
            .map(|s| s.owner.as_str())
            .collect();
        owners.sort_unstable();
        owners.dedup();
        for owner in owners {
            if !wait_healthy(dir, owner).await {
                say(format!(
                    "{owner} did not report healthy; recreating what shares its network anyway."
                ));
            }
        }
        let mut argv: Vec<String> = ["compose", "up", "-d", "--no-deps", "--force-recreate"]
            .map(String::from)
            .into();
        argv.extend(running);
        crate::compose::run_streamed(dir, argv, on_line).await?;
    }
    Ok(stranded.into_iter().map(|s| s.service).collect())
}

/// Until `service`'s container is healthy, or has no healthcheck. False on timeout.
async fn wait_healthy(dir: &Path, service: &str) -> bool {
    let engine = crate::engine_probe::engine();
    let started = Instant::now();
    while started.elapsed() < OWNER_HEALTHY_TIMEOUT {
        let status = engine
            .async_command()
            .args(["compose", "ps", "--quiet", service])
            .current_dir(dir)
            .stdin(std::process::Stdio::null())
            .output()
            .await
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|id| !id.is_empty());
        if let Some(id) = status {
            let health = engine
                .async_command()
                .args([
                    "inspect",
                    "--format",
                    "{{if .State.Health}}{{.State.Health.Status}}{{else}}none{{end}}",
                    &id,
                ])
                .stdin(std::process::Stdio::null())
                .output()
                .await
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
            if matches!(health.as_deref(), Some("healthy") | Some("none")) {
                return true;
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_tenants_and_the_ones_left_behind() {
        let tenants = tenants_in(
            "services:\n  tailscale: {image: t}\n  gateway: {network_mode: service:tailscale}\n  livekit: {network_mode: 'service:tailscale'}\n  lok: {network_mode: host}\n",
        )
        .unwrap();
        assert_eq!(
            tenants,
            vec![
                ("gateway".to_string(), "tailscale".to_string()),
                ("livekit".to_string(), "tailscale".to_string()),
            ]
        );
        let row = |service: &str, id: &str, mode: &str, started: &str| Row {
            service: service.into(),
            id: id.into(),
            network_mode: mode.into(),
            running: true,
            started: DateTime::parse_from_rfc3339(started).ok(),
        };
        // A recreated sidecar: livekit points at the old id.
        let rows = [
            row("tailscale", "new", "next_default", "2026-12-01T15:13:09.5Z"),
            row("gateway", "g", "container:new", "2026-12-01T15:13:12Z"),
            row("livekit", "l", "container:old", "2026-11-30T13:13:37Z"),
        ];
        let stranded = stranded_in(&tenants, &rows);
        assert_eq!(stranded.len(), 1);
        assert_eq!(stranded[0].service, "livekit");
        // A sidecar restarted in place: same id, started after its tenants.
        let rows = [
            row("tailscale", "new", "next_default", "2026-12-01T15:13:09.5Z"),
            row("gateway", "g", "container:new", "2026-12-01T15:13:09.49Z"),
            row("livekit", "l", "container:new", "2026-12-01T15:13:12Z"),
        ];
        let stranded = stranded_in(&tenants, &rows);
        assert_eq!(stranded.len(), 1);
        assert_eq!(stranded[0].service, "gateway");
    }
}
