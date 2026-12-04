//! Image proxy cache. Remote YTS image URLs are registered under a hash and exposed to the
//! frontend as `http://127.0.0.1:<port>/img/<hash>`; the local server (`stream.rs`) resolves
//! the hash, downloads the image once into `cache/img/<hash>` and serves it from disk.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use bytes::Bytes;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::redirect;
use sha2::{Digest, Sha256};
use url::{Host, Url};

use crate::error::{AppError, AppResult};

const HASH_LEN: usize = 32;
const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;

#[derive(Debug, thiserror::Error)]
pub enum ImageError {
    #[error("unknown image hash")]
    NotFound,
    #[error("image host not allowed: {0}")]
    Forbidden(String),
    #[error("upstream error: {0}")]
    Upstream(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// Hosts allowed for outgoing requests, shared with the redirect policy of the HTTP
/// client so it can be replaced at runtime (when the API base URLs change in Settings).
#[derive(Debug, Clone, Default)]
pub struct HostAllowlist(Arc<RwLock<HashSet<String>>>);

impl HostAllowlist {
    pub fn new(hosts: impl IntoIterator<Item = String>) -> Self {
        let list = Self::default();
        list.set(hosts);
        list
    }

    pub fn set(&self, hosts: impl IntoIterator<Item = String>) {
        let hosts = hosts.into_iter().map(|h| h.to_ascii_lowercase()).collect();
        if let Ok(mut g) = self.0.write() {
            *g = hosts;
        }
    }

    fn contains(&self, host: &str) -> bool {
        self.0
            .read()
            .is_ok_and(|g| g.contains(&host.to_ascii_lowercase()))
    }
}

pub struct ImageStore {
    local_base: String,
    dir: PathBuf,
    allowed_hosts: HostAllowlist,
    registry: RwLock<HashMap<String, String>>,
    http: reqwest::Client,
}

impl ImageStore {
    /// `local_base` is the local server origin, e.g. `http://127.0.0.1:4321`.
    pub fn new(
        dir: PathBuf,
        allowed_hosts: impl IntoIterator<Item = String>,
        local_base: impl Into<String>,
    ) -> AppResult<Self> {
        std::fs::create_dir_all(&dir)?;
        let allowed_hosts = HostAllowlist::new(allowed_hosts);
        let http = restricted_client(
            allowed_hosts.clone(),
            Duration::from_secs(5),
            Duration::from_secs(20),
        )?;
        Ok(Self {
            local_base: local_base.into().trim_end_matches('/').to_owned(),
            dir,
            allowed_hosts,
            registry: RwLock::new(HashMap::new()),
            http,
        })
    }

    /// Extra allowed hosts: those of the API base URLs, which may be local (E2E, mirrors).
    /// Public hosts need no entry (see [`host_allowed`]).
    pub fn default_allowed_hosts(base_urls: &[String]) -> Vec<String> {
        base_urls
            .iter()
            .filter_map(|u| Url::parse(u).ok()?.host_str().map(str::to_owned))
            .collect()
    }

    /// Replaces the allowed image hosts (see [`Self::default_allowed_hosts`]).
    pub fn set_allowed_hosts(&self, hosts: impl IntoIterator<Item = String>) {
        self.allowed_hosts.set(hosts);
    }

    pub fn local_base(&self) -> &str {
        &self.local_base
    }

    /// Registers known `hash → remote URL` pairs (saved in the DB by a previous session).
    pub fn register(&self, pairs: impl IntoIterator<Item = (String, String)>) {
        if let Ok(mut registry) = self.registry.write() {
            registry.extend(pairs);
        }
    }

    /// Remote URL behind a hash registered in this session.
    pub fn remote_url(&self, hash: &str) -> Option<String> {
        self.lookup(hash)
    }

    pub fn hash_of(remote_url: &str) -> String {
        let digest = Sha256::digest(remote_url.as_bytes());
        hex::encode(digest)[..HASH_LEN].to_owned()
    }

    /// Registers a remote URL and returns its local URL. `None` for empty or invalid URLs.
    pub fn local_url(&self, remote_url: Option<&str>) -> Option<String> {
        let remote = remote_url?.trim();
        if remote.is_empty() || Url::parse(remote).is_err() {
            return None;
        }
        let hash = Self::hash_of(remote);
        if let Ok(mut registry) = self.registry.write() {
            registry
                .entry(hash.clone())
                .or_insert_with(|| remote.to_owned());
        }
        Some(format!("{}/img/{hash}", self.local_base))
    }

    fn lookup(&self, hash: &str) -> Option<String> {
        self.registry.read().ok()?.get(hash).cloned()
    }

    /// Returns the image bytes and their content type, downloading them on first use.
    pub async fn get(&self, hash: &str) -> Result<(Bytes, &'static str), ImageError> {
        if hash.len() != HASH_LEN || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ImageError::NotFound);
        }
        let path = self.dir.join(hash);
        match tokio::fs::read(&path).await {
            Ok(data) => {
                let data = Bytes::from(data);
                let mime = sniff_mime(&data);
                return Ok((data, mime));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }

        let remote = self.lookup(hash).ok_or(ImageError::NotFound)?;
        let url = Url::parse(&remote).map_err(|_| ImageError::NotFound)?;
        if !host_allowed(&self.allowed_hosts, &url) {
            return Err(ImageError::Forbidden(
                url.host_str().unwrap_or_default().to_owned(),
            ));
        }

        let data = self.download(url).await?;
        let mime = sniff_mime(&data);
        if !mime.starts_with("image/") {
            return Err(ImageError::Upstream("response is not an image".into()));
        }
        write_atomically(&path, &data).await?;
        Ok((data, mime))
    }

    async fn download(&self, url: Url) -> Result<Bytes, ImageError> {
        let resp = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| ImageError::Upstream(e.to_string()))?;
        if !resp.status().is_success() {
            return Err(ImageError::Upstream(format!("status {}", resp.status())));
        }
        read_capped(resp, MAX_IMAGE_BYTES)
            .await
            .map_err(ImageError::Upstream)
    }
}

