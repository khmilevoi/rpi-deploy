use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use pi_domain::contracts::{
    CloudflareApi, Ingress, IngressOutcome, LogSink, RoutePlan, SyncReport,
};
use pi_domain::error::DomainError;
use pi_domain::hostname::HostnameClaim;
use tokio::process::Command;

use crate::process::run_capture;

fn ingress_err(msg: impl std::fmt::Display) -> DomainError {
    DomainError::Ingress(msg.to_string())
}

/// How long a cloudflared restart may take. The restart runs under the
/// adapter's lock, so a hung one would block every other project's route stage.
const RESTART_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Hostnames are case-insensitive, and rules written before names were
/// normalized may carry upper case.
fn is_rule_for(rule: &serde_yaml::Value, hostname: &str) -> bool {
    rule.get("hostname")
        .and_then(|h| h.as_str())
        .is_some_and(|h| h.eq_ignore_ascii_case(hostname))
}

/// The service `config.yml` currently routes `hostname` to.
fn routed_service<'a>(doc: &'a serde_yaml::Value, hostname: &str) -> Option<&'a str> {
    doc.get("ingress")?
        .as_sequence()?
        .iter()
        .find(|r| is_rule_for(r, hostname))
        .map(|r| r.get("service").and_then(|s| s.as_str()).unwrap_or("?"))
}

/// A rule somebody else wrote: this key never routed the name, and the
/// existing rule sends it to a different service.
fn check_rule(doc: &serde_yaml::Value, hostname: &str, service: &str) -> Result<(), DomainError> {
    match routed_service(doc, hostname) {
        Some(other) if other != service => Err(DomainError::Conflict(format!(
            "hostname '{hostname}' is already routed to {other} in cloudflared's config.yml by a rule rpi does not own; delete that rule or use another hostname"
        ))),
        _ => Ok(()),
    }
}

fn restore_failed(err: DomainError, path: &std::path::Path, e: std::io::Error) -> DomainError {
    ingress_err(format!(
        "{err}; additionally failed to restore {}: {e}",
        path.display()
    ))
}

/// Upserts `hostname -> service` into the cloudflared config document.
/// Returns true when the document changed (diff-restart, §11). Keeps the
/// catch-all rule (no `hostname`) last, appending one if missing.
pub(crate) fn upsert_ingress_rule(
    doc: &mut serde_yaml::Value,
    hostname: &str,
    service: &str,
) -> Result<bool, String> {
    let map = doc
        .as_mapping_mut()
        .ok_or("config.yml: top level must be a mapping")?;
    let key = serde_yaml::Value::from("ingress");
    if !map.contains_key(&key) {
        map.insert(key.clone(), serde_yaml::Value::Sequence(vec![]));
    }
    let rules = map
        .get_mut(&key)
        .and_then(|v| v.as_sequence_mut())
        .ok_or("config.yml: `ingress` must be a list")?;

    let mut desired = serde_yaml::Mapping::new();
    desired.insert("hostname".into(), hostname.into());
    desired.insert("service".into(), service.into());
    let desired = serde_yaml::Value::Mapping(desired);

    if let Some(existing) = rules.iter_mut().find(|r| is_rule_for(r, hostname)) {
        if existing.get("service").and_then(|s| s.as_str()) == Some(service) {
            return Ok(false);
        }
        *existing = desired;
        return Ok(true);
    }

    match rules.iter().position(|r| r.get("hostname").is_none()) {
        Some(catch_all) => rules.insert(catch_all, desired),
        None => {
            rules.push(desired);
            let mut catch_all = serde_yaml::Mapping::new();
            catch_all.insert("service".into(), "http_status:404".into());
            rules.push(serde_yaml::Value::Mapping(catch_all));
        }
    }
    Ok(true)
}

pub(crate) fn remove_ingress_rule(
    doc: &mut serde_yaml::Value,
    hostname: &str,
) -> Result<bool, String> {
    let map = doc
        .as_mapping_mut()
        .ok_or("config.yml: top level must be a mapping")?;
    let key = serde_yaml::Value::from("ingress");
    let Some(rules) = map.get_mut(&key).and_then(|v| v.as_sequence_mut()) else {
        return Ok(false);
    };
    let Some(pos) = rules.iter().position(|r| is_rule_for(r, hostname)) else {
        return Ok(false);
    };
    rules.remove(pos);
    Ok(true)
}

