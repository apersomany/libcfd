//! Tunnel state for the live tests.
//!
//! State lives outside the checkout, in `$LIBCFD_LIVE_STATE` or else
//! `$XDG_CACHE_HOME/libcfd/live` (`~/.cache/libcfd/live`), so every checkout
//! and worktree shares one quick tunnel and one lock. The directory holds
//! real secrets and is created owner-only.
//!
//! - `quick_tunnel.json`: the cached quick tunnel, reused until the edge
//!   rejects it or it has been idle for ten minutes. Set
//!   `LIBCFD_LIVE_FRESH=1` to replace it once per run.
//! - `quick_tunnel_last_connected`: when the cached tunnel last connected.
//! - `quick_tunnel_cooldown`: written when the quick tunnel API rate-limits
//!   us, so later tests fail fast instead of asking again.
//! - `named_tunnel.json`: the `NAMED_TUNNEL_TOKEN` tunnel, written as a
//!   credentials file so the file-loader path is exercised.
//! - `.live.lock`: held for every tunnel run, so concurrent test processes
//!   never create or register the same tunnel twice.
//!
//! Secrets are never printed or logged: only hostnames are traced.

use std::io;
use std::path::{Path, PathBuf};
#[cfg(feature = "quick-tunnel")]
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(feature = "quick-tunnel")]
use libcfd::{QuickTunnel, QuickTunnelOptions, create_quick_tunnel};

#[cfg(feature = "quick-tunnel")]
use super::{DNS_WAIT, POLL_INTERVAL};

/// How long a quick tunnel may go without a connection before the cache
/// treats it as deleted. The edge reports deleted quick tunnels with a
/// retryable error, so waiting for a rejection is not enough.
#[cfg(feature = "quick-tunnel")]
const QUICK_TUNNEL_IDLE_LIMIT: Duration = Duration::from_secs(10 * 60);

/// How long to stop creating quick tunnels after the API rate-limits us.
#[cfg(feature = "quick-tunnel")]
const RATE_LIMIT_COOLDOWN: Duration = Duration::from_secs(15 * 60);

fn state_directory() -> PathBuf {
    if let Some(directory) = std::env::var_os("LIBCFD_LIVE_STATE") {
        return PathBuf::from(directory);
    }
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .expect("set LIBCFD_LIVE_STATE, XDG_CACHE_HOME or HOME for the live-test state");
    cache.join("libcfd").join("live")
}

fn state_file(name: &str) -> io::Result<PathBuf> {
    let directory = state_directory();
    std::fs::create_dir_all(&directory)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(directory.join(name))
}

/// An exclusive advisory lock over the live state, held for the duration of
/// a tunnel run so concurrent test processes (or threads) cannot race to
/// create or register tunnels.
pub struct StateLock {
    file: std::fs::File,
}

impl StateLock {
    pub fn acquire() -> io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(state_file(".live.lock")?)?;
        fs2::FileExt::lock_exclusive(&file)?;
        Ok(Self { file })
    }
}

impl Drop for StateLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.file);
    }
}

#[cfg(feature = "quick-tunnel")]
async fn hostname_resolves(hostname: &str) -> bool {
    resolve_host(hostname)
        .await
        .is_ok_and(|ips| !ips.is_empty())
}

/// Resolves a hostname to addresses, trying the system resolver first and
/// falling back to Cloudflare's public DNS-over-HTTPS when the local
/// resolver fails (for example, a broken VPN proxy). Test-only: the library always
/// uses the system resolver.
pub async fn resolve_host(hostname: &str) -> Result<Vec<std::net::IpAddr>, String> {
    if let Ok(addresses) = tokio::net::lookup_host((hostname, 0)).await {
        let ips: Vec<std::net::IpAddr> = addresses.map(|address| address.ip()).collect();
        if !ips.is_empty() {
            return Ok(ips);
        }
    }
    dns_over_https_lookup(hostname).await
}