/// Reads the body, giving up as soon as it passes `max` bytes (chunked bodies too).
pub async fn read_capped(mut resp: reqwest::Response, max: usize) -> Result<Bytes, String> {
    if resp.content_length().is_some_and(|len| len > max as u64) {
        return Err("response too large".into());
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        if buf.len() + chunk.len() > max {
            return Err("response too large".into());
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf.into())
}

/// Resolves names and keeps only public addresses, and the client connects only to those,
/// so a public-looking name can't reach the local network (DNS rebinding included).
/// Hosts in the allowlist (API base URLs) may resolve to any address.
struct PublicResolver(HostAllowlist);

impl Resolve for PublicResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        let trusted = self.0.contains(&host);
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await?
                .filter(|a| trusted || is_public_ip(&a.ip()))
                .collect();
            if addrs.is_empty() {
                return Err(format!("{host} has no public address").into());
            }
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

/// HTTP client that only follows redirects towards allowed hosts (see [`host_allowed`])
/// and only connects to public addresses (see [`PublicResolver`]).
/// Callers must still check the host of the initial URL with [`host_allowed`].
pub fn restricted_client(
    hosts: HostAllowlist,
    connect_timeout: Duration,
    timeout: Duration,
) -> AppResult<reqwest::Client> {
    let hosts_for_dns = hosts.clone();
    let policy = redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            attempt.error("too many redirects")
        } else if host_allowed(&hosts, attempt.url()) {
            attempt.follow()
        } else {
            let host = attempt.url().host_str().unwrap_or_default().to_owned();
            attempt.error(format!("redirect to disallowed host {host}"))
        }
    });
    reqwest::Client::builder()
        .connect_timeout(connect_timeout)
        .timeout(timeout)
        .redirect(policy)
        .dns_resolver(Arc::new(PublicResolver(hosts_for_dns)))
        .build()
        .map_err(|e| AppError::Internal(format!("http client: {e}")))
}