/// `systemctl --user` needs XDG_RUNTIME_DIR (and, on non-standard setups,
/// DBUS_SESSION_BUS_ADDRESS) to reach the user manager; the rpi-agent unit sets
/// neither. Compute the variables to add to the restart command when the
/// agent's own environment lacks a non-empty XDG_RUNTIME_DIR.
pub(crate) fn restart_extra_env(current: Option<&str>, uid: u32) -> Vec<(&'static str, String)> {
    match current {
        Some(v) if !v.is_empty() => Vec::new(),
        _ => vec![
            ("XDG_RUNTIME_DIR", format!("/run/user/{uid}")),
            (
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path=/run/user/{uid}/bus"),
            ),
        ],
    }
}

#[cfg(unix)]
pub(crate) fn current_uid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

#[cfg(not(unix))]
pub(crate) fn current_uid() -> u32 {
    0
}

fn apply_restart_env(cmd: &mut Command) {
    let current = std::env::var("XDG_RUNTIME_DIR").ok();
    for (k, v) in restart_extra_env(current.as_deref(), current_uid()) {
        cmd.env(k, v);
    }
}

/// Locally-managed cloudflared (§11): edits config.yml, creates the DNS
/// route, restarts the unit without sudo — and only when the config changed.
pub struct CloudflaredIngress {
    config_path: PathBuf,
    tunnel_id: String,
    zone: String,
    restart: Vec<String>,
    cf: Arc<dyn CloudflareApi>,
    /// Serializes read-modify-write cycles of `config.yml`: deploys of
    /// different projects reach the route stage concurrently.
    lock: tokio::sync::Mutex<()>,
}

impl CloudflaredIngress {
    pub fn new(
        config_path: PathBuf,
        tunnel_id: String,
        zone: String,
        restart: Vec<String>,
        cf: Arc<dyn CloudflareApi>,
    ) -> Arc<CloudflaredIngress> {
        Arc::new(CloudflaredIngress {
            config_path,
            tunnel_id,
            zone,
            restart,
            cf,
            lock: tokio::sync::Mutex::new(()),
        })
    }
}

#[async_trait]
impl Ingress for CloudflaredIngress {
    async fn check(&self, hostnames: &[String], host_port: u16) -> Result<(), DomainError> {
        let (_, doc) = self.read_config().await?;
        let service = service_url(host_port);
        for hostname in hostnames {
            if !in_zone(hostname, &self.zone) {
                return Err(DomainError::Invalid(format!(
                    "hostname '{hostname}' is outside the agent's Cloudflare zone '{}'",
                    self.zone
                )));
            }
            check_rule(&doc, hostname, &service)?;
            if let Some(record) = self.cf.find_dns_record(&self.zone, hostname).await? {
                if !record.points_at(&self.tunnel_id) {
                    return Err(crate::cloudflare::foreign_record(hostname, &record));
                }
            }
        }
        Ok(())
    }

    async fn sync(
        &self,
        plan: RoutePlan,
        log: Arc<dyn LogSink>,
    ) -> Result<SyncReport, DomainError> {
        let _guard = self.lock.lock().await;
        let foreign = self
            .apply(&plan.hostnames, &plan.dropped, plan.host_port, &log)
            .await?;
        let mut report = SyncReport {
            outcome: IngressOutcome::Applied,
            released: Vec::new(),
            warnings: Vec::new(),
        };
        // The new version is live and a dropped name already answers 404, so
        // a failed DNS cleanup is a warning; the claim stays for a retry.
        for claim in &plan.dropped {
            if foreign.contains(&claim.hostname) {
                report.released.push(claim.hostname.clone());
                continue;
            }
            match self.delete_dns(&claim.hostname, &log).await {
                Ok(()) => report.released.push(claim.hostname.clone()),
                Err(err) => report.warnings.push(format!(
                    "the DNS record of dropped hostname {} was not removed ({err}); the next deploy retries",
                    claim.hostname
                )),
            }
        }
        Ok(report)
    }

