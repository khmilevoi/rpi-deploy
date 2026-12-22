use async_trait::async_trait;
use base64::Engine as _;
use pi_domain::contracts::{CloudflareApi, DnsRecord, TunnelCreds};
use pi_domain::error::DomainError;
use rand::RngCore;

const API: &str = "https://api.cloudflare.com/client/v4";

fn api_err(msg: impl std::fmt::Display) -> DomainError {
    DomainError::Ingress(format!("cloudflare api: {msg}"))
}

/// The credentials file a locally-managed tunnel reads at runtime (no cert.pem).
pub fn credentials_json(creds: &TunnelCreds) -> String {
    serde_json::json!({
        "AccountTag": creds.account_tag,
        "TunnelID": creds.tunnel_id,
        "TunnelName": creds.tunnel_name,
        "TunnelSecret": creds.tunnel_secret,
    })
    .to_string()
}

/// 32 random bytes, base64-standard — the tunnel secret shared with create.
pub fn new_tunnel_secret() -> String {
    let mut buf = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut buf);
    base64::engine::general_purpose::STANDARD.encode(buf)
}

pub struct HttpCloudflare {
    token: String,
    account_id: Option<String>,
    client: reqwest::Client,
    base: String,
}

impl HttpCloudflare {
    pub fn new(token: String, account_id: Option<String>) -> HttpCloudflare {
        HttpCloudflare {
            token,
            account_id,
            // The ingress adapter holds a lock across these calls, so one that
            // never answers must not block every other project's deploy.
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .unwrap_or_default(),
            base: API.to_string(),
        }
    }

    /// The account id to operate under: the configured one, else derived from
    /// the token via GET /accounts (first account). Errors if the token has no
    /// listable account.
    async fn resolve_account_id(&self) -> Result<String, DomainError> {
        if let Some(id) = &self.account_id {
            return Ok(id.clone());
        }
        let v: serde_json::Value = self
            .client
            .get(format!("{}/accounts", self.base))
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(api_err)?
            .error_for_status()
            .map_err(api_err)?
            .json()
            .await
            .map_err(api_err)?;
        v["result"][0]["id"]
            .as_str()
            .map(String::from)
            .ok_or_else(|| {
                api_err("no account found for this API token (needs the Account:Cloudflare Tunnel:Edit scope)")
            })
    }
}

#[async_trait]
impl CloudflareApi for HttpCloudflare {
    async fn zone_id(&self, zone: &str) -> Result<String, DomainError> {
        let v: serde_json::Value = self
            .client
            .get(format!("{}/zones?name={zone}", self.base))
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(api_err)?
            .error_for_status()
            .map_err(api_err)?
            .json()
            .await
            .map_err(api_err)?;
        v["result"][0]["id"]
            .as_str()
            .map(String::from)
            .ok_or_else(|| api_err(format!("zone {zone} not found")))
    }

    async fn find_or_create_tunnel(&self, name: &str) -> Result<TunnelCreds, DomainError> {
        let account = self.resolve_account_id().await?;
        // adopt existing by name
        let list: serde_json::Value = self
            .client
            .get(format!(
                "{}/accounts/{account}/cfd_tunnel?name={name}&is_deleted=false",
                self.base
            ))
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(api_err)?
            .error_for_status()
            .map_err(api_err)?
            .json()
            .await
            .map_err(api_err)?;
        if let Some(id) = list["result"][0]["id"].as_str() {
            // Existing tunnel: we cannot recover its secret, so the caller must
            // already hold creds. Signal adoption with an empty secret.
            return Ok(TunnelCreds {
                account_tag: account,
                tunnel_id: id.to_string(),
                tunnel_name: name.to_string(),
                tunnel_secret: String::new(),
            });
        }
        let secret = new_tunnel_secret();
        let created: serde_json::Value = self
            .client
            .post(format!("{}/accounts/{account}/cfd_tunnel", self.base))
            .bearer_auth(&self.token)
            .json(&serde_json::json!({ "name": name, "tunnel_secret": secret }))
            .send()
            .await
            .map_err(api_err)?
            .error_for_status()
            .map_err(api_err)?
            .json()
            .await
            .map_err(api_err)?;
        let id = created["result"]["id"]
            .as_str()
            .ok_or_else(|| api_err("create tunnel: no id in response"))?;
        Ok(TunnelCreds {
            account_tag: account,
            tunnel_id: id.to_string(),
            tunnel_name: name.to_string(),
            tunnel_secret: secret,
        })
    }