/// Any public host is allowed (YTS moves its image and torrent domains often); private,
/// loopback and LAN hosts only when they are in `hosts` (the API base URLs), so a bad
/// mirror can't point the app at the local network.
pub fn host_allowed(hosts: &HostAllowlist, url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
        && (url.host_str().is_some_and(|h| hosts.contains(h))
            || url.host().is_some_and(|h| is_public_host(&h)))
}

// Names are also checked after resolution by [`PublicResolver`].
fn is_public_host(host: &Host<&str>) -> bool {
    match host {
        Host::Domain(d) => {
            let d = d.trim_end_matches('.').to_ascii_lowercase();
            d.contains('.')
                && ![
                    ".localhost",
                    ".local",
                    ".lan",
                    ".home",
                    ".internal",
                    ".arpa",
                ]
                .iter()
                .any(|s| d.ends_with(s))
                && d.parse::<IpAddr>().is_err()
        }
        Host::Ipv4(ip) => is_public_ip(&IpAddr::V4(*ip)),
        Host::Ipv6(ip) => is_public_ip(&IpAddr::V6(*ip)),
    }
}

fn is_public_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => match ip.to_ipv4_mapped() {
            Some(v4) => is_public_v4(&v4),
            None => {
                let seg = ip.segments()[0];
                !(ip.is_loopback()
                    || ip.is_unspecified()
                    || (seg & 0xfe00) == 0xfc00 // unique local
                    || (seg & 0xffc0) == 0xfe80) // link local
            }
        },
    }
}

fn is_public_v4(ip: &Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_documentation()
        || a == 0
        || (a == 100 && (64..128).contains(&b)) // CGNAT
        || (a == 198 && (b & 0xfe) == 18)) // benchmarking, 198.18.0.0/15
}

/// Writes to a temporary file and renames it, so concurrent readers never see partial data.
async fn write_atomically(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp-{}-{n}", std::process::id()));
    tokio::fs::write(&tmp, data).await?;
    if let Err(e) = tokio::fs::rename(&tmp, path).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e);
    }
    Ok(())
}