    async fn remove(
        &self,
        claims: &[HostnameClaim],
        host_port: u16,
        log: Arc<dyn LogSink>,
    ) -> Result<(), DomainError> {
        let _guard = self.lock.lock().await;
        let foreign = self.apply(&[], claims, host_port, &log).await?;
        for claim in claims.iter().filter(|c| !foreign.contains(&c.hostname)) {
            self.delete_dns(&claim.hostname, &log).await?;
        }
        Ok(())
    }
}

fn service_url(host_port: u16) -> String {
    format!("http://127.0.0.1:{host_port}")
}

fn in_zone(hostname: &str, zone: &str) -> bool {
    let zone = zone.to_ascii_lowercase();
    hostname == zone || hostname.ends_with(&format!(".{zone}"))
}

impl CloudflaredIngress {
    /// The file's text (kept verbatim for rollback) and its parsed form.
    async fn read_config(&self) -> Result<(String, serde_yaml::Value), DomainError> {
        let text = tokio::fs::read_to_string(&self.config_path)
            .await
            .map_err(|e| {
                ingress_err(format!(
                    "cannot read {}: {e}; bootstrap the tunnel first (see README.md, section 'Cloudflare Tunnel')",
                    self.config_path.display()
                ))
            })?;
        let doc = serde_yaml::from_str(&text).map_err(ingress_err)?;
        Ok((text, doc))
    }

    /// Rewrites `config.yml` for all names at once, ensures DNS for the new
    /// ones and restarts cloudflared at most once. DNS records of `dropped`
    /// names are left to the caller, except those of the returned names: this
    /// key never routed them and a rule sends them to somebody else's service,
    /// whose DNS record normally points at this very tunnel. The caller holds
    /// `lock`.
    async fn apply(
        &self,
        hostnames: &[HostnameClaim],
        dropped: &[HostnameClaim],
        host_port: u16,
        log: &Arc<dyn LogSink>,
    ) -> Result<Vec<String>, DomainError> {
        if hostnames.is_empty()
            && !tokio::fs::try_exists(&self.config_path)
                .await
                .unwrap_or(true)
        {
            log.line("ingress: no config.yml found; no rules to remove");
            return Ok(Vec::new());
        }
        let (text, mut doc) = self.read_config().await?;
        let service = service_url(host_port);
        let mut edited = false;
        let mut foreign = Vec::new();

        for claim in dropped {
            let to_other = routed_service(&doc, &claim.hostname).is_some_and(|s| s != service);
            if to_other && !claim.routed {
                log.line(&format!(
                    "ingress: {} is routed by a rule rpi does not own; rule and DNS left in place",
                    claim.hostname
                ));
                foreign.push(claim.hostname.clone());
            } else if remove_ingress_rule(&mut doc, &claim.hostname).map_err(ingress_err)? {
                log.line(&format!("ingress: removing route for {}", claim.hostname));
                edited = true;
            }
        }
        // A name that was never confirmed as routed gets its DNS and restart
        // even when the rule is already there: an agent killed between the
        // file write and the restart leaves exactly that state behind.
        let mut pending = Vec::new();
        for claim in hostnames {
            let hostname = &claim.hostname;
            if !claim.routed {
                check_rule(&doc, hostname, &service)?;
            }
            let changed = upsert_ingress_rule(&mut doc, hostname, &service).map_err(ingress_err)?;
            edited |= changed;
            if changed || !claim.routed {
                log.line(&format!("ingress: routing {hostname} -> {service}"));
                pending.push(claim);
            } else {
                log.line(&format!("ingress: {hostname} -> {service} already routed"));
            }
        }
        if !edited && pending.is_empty() {
            log.line("ingress: no route changes; cloudflared untouched");
            return Ok(foreign);
        }
        if edited {
            let updated = serde_yaml::to_string(&doc).map_err(ingress_err)?;
            tokio::fs::write(&self.config_path, updated)
                .await
                .map_err(ingress_err)?;
        }
        // On dns/restart failure roll the config back: a persisted change
        // would make the next deploy see "no diff" and never retry (§11).
        if let Err(err) = self.route_dns_and_restart(&pending, log).await {
            if edited {
                if let Err(e) = tokio::fs::write(&self.config_path, &text).await {
                    return Err(restore_failed(err, &self.config_path, e));
                }
            }
            return Err(err);
        }
        Ok(foreign)
    }