async fn dns_over_https_lookup(hostname: &str) -> Result<Vec<std::net::IpAddr>, String> {
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let server_name = rustls_pki_types::ServerName::try_from("1.1.1.1".to_string())
        .map_err(|error| format!("invalid doh server name: {error}"))?;
    let mut store = rustls::RootCertStore::empty();
    store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let configuration = rustls::ClientConfig::builder()
        .with_root_certificates(store)
        .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(configuration));
    let tcp = tokio::net::TcpStream::connect((std::net::IpAddr::from([1, 1, 1, 1]), 443))
        .await
        .map_err(|error| format!("doh connect: {error}"))?;
    let mut stream = connector
        .connect(server_name, tcp)
        .await
        .map_err(|error| format!("doh tls: {error}"))?;
    let request = format!(
        "GET /dns-query?name={hostname}&type=A HTTP/1.1\r\nHost: 1.1.1.1\r\n\
         Accept: application/dns-json\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .await
        .map_err(|error| format!("doh write: {error}"))?;
    let mut body = Vec::new();
    stream
        .read_to_end(&mut body)
        .await
        .map_err(|error| format!("doh read: {error}"))?;
    let header_end = body
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| "doh response has no headers".to_string())?;
    let parsed: serde_json::Value = serde_json::from_slice(&body[header_end + 4..])
        .map_err(|error| format!("doh response is not json: {error}"))?;
    let mut ips = Vec::new();
    if let Some(answer) = parsed.get("Answer").and_then(|answer| answer.as_array()) {
        for entry in answer {
            if let Some(data) = entry.get("data").and_then(|data| data.as_str())
                && let Ok(ip) = data.parse::<std::net::IpAddr>()
            {
                ips.push(ip);
            }
        }
    }
    if ips.is_empty() {
        return Err(format!("doh found no addresses for {hostname}"));
    }
    Ok(ips)
}

#[cfg(feature = "quick-tunnel")]
async fn wait_for_resolution(hostname: &str) -> bool {
    let deadline = Instant::now() + DNS_WAIT;
    while Instant::now() < deadline {
        if hostname_resolves(hostname).await {
            return true;
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
    tracing::warn!(%hostname, "hostname still not resolving after {DNS_WAIT:?}");
    false
}

/// Writes bytes through a temporary file followed by an atomic rename, with
/// owner-only permissions on Unix.
fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut temporary_path = path.as_os_str().to_owned();
    temporary_path.push(".tmp");
    std::fs::write(&temporary_path, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&temporary_path, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&temporary_path, path)
}

#[cfg(feature = "quick-tunnel")]
pub struct QuickTunnelSession {
    pub tunnel: QuickTunnel,
    pub cached: bool,
    _lock: StateLock,
}

#[cfg(feature = "quick-tunnel")]
fn quick_tunnel_file() -> PathBuf {
    state_file("quick_tunnel.json").expect("create live-test state directory")
}

#[cfg(feature = "quick-tunnel")]
fn last_connected_file() -> PathBuf {
    state_file("quick_tunnel_last_connected").expect("create live-test state directory")
}

/// Records that the cached quick tunnel connected to the edge just now.
#[cfg(feature = "quick-tunnel")]
pub fn mark_quick_connected() {
    atomic_write(
        &last_connected_file(),
        unix_seconds_now().to_string().as_bytes(),
    )
    .expect("write quick tunnel connection time");
}

#[cfg(feature = "quick-tunnel")]
fn quick_tunnel_idle_too_long() -> bool {
    let last_connected: Option<u64> = std::fs::read_to_string(last_connected_file())
        .ok()
        .and_then(|contents| contents.trim().parse().ok());
    last_connected.is_none_or(|last_connected| {
        unix_seconds_now().saturating_sub(last_connected) > QUICK_TUNNEL_IDLE_LIMIT.as_secs()
    })
}

#[cfg(feature = "quick-tunnel")]
fn cooldown_file() -> PathBuf {
    state_file("quick_tunnel_cooldown").expect("create live-test state directory")
}

#[cfg(feature = "quick-tunnel")]
fn load_quick_tunnel() -> Option<QuickTunnel> {
    let bytes = std::fs::read(quick_tunnel_file()).ok()?;
    let tunnel: QuickTunnel = serde_json::from_slice(&bytes).ok()?;
    if tunnel.tunnel_identifier.is_empty()
        || tunnel.hostname.is_empty()
        || tunnel.account_tag.is_empty()
        || tunnel.tunnel_secret.is_empty()
        || tunnel.tunnel_identifier_bytes().is_err()
    {
        tracing::warn!("cached quick tunnel credentials are incomplete; discarding");
        return None;
    }
    Some(tunnel)
}

#[cfg(feature = "quick-tunnel")]
fn save_quick_tunnel(tunnel: &QuickTunnel) {
    let json = serde_json::to_vec_pretty(tunnel).expect("serialize quick tunnel credentials");
    atomic_write(&quick_tunnel_file(), &json).expect("write quick tunnel credentials");
}

#[cfg(feature = "quick-tunnel")]
fn unix_seconds_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is after 1970")
        .as_secs()
}