pub fn sniff_mime(data: &[u8]) -> &'static str {
    match data {
        [0xFF, 0xD8, 0xFF, ..] => "image/jpeg",
        [0x89, b'P', b'N', b'G', ..] => "image/png",
        [b'G', b'I', b'F', b'8', ..] => "image/gif",
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => "image/webp",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, ImageStore) {
        let tmp = tempfile::tempdir().unwrap();
        let store = ImageStore::new(
            tmp.path().join("img"),
            ImageStore::default_allowed_hosts(&["https://movies-api.accel.li/api/v2/".into()]),
            "http://127.0.0.1:9/",
        )
        .unwrap();
        (tmp, store)
    }

    #[test]
    fn local_url_registers_and_is_stable() {
        let (_tmp, store) = store();
        let remote = "https://yts.gg/assets/images/movies/x/medium-cover.jpg";
        let local = store.local_url(Some(remote)).unwrap();
        let hash = ImageStore::hash_of(remote);
        assert_eq!(local, format!("http://127.0.0.1:9/img/{hash}"));
        assert_eq!(hash.len(), HASH_LEN);
        assert_eq!(store.lookup(&hash).as_deref(), Some(remote));
        assert_eq!(store.local_url(Some(remote)).unwrap(), local);
        assert_eq!(store.local_url(Some("")), None);
        assert_eq!(store.local_url(Some("not a url")), None);
        assert_eq!(store.local_url(None), None);
    }

    #[test]
    fn allowlist_includes_yts_and_api_hosts() {
        let (_tmp, store) = store();
        let ok = |u: &str| host_allowed(&store.allowed_hosts, &Url::parse(u).unwrap());
        assert!(ok("https://yts.gg/a.jpg"));
        assert!(ok("https://img.yts.gg/a.jpg"));
        // Any public host: YTS keeps changing domains.
        assert!(ok("https://img.yts.pw/a.jpg"));
        assert!(ok("https://8.8.8.8/a.jpg"));
        assert!(ok("https://198.17.255.255/a.jpg"));
        assert!(ok("https://198.20.0.1/a.jpg"));
        assert!(!ok("ftp://yts.gg/a.jpg"));
        for blocked in [
            "http://localhost/a.jpg",
            "http://foo.localhost/a.jpg",
            "http://router/a.jpg",
            "http://nas.local/a.jpg",
            "http://127.0.0.1:8080/a.jpg",
            "http://10.0.0.1/a.jpg",
            "http://192.168.1.1/a.jpg",
            "http://172.16.0.1/a.jpg",
            "http://169.254.169.254/a.jpg",
            "http://100.64.0.1/a.jpg",
            "http://0.0.0.0/a.jpg",
            "http://[::1]/a.jpg",
            "http://[fd00::1]/a.jpg",
            "http://[fe80::1]/a.jpg",
            "http://[::ffff:192.168.1.1]/a.jpg",
            "http://198.18.0.1/a.jpg",
            "http://198.19.255.255/a.jpg",
            "http://[::ffff:198.18.0.1]/a.jpg",
        ] {
            assert!(!ok(blocked), "{blocked}");
        }

        // Local hosts only when they are API base URLs (E2E, local mirrors).
        store.set_allowed_hosts(ImageStore::default_allowed_hosts(&[
            "http://127.0.0.1:4000/api/v2/".into(),
        ]));
        assert!(ok("http://127.0.0.1:4000/a.jpg"));
        assert!(!ok("http://192.168.1.1/a.jpg"));
    }

    #[tokio::test]
    async fn resolver_drops_local_addresses_unless_trusted() {
        let resolve = |trusted: Vec<String>| {
            PublicResolver(HostAllowlist::new(trusted)).resolve("localhost".parse().unwrap())
        };
        assert!(resolve(vec![]).await.is_err());
        assert!(resolve(vec!["localhost".into()])
            .await
            .unwrap()
            .next()
            .is_some());
    }

    #[tokio::test]
    async fn read_capped_stops_at_the_limit() {
        use wiremock::{matchers::path, Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(path("/x"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![0u8; 100]))
            .mount(&server)
            .await;
        let get = || reqwest::get(format!("{}/x", server.uri()));
        assert_eq!(
            read_capped(get().await.unwrap(), 100).await.unwrap().len(),
            100
        );
        assert!(read_capped(get().await.unwrap(), 99).await.is_err());
    }

    #[test]
    fn registry_can_be_restored() {
        let (_tmp, store) = store();
        let remote = "https://yts.gg/a.jpg";
        let hash = ImageStore::hash_of(remote);
        assert_eq!(store.remote_url(&hash), None);
        store.register([(hash.clone(), remote.to_owned())]);
        assert_eq!(store.remote_url(&hash).as_deref(), Some(remote));
    }

    #[test]
    fn sniffs_common_formats() {
        assert_eq!(sniff_mime(&[0xFF, 0xD8, 0xFF, 0xE0]), "image/jpeg");
        assert_eq!(sniff_mime(b"\x89PNG\r\n"), "image/png");
        assert_eq!(sniff_mime(b"RIFF0000WEBPVP8"), "image/webp");
        assert_eq!(sniff_mime(b"<html>"), "application/octet-stream");
    }

    #[tokio::test]
    async fn rejects_malformed_hashes() {
        let (_tmp, store) = store();
        assert!(matches!(
            store.get("../../etc/passwd").await,
            Err(ImageError::NotFound)
        ));
    }
}