    async fn route_dns_and_restart(
        &self,
        pending: &[&HostnameClaim],
        log: &Arc<dyn LogSink>,
    ) -> Result<(), DomainError> {
        for claim in pending {
            let hostname = &claim.hostname;
            self.cf
                .put_tunnel_cname(&self.zone, hostname, &self.tunnel_id, claim.routed)
                .await
                .map_err(|err| match err {
                    DomainError::Conflict(_) => err,
                    err => ingress_err(format!("route dns for {hostname}: {err}")),
                })?;
            log.line(&format!("ingress: DNS record ensured for {hostname}"));
        }

        let (program, args) = self
            .restart
            .split_first()
            .ok_or_else(|| ingress_err("empty cloudflared restart command"))?;
        let mut restart_cmd = Command::new(program);
        restart_cmd.args(args);
        apply_restart_env(&mut restart_cmd);
        tokio::time::timeout(RESTART_TIMEOUT, run_capture(restart_cmd))
            .await
            .map_err(|_| {
                ingress_err(format!(
                    "restart cloudflared: no result after {}s",
                    RESTART_TIMEOUT.as_secs()
                ))
            })?
            .map_err(|e| ingress_err(format!("restart cloudflared: {e}")))?;
        log.line("ingress: cloudflared restarted");
        Ok(())
    }

    async fn delete_dns(&self, hostname: &str, log: &Arc<dyn LogSink>) -> Result<(), DomainError> {
        let ours = self
            .cf
            .delete_tunnel_cname(&self.zone, hostname, &self.tunnel_id)
            .await
            .map_err(|err| ingress_err(format!("delete dns for {hostname}: {err}")))?;
        log.line(&if ours {
            format!("DNS record for {hostname} removed")
        } else {
            format!("DNS record for {hostname} does not point at this tunnel; left in place")
        });
        Ok(())
    }
}

/// No [cloudflared] in agent.toml: deploys succeed, routing is manual.
pub struct DisabledIngress;

impl DisabledIngress {
    pub fn new() -> Arc<DisabledIngress> {
        Arc::new(DisabledIngress)
    }
}

#[async_trait]
impl Ingress for DisabledIngress {
    async fn check(&self, _hostnames: &[String], _host_port: u16) -> Result<(), DomainError> {
        Ok(())
    }

    async fn sync(
        &self,
        plan: RoutePlan,
        log: Arc<dyn LogSink>,
    ) -> Result<SyncReport, DomainError> {
        for claim in &plan.hostnames {
            log.line(&format!(
                "ingress: [cloudflared] is not configured in agent.toml; \
                 route {} -> {} manually",
                claim.hostname,
                service_url(plan.host_port)
            ));
        }
        // A name routed while ingress was enabled still has a rule and a DNS
        // record somewhere, so its claim waits until ingress is back.
        let (kept, released): (Vec<_>, Vec<_>) = plan.dropped.into_iter().partition(|c| c.routed);
        for claim in &kept {
            log.line(&format!(
                "ingress: [cloudflared] is not configured; the route of dropped hostname {} stays until it is",
                claim.hostname
            ));
        }
        Ok(SyncReport {
            outcome: IngressOutcome::Skipped,
            released: released.into_iter().map(|c| c.hostname).collect(),
            warnings: Vec::new(),
        })
    }