    async fn find_dns_record(
        &self,
        zone: &str,
        name: &str,
    ) -> Result<Option<DnsRecord>, DomainError> {
        let zid = self.zone_id(zone).await?;
        self.address_record(&zid, name).await
    }

    async fn put_tunnel_cname(
        &self,
        zone: &str,
        name: &str,
        tunnel_id: &str,
        allow_retarget: bool,
    ) -> Result<(), DomainError> {
        let zid = self.zone_id(zone).await?;
        let content = format!("{tunnel_id}.cfargotunnel.com");
        let body = serde_json::json!({
            "type": "CNAME", "name": name, "content": content, "proxied": true
        });
        let req = match self.address_record(&zid, name).await? {
            Some(r) if r.points_at(tunnel_id) || (allow_retarget && r.is_tunnel()) => self
                .client
                .put(format!("{}/zones/{zid}/dns_records/{}", self.base, r.id)),
            Some(r) => return Err(foreign_record(name, &r)),
            None => self
                .client
                .post(format!("{}/zones/{zid}/dns_records", self.base)),
        };
        req.bearer_auth(&self.token)
            .json(&body)
            .send()
            .await
            .map_err(api_err)?
            .error_for_status()
            .map_err(api_err)?;
        Ok(())
    }

    async fn delete_tunnel_cname(
        &self,
        zone: &str,
        name: &str,
        tunnel_id: &str,
    ) -> Result<bool, DomainError> {
        let zid = self.zone_id(zone).await?;
        let Some(record) = self.address_record(&zid, name).await? else {
            return Ok(true); // already absent
        };
        if !record.points_at(tunnel_id) {
            return Ok(false);
        }
        self.client
            .delete(format!(
                "{}/zones/{zid}/dns_records/{}",
                self.base, record.id
            ))
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(api_err)?
            .error_for_status()
            .map_err(api_err)?;
        Ok(true)
    }
}

impl HttpCloudflare {
    /// The A, AAAA or CNAME record occupying `name`. Other types (TXT, MX)
    /// do not route traffic and may coexist, so they are ignored.
    async fn address_record(
        &self,
        zone_id: &str,
        name: &str,
    ) -> Result<Option<DnsRecord>, DomainError> {
        let found: serde_json::Value = self
            .client
            .get(format!(
                "{}/zones/{zone_id}/dns_records?name={name}",
                self.base
            ))
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(api_err)?
            .error_for_status()
            .map_err(api_err)?
            .json()
            .await
            .map_err(api_err)?;
        let field = |r: &serde_json::Value, key: &str| r[key].as_str().unwrap_or("").to_string();
        Ok(found["result"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|r| matches!(r["type"].as_str(), Some("A" | "AAAA" | "CNAME")))
            .map(|r| DnsRecord {
                id: field(r, "id"),
                kind: field(r, "type"),
                content: field(r, "content"),
            }))
    }
}