/// Seconds left before the quick tunnel API may be asked again.
#[cfg(feature = "quick-tunnel")]
fn cooldown_remaining() -> Option<u64> {
    let until: u64 = std::fs::read_to_string(cooldown_file())
        .ok()?
        .trim()
        .parse()
        .ok()?;
    until
        .checked_sub(unix_seconds_now())
        .filter(|&left| left > 0)
}

#[cfg(feature = "quick-tunnel")]
fn start_cooldown() {
    let until = unix_seconds_now() + RATE_LIMIT_COOLDOWN.as_secs();
    atomic_write(&cooldown_file(), until.to_string().as_bytes())
        .expect("write quick tunnel cooldown");
}

/// Whether this process should discard the cached tunnel: true for the first
/// call only when `LIBCFD_LIVE_FRESH` is set.
#[cfg(feature = "quick-tunnel")]
fn fresh_tunnel_requested() -> bool {
    static REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
    std::env::var_os("LIBCFD_LIVE_FRESH").is_some_and(|value| !value.is_empty() && value != "0")
        && REQUESTED.swap(false, std::sync::atomic::Ordering::SeqCst)
}

/// Returns the cached quick tunnel, or creates and caches one. The cache is
/// trusted until the edge rejects the tunnel or it goes idle.
#[cfg(feature = "quick-tunnel")]
pub async fn quick_tunnel() -> QuickTunnelSession {
    let lock = StateLock::acquire().expect("acquire live state lock");
    if fresh_tunnel_requested() {
        tracing::info!("LIBCFD_LIVE_FRESH is set; replacing the cached quick tunnel");
        invalidate_quick();
    }
    if quick_tunnel_idle_too_long() && load_quick_tunnel().is_some() {
        tracing::info!("cached quick tunnel has been idle too long; replacing it");
        invalidate_quick();
    }
    if let Some(tunnel) = load_quick_tunnel() {
        tracing::info!(hostname = %tunnel.hostname, "reusing cached quick tunnel");
        return QuickTunnelSession {
            tunnel,
            cached: true,
            _lock: lock,
        };
    }
    if let Some(seconds) = cooldown_remaining() {
        panic!(
            "the quick tunnel API rate-limited this machine; not asking again for {seconds}s \
             (delete {} to retry now)",
            cooldown_file().display()
        );
    }
    tracing::info!("no cached quick tunnel; creating one");
    let options = QuickTunnelOptions {
        configure_socket: super::configure_socket(),
        ..QuickTunnelOptions::default()
    };
    let tunnel = match create_quick_tunnel(&options).await {
        Ok(tunnel) => tunnel,
        Err(error) => {
            if matches!(
                error,
                libcfd::Error::Tunnel(libcfd::tunnel::Error::QuickTunnelStatus { status: 429, .. })
            ) {
                start_cooldown();
            }
            panic!("quick tunnel API should create a tunnel: {error}");
        }
    };
    save_quick_tunnel(&tunnel);
    mark_quick_connected();
    let resolves = wait_for_resolution(&tunnel.hostname).await;
    tracing::info!(hostname = %tunnel.hostname, resolves, "created and cached a quick tunnel");
    QuickTunnelSession {
        tunnel,
        cached: false,
        _lock: lock,
    }
}

/// Discards the cached quick tunnel. Call this only when the edge has
/// rejected it: a tunnel that merely could not connect is still valid.
#[cfg(feature = "quick-tunnel")]
pub fn invalidate_quick() {
    std::fs::remove_file(quick_tunnel_file()).ok();
}

#[cfg(feature = "named-tunnel")]
pub fn named_tunnel_from_token() -> libcfd::NamedTunnel {
    let token = std::env::var("NAMED_TUNNEL_TOKEN").unwrap_or_else(|_| {
        panic!(
            "NAMED_TUNNEL_TOKEN is not set; set it securely in the environment, then run \
             nix develop -c cargo test -p libcfd --test live named:: -- \
             --ignored --test-threads=1"
        )
    });
    libcfd::NamedTunnel::from_token(&token).expect("named tunnel token should parse")
}

#[cfg(feature = "named-tunnel")]
pub fn write_named_credentials(tunnel: &libcfd::NamedTunnel) -> PathBuf {
    let path = state_file("named_tunnel.json").expect("create live-test state directory");
    let json = serde_json::to_vec_pretty(tunnel).expect("serialize named tunnel credentials");
    atomic_write(&path, &json).expect("write named tunnel credentials");
    path
}