    async fn remove(
        &self,
        claims: &[HostnameClaim],
        _host_port: u16,
        log: Arc<dyn LogSink>,
    ) -> Result<(), DomainError> {
        for claim in claims {
            log.line(&format!(
                "ingress: [cloudflared] is not configured; remove DNS/routing for {} manually",
                claim.hostname
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_sink::CollectSink;

    fn doc(yaml: &str) -> serde_yaml::Value {
        serde_yaml::from_str(yaml).unwrap()
    }

    const BASE: &str = "tunnel: home\ncredentials-file: /var/lib/rpi/cloudflared/home.json\ningress:\n  - hostname: old.example.com\n    service: http://127.0.0.1:8001\n  - service: http_status:404\n";

    #[test]
    fn adds_new_rule_before_catch_all() {
        let mut d = doc(BASE);
        let changed =
            upsert_ingress_rule(&mut d, "new.example.com", "http://127.0.0.1:8002").unwrap();
        assert!(changed);
        let rules = d.get("ingress").unwrap().as_sequence().unwrap();
        assert_eq!(rules.len(), 3);
        assert_eq!(
            rules[1].get("hostname").unwrap().as_str(),
            Some("new.example.com")
        );
        assert!(rules[2].get("hostname").is_none(), "catch-all stays last");
    }

    #[test]
    fn same_rule_is_a_noop() {
        let mut d = doc(BASE);
        let changed =
            upsert_ingress_rule(&mut d, "old.example.com", "http://127.0.0.1:8001").unwrap();
        assert!(!changed);
        assert_eq!(d, doc(BASE), "document untouched");
    }

    #[test]
    fn changed_port_replaces_rule_in_place() {
        let mut d = doc(BASE);
        let changed =
            upsert_ingress_rule(&mut d, "old.example.com", "http://127.0.0.1:9000").unwrap();
        assert!(changed);
        let rules = d.get("ingress").unwrap().as_sequence().unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(
            rules[0].get("service").unwrap().as_str(),
            Some("http://127.0.0.1:9000")
        );
    }

    #[test]
    fn missing_ingress_list_and_catch_all_are_created() {
        let mut d = doc("tunnel: home\n");
        let changed =
            upsert_ingress_rule(&mut d, "a.example.com", "http://127.0.0.1:8000").unwrap();
        assert!(changed);
        let rules = d.get("ingress").unwrap().as_sequence().unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(
            rules[1].get("service").unwrap().as_str(),
            Some("http_status:404")
        );
    }

    #[test]
    fn non_mapping_document_is_an_error() {
        let mut d = doc("- just\n- a list\n");
        assert!(upsert_ingress_rule(&mut d, "a.example.com", "x").is_err());
    }

    #[test]
    fn restart_env_added_only_when_missing() {
        let both = vec![
            ("XDG_RUNTIME_DIR", "/run/user/999".to_string()),
            (
                "DBUS_SESSION_BUS_ADDRESS",
                "unix:path=/run/user/999/bus".to_string(),
            ),
        ];
        assert_eq!(restart_extra_env(None, 999), both);
        assert!(restart_extra_env(Some("/run/user/1000"), 999).is_empty());
        assert_eq!(restart_extra_env(Some(""), 999), both);
    }

    use pi_domain::contracts::{DnsRecord, MockCloudflareApi};

    fn claim(hostname: &str, routed: bool) -> HostnameClaim {
        HostnameClaim {
            hostname: hostname.into(),
            routed,
        }
    }

    fn plan(hostnames: &[HostnameClaim], dropped: &[HostnameClaim], host_port: u16) -> RoutePlan {
        RoutePlan {
            hostnames: hostnames.to_vec(),
            dropped: dropped.to_vec(),
            host_port,
        }
    }

    /// `config.yml` holding `text`, plus an adapter for zone example.com. The
    /// restart command appends to `restarts`, so tests can count restarts.
    struct Fixture {
        dir: tempfile::TempDir,
        ingress: Arc<CloudflaredIngress>,
    }

    impl Fixture {
        fn new(text: &str, cf: MockCloudflareApi) -> Fixture {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("config.yml"), text).unwrap();
            let marker = dir.path().join("restarts");
            #[cfg(unix)]
            let restart = vec![
                "sh".into(),
                "-c".into(),
                format!("echo x >> '{}'", marker.display()),
            ];
            #[cfg(not(unix))]
            let restart = vec![
                "cmd".into(),
                "/C".into(),
                "echo".into(),
                format!("x>>{}", marker.display()),
            ];
            Fixture::with_restart(dir, cf, restart)
        }

        fn with_restart(
            dir: tempfile::TempDir,
            cf: MockCloudflareApi,
            restart: Vec<String>,
        ) -> Fixture {
            let ingress = CloudflaredIngress::new(
                dir.path().join("config.yml"),
                "tid".into(),
                "example.com".into(),
                restart,
                Arc::new(cf),
            );
            Fixture { dir, ingress }
        }

        fn config(&self) -> String {
            std::fs::read_to_string(self.dir.path().join("config.yml")).unwrap()
        }

        fn restarts(&self) -> usize {
            std::fs::read_to_string(self.dir.path().join("restarts"))
                .map(|t| t.lines().count())
                .unwrap_or(0)
        }
    }

    #[tokio::test]
    async fn missing_config_file_gives_actionable_error() {
        let f = Fixture::with_restart(
            tempfile::tempdir().unwrap(),
            MockCloudflareApi::new(),
            vec!["whatever".into()],
        );
        let names = [claim("a.example.com", false)];
        let sync = f.ingress.sync(plan(&names, &[], 8000), CollectSink::new());
        for err in [
            sync.await.unwrap_err(),
            f.ingress
                .check(&["a.example.com".into()], 8000)
                .await
                .unwrap_err(),
        ] {
            assert!(
                matches!(&err, DomainError::Ingress(m) if m.contains("config.yml")),
                "got: {err}"
            );
        }
    }

    #[tokio::test]
    async fn no_diff_skips_dns_and_restart_entirely() {
        // the cf mock has no expectations set, so any call would panic
        let f = Fixture::new(BASE, MockCloudflareApi::new());
        let report = f
            .ingress
            .sync(
                plan(&[claim("old.example.com", true)], &[], 8001),
                CollectSink::new(),
            )
            .await
            .unwrap();
        assert_eq!(report.outcome, IngressOutcome::Applied);
        assert_eq!(f.config(), BASE, "file untouched");
        assert_eq!(f.restarts(), 0);
    }

    #[tokio::test]
    async fn several_names_and_a_dropped_one_take_one_restart() {
        let mut cf = MockCloudflareApi::new();
        cf.expect_put_tunnel_cname()
            .withf(|zone, name, tid, retarget| {
                zone == "example.com"
                    && ["a.example.com", "b.example.com"].contains(&name)
                    && tid == "tid"
                    && !retarget
            })
            .times(2)
            .returning(|_, _, _, _| Ok(()));
        cf.expect_delete_tunnel_cname()
            .withf(|zone, name, tid| {
                zone == "example.com" && name == "old.example.com" && tid == "tid"
            })
            .times(1)
            .returning(|_, _, _| Ok(true));
        let f = Fixture::new(BASE, cf);
        let report = f
            .ingress
            .sync(
                plan(
                    &[claim("a.example.com", false), claim("b.example.com", false)],
                    &[claim("old.example.com", true)],
                    8001,
                ),
                CollectSink::new(),
            )
            .await
            .unwrap();
        assert_eq!(report.released, ["old.example.com"]);
        assert!(report.warnings.is_empty());
        assert_eq!(f.restarts(), 1);
        let d = doc(&f.config());
        assert_eq!(
            routed_service(&d, "a.example.com"),
            Some("http://127.0.0.1:8001")
        );
        assert_eq!(
            routed_service(&d, "b.example.com"),
            Some("http://127.0.0.1:8001")
        );
        assert_eq!(routed_service(&d, "old.example.com"), None);
        let rules = d.get("ingress").unwrap().as_sequence().unwrap();
        assert!(rules.last().unwrap().get("hostname").is_none());
    }

    #[tokio::test]
    async fn an_unconfirmed_name_is_finished_even_without_a_diff() {
        let mut cf = MockCloudflareApi::new();
        cf.expect_put_tunnel_cname()
            .times(1)
            .returning(|_, _, _, _| Ok(()));
        let f = Fixture::new(BASE, cf);
        f.ingress
            .sync(
                plan(&[claim("old.example.com", false)], &[], 8001),
                CollectSink::new(),
            )
            .await
            .unwrap();
        assert_eq!(f.restarts(), 1);
    }

    #[tokio::test]
    async fn failed_dns_cleanup_is_a_warning_and_keeps_the_claim() {
        let mut cf = MockCloudflareApi::new();
        cf.expect_delete_tunnel_cname()
            .returning(|_, _, _| Err(DomainError::Ingress("boom".into())));
        let f = Fixture::new(BASE, cf);
        let report = f
            .ingress
            .sync(
                plan(&[], &[claim("old.example.com", true)], 8001),
                CollectSink::new(),
            )
            .await
            .unwrap();
        assert!(report.released.is_empty());
        assert!(report.warnings[0].contains("old.example.com"));
        assert!(!f.config().contains("old.example.com"), "rule is gone");
    }

    #[tokio::test]
    async fn failed_dns_restores_config_so_redeploy_retries() {
        let mut cf = MockCloudflareApi::new();
        cf.expect_put_tunnel_cname()
            .times(2)
            .returning(|_, _, _, _| Err(DomainError::Ingress("boom".into())));
        let f = Fixture::new(BASE, cf);
        // The rollback also brings back the dropped name's rule; a retry
        // diffs again and re-attempts dns instead of silently passing.
        for _ in 0..2 {
            let err = f
                .ingress
                .sync(
                    plan(
                        &[claim("new.example.com", false)],
                        &[claim("old.example.com", true)],
                        8002,
                    ),
                    CollectSink::new(),
                )
                .await
                .unwrap_err();
            assert!(matches!(err, DomainError::Ingress(_)));
            assert_eq!(f.config(), BASE, "config restored after failure");
        }
    }

    #[tokio::test]
    async fn check_rejects_foreign_rules_records_and_zones() {
        let names = |n: &str| vec![n.to_string()];
        let mut cf = MockCloudflareApi::new();
        cf.expect_find_dns_record().returning(|_, name| {
            let record = |kind: &str, content: &str| {
                Some(DnsRecord {
                    id: "r".into(),
                    kind: kind.into(),
                    content: content.into(),
                })
            };
            Ok(match name {
                "a-record.example.com" => record("A", "203.0.113.7"),
                "elsewhere.example.com" => record("CNAME", "other.cfargotunnel.com"),
                "mine.example.com" => record("CNAME", "tid.cfargotunnel.com"),
                _ => None,
            })
        });
        let f = Fixture::new(BASE, cf);

        for ok in ["free.example.com", "mine.example.com", "example.com"] {
            f.ingress.check(&names(ok), 8001).await.unwrap();
        }
        // a rule that already points at this project's own port is adopted
        f.ingress
            .check(&names("old.example.com"), 8001)
            .await
            .unwrap();
        for (bad, needle) in [
            ("old.example.com", "http://127.0.0.1:8001"),
            ("a-record.example.com", "203.0.113.7"),
            ("elsewhere.example.com", "other.cfargotunnel.com"),
        ] {
            let err = f.ingress.check(&names(bad), 8002).await.unwrap_err();
            assert!(
                matches!(&err, DomainError::Conflict(m) if m.contains(bad) && m.contains(needle)),
                "{bad}: got: {err}"
            );
        }
        for outside in ["a.other.com", "notexample.com"] {
            let err = f.ingress.check(&names(outside), 8002).await.unwrap_err();
            assert!(matches!(err, DomainError::Invalid(_)), "{outside}: {err}");
        }
        assert_eq!(f.config(), BASE, "check changes nothing");
    }

    #[tokio::test]
    async fn sync_never_takes_over_a_foreign_rule_but_moves_its_own() {
        let mut cf = MockCloudflareApi::new();
        cf.expect_put_tunnel_cname()
            .withf(|_, _, _, retarget| *retarget)
            .times(1)
            .returning(|_, _, _, _| Ok(()));
        let f = Fixture::new(BASE, cf);
        let sync = |routed| {
            f.ingress.sync(
                plan(&[claim("old.example.com", routed)], &[], 9000),
                CollectSink::new(),
            )
        };
        let err = sync(false).await.unwrap_err();
        assert!(matches!(err, DomainError::Conflict(_)), "got: {err}");
        assert_eq!(f.config(), BASE);
        sync(true).await.unwrap();
        assert!(f.config().contains("http://127.0.0.1:9000"));
    }

    #[tokio::test]
    async fn concurrent_syncs_keep_each_others_rules() {
        let mut cf = MockCloudflareApi::new();
        cf.expect_put_tunnel_cname().returning(|_, _, _, _| Ok(()));
        let f = Fixture::new(BASE, cf);
        let (one, two) = (
            [claim("a.example.com", false)],
            [claim("b.example.com", false)],
        );
        let (a, b) = tokio::join!(
            f.ingress.sync(plan(&one, &[], 8002), CollectSink::new()),
            f.ingress.sync(plan(&two, &[], 8003), CollectSink::new()),
        );
        a.unwrap();
        b.unwrap();
        let config = f.config();
        assert!(config.contains("a.example.com") && config.contains("b.example.com"));
    }

    #[tokio::test]
    async fn remove_drops_every_claim_with_one_restart() {
        let mut cf = MockCloudflareApi::new();
        cf.expect_delete_tunnel_cname()
            .times(3)
            .returning(|_, name, _| Ok(name != "elsewhere.example.com"));
        let text = BASE.replace(
            "  - service: http_status:404\n",
            "  - hostname: foreign.example.com\n    service: http://127.0.0.1:1234\n  - service: http_status:404\n",
        );
        let f = Fixture::new(&text, cf);
        let log = CollectSink::new();
        f.ingress
            .remove(
                &[
                    claim("old.example.com", true),
                    claim("missing.example.com", true),
                    claim("elsewhere.example.com", true),
                    claim("foreign.example.com", false),
                ],
                8001,
                log.clone(),
            )
            .await
            .unwrap();
        assert_eq!(f.restarts(), 1);
        assert!(!f.config().contains("old.example.com"));
        assert!(
            f.config().contains("foreign.example.com"),
            "a rule this key never routed is not its to delete"
        );
        assert!(log
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.contains("elsewhere.example.com") && l.contains("left in place")));
    }

    /// A deploy rejected because of a hand-written rule leaves an unrouted
    /// claim behind. Letting go of it must not take that service offline.
    #[tokio::test]
    async fn letting_go_of_a_never_routed_name_spares_the_foreign_service() {
        // the cf mock has no expectations set, so deleting DNS would panic
        let f = Fixture::new(BASE, MockCloudflareApi::new());
        let claims = [claim("old.example.com", false)];
        let report = f
            .ingress
            .sync(plan(&[], &claims, 9000), CollectSink::new())
            .await
            .unwrap();
        assert_eq!(report.released, ["old.example.com"]);
        f.ingress
            .remove(&claims, 9000, CollectSink::new())
            .await
            .unwrap();
        assert_eq!(f.config(), BASE);
        assert_eq!(f.restarts(), 0);
    }

    #[tokio::test]
    async fn remove_without_matching_rule_still_deletes_dns() {
        let mut cf = MockCloudflareApi::new();
        cf.expect_delete_tunnel_cname()
            .times(1)
            .returning(|_, _, _| Ok(true));
        let f = Fixture::new(BASE, cf);
        f.ingress
            .remove(
                &[claim("missing.example.com", true)],
                8001,
                CollectSink::new(),
            )
            .await
            .unwrap();
        assert_eq!(f.config(), BASE, "config untouched since no rule matched");
        assert_eq!(f.restarts(), 0);
    }

    #[tokio::test]
    async fn disabled_ingress_reports_skipped_and_keeps_routed_leftovers() {
        let report = DisabledIngress::new()
            .sync(
                plan(
                    &[claim("a.example.com", false)],
                    &[
                        claim("was.example.com", true),
                        claim("never.example.com", false),
                    ],
                    8000,
                ),
                CollectSink::new(),
            )
            .await
            .unwrap();
        assert_eq!(report.outcome, IngressOutcome::Skipped);
        assert_eq!(report.released, ["never.example.com"]);
    }
}