/// The one wording for "this name already belongs to somebody else in DNS".
pub(crate) fn foreign_record(name: &str, record: &DnsRecord) -> DomainError {
    DomainError::Conflict(format!(
        "hostname '{name}' already has a DNS record that rpi does not own: {} -> {}; delete it in Cloudflare or use another hostname",
        record.kind, record.content
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_json_has_the_four_fields() {
        let creds = TunnelCreds {
            account_tag: "acc".into(),
            tunnel_id: "tid".into(),
            tunnel_name: "myboard".into(),
            tunnel_secret: "c2VjcmV0".into(),
        };
        let v: serde_json::Value = serde_json::from_str(&credentials_json(&creds)).unwrap();
        assert_eq!(v["AccountTag"], "acc");
        assert_eq!(v["TunnelID"], "tid");
        assert_eq!(v["TunnelName"], "myboard");
        assert_eq!(v["TunnelSecret"], "c2VjcmV0");
    }

    #[test]
    fn tunnel_secret_is_32_bytes_base64() {
        let s = new_tunnel_secret();
        let raw = base64::engine::general_purpose::STANDARD.decode(s).unwrap();
        assert_eq!(raw.len(), 32);
    }

    type Seen = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

    /// Minimal Cloudflare stub: answers the zone lookup and returns `records`
    /// for any record query, logging the method of every request.
    async fn stub(records: serde_json::Value) -> (HttpCloudflare, Seen) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Seen::default();
        let log = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut conn, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let n = conn.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                let line = head.lines().next().unwrap_or("").to_string();
                let result = if line.contains("/dns_records") {
                    log.lock()
                        .unwrap()
                        .push(line.split(' ').next().unwrap_or("").to_string());
                    records.clone()
                } else {
                    serde_json::json!([{ "id": "zid" }])
                };
                let body = serde_json::json!({ "result": result }).to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = conn.write_all(resp.as_bytes()).await;
            }
        });
        let mut cf = HttpCloudflare::new("t".into(), None);
        cf.base = base;
        (cf, seen)
    }

    fn record(kind: &str, content: &str) -> serde_json::Value {
        serde_json::json!([
            { "id": "txt", "type": "TXT", "content": "unrelated" },
            { "id": "rid", "type": kind, "content": content }
        ])
    }

    #[tokio::test]
    async fn put_creates_updates_own_and_refuses_foreign_records() {
        let (cf, seen) = stub(serde_json::json!([])).await;
        cf.put_tunnel_cname("x", "a.x", "tid", false).await.unwrap();
        assert_eq!(*seen.lock().unwrap(), ["GET", "POST"]);

        let (cf, seen) = stub(record("CNAME", "tid.cfargotunnel.com")).await;
        cf.put_tunnel_cname("x", "a.x", "tid", false).await.unwrap();
        assert_eq!(*seen.lock().unwrap(), ["GET", "PUT"]);

        for (kind, content) in [("A", "203.0.113.7"), ("CNAME", "site.example.net")] {
            let (cf, seen) = stub(record(kind, content)).await;
            // allow_retarget never extends to a record that is not a tunnel
            let err = cf
                .put_tunnel_cname("x", "a.x", "tid", true)
                .await
                .unwrap_err();
            assert!(
                matches!(&err, DomainError::Conflict(m) if m.contains(content)),
                "got: {err}"
            );
            assert_eq!(*seen.lock().unwrap(), ["GET"], "nothing written");
        }
    }

    #[tokio::test]
    async fn another_tunnels_record_is_rewritten_only_when_allowed() {
        let (cf, _) = stub(record("CNAME", "old.cfargotunnel.com")).await;
        assert!(cf.put_tunnel_cname("x", "a.x", "tid", false).await.is_err());
        cf.put_tunnel_cname("x", "a.x", "tid", true).await.unwrap();
    }

    #[tokio::test]
    async fn delete_touches_only_this_tunnels_record() {
        let (cf, seen) = stub(record("CNAME", "tid.cfargotunnel.com")).await;
        assert!(cf.delete_tunnel_cname("x", "a.x", "tid").await.unwrap());
        assert_eq!(*seen.lock().unwrap(), ["GET", "DELETE"]);

        let (cf, seen) = stub(record("CNAME", "other.cfargotunnel.com")).await;
        assert!(!cf.delete_tunnel_cname("x", "a.x", "tid").await.unwrap());
        assert_eq!(*seen.lock().unwrap(), ["GET"]);

        let (cf, _) = stub(serde_json::json!([])).await;
        assert!(cf.delete_tunnel_cname("x", "a.x", "tid").await.unwrap());
    }
}
