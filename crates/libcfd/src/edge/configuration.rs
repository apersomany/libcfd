//! Remotely managed tunnel configuration pushed by the edge.

use std::sync::{Arc, Mutex};

use serde::Deserialize;

use libcfd_rpc::{CloudflaredHandler, UpdateConfigurationResponse};

/// Tunnel configuration pushed by the edge for remotely managed tunnels.
///
/// Catch-all ingress rules (those without a hostname) are omitted; `hostnames`
/// and `services` have the same length and corresponding indices, so callers
/// can tell an HTTP route from a WebSocket or `tcp://` route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteConfiguration {
    /// Configuration version from the push.
    pub version: i32,
    /// Public hostnames routed to this tunnel.
    pub hostnames: Vec<String>,
    /// Ingress service for each hostname in `hostnames` (for example,
    /// `http://127.0.0.1:8080` or `tcp://127.0.0.1:5432`).
    pub services: Vec<String>,
}

/// `CloudflaredHandler` used by both edge transports: applies configuration
/// pushes and forwards them to the consumer callback.
pub(crate) struct EdgeConfigurationHandler {
    on_configuration: Option<Arc<dyn Fn(RemoteConfiguration) + Send + Sync>>,
    /// The last applied version; held while applying so pushes handled by
    /// concurrent stream tasks apply in version order.
    applied: Mutex<i32>,
}

impl EdgeConfigurationHandler {
    pub(crate) fn new(
        on_configuration: Option<Arc<dyn Fn(RemoteConfiguration) + Send + Sync>>,
    ) -> Self {
        Self {
            on_configuration,
            applied: Mutex::new(-1),
        }
    }
}

impl CloudflaredHandler for EdgeConfigurationHandler {
    fn update_configuration(
        &self,
        version: i32,
        configuration: &[u8],
    ) -> UpdateConfigurationResponse {
        let mut applied = self
            .applied
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Like cloudflared, a version that is not newer than the applied one is ignored.
        if version <= *applied {
            return UpdateConfigurationResponse {
                latest_applied_version: *applied,
                error: String::new(),
            };
        }
        match parse_remote_configuration(version, configuration) {
            Ok(remote) => {
                *applied = version;
                tracing::info!(version, hostnames = ?remote.hostnames, "edge pushed remote configuration");
                if let Some(on_configuration) = &self.on_configuration {
                    on_configuration(remote);
                }
                UpdateConfigurationResponse {
                    latest_applied_version: version,
                    error: String::new(),
                }
            }
            Err(error) => {
                tracing::warn!(
                    version,
                    "ignoring unparseable remote configuration: {error}"
                );
                UpdateConfigurationResponse {
                    latest_applied_version: *applied,
                    error,
                }
            }
        }
    }
}

/// Parses edge-pushed configuration JSON (cloudflared's format with an
/// `ingress` list) into hostnames and services.
pub(crate) fn parse_remote_configuration(
    version: i32,
    configuration: &[u8],
) -> Result<RemoteConfiguration, String> {
    #[derive(Deserialize)]
    struct IngressRule {
        #[serde(default)]
        hostname: String,
        #[serde(default)]
        service: String,
    }
    #[derive(Deserialize)]
    struct IngressConfiguration {
        #[serde(default)]
        ingress: Vec<IngressRule>,
    }
    let parsed: IngressConfiguration = serde_json::from_slice(configuration)
        .map_err(|error| format!("config is not valid JSON: {error}"))?;
    let mut hostnames = Vec::new();
    let mut services = Vec::new();
    for rule in parsed.ingress {
        if !rule.hostname.is_empty() {
            hostnames.push(rule.hostname);
            services.push(rule.service);
        }
    }
    Ok(RemoteConfiguration {
        version,
        hostnames,
        services,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[test]
    fn remote_configuration_parses_ingress_hostnames() {
        let configuration = br#"{"ingress":[{"hostname":"web.example.com","service":"http://localhost:80"},{"service":"http_status:404"}],"warp-routing":{}}"#;
        let remote = parse_remote_configuration(7, configuration).unwrap();
        assert_eq!(remote.version, 7);
        assert_eq!(remote.hostnames, vec!["web.example.com"]);
        assert_eq!(remote.services, vec!["http://localhost:80"]);
    }

    #[test]
    fn remote_configuration_parses_tcp_service() {
        let configuration =
            br#"{"ingress":[{"hostname":"db.example.com","service":"tcp://127.0.0.1:5432"}]}"#;
        let remote = parse_remote_configuration(2, configuration).unwrap();
        assert_eq!(remote.hostnames, vec!["db.example.com"]);
        assert_eq!(remote.services, vec!["tcp://127.0.0.1:5432"]);
    }

    #[test]
    fn remote_configuration_empty_ingress_yields_no_hostnames() {
        let remote = parse_remote_configuration(1, br#"{"ingress":[]}"#).unwrap();
        assert!(remote.hostnames.is_empty());
    }

    #[test]
    fn remote_configuration_rejects_non_json() {
        assert!(parse_remote_configuration(1, b"not json").is_err());
    }

    #[test]
    fn edge_configuration_handler_tracks_version_and_invokes_callback() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = seen.clone();
        let handler = EdgeConfigurationHandler::new(Some(Arc::new(move |config| {
            seen_clone.lock().unwrap().push(config);
        })));

        let invalid_initial = handler.update_configuration(1, b"not json");
        assert_eq!(invalid_initial.latest_applied_version, -1);
        assert!(!invalid_initial.error.is_empty());
        assert!(seen.lock().unwrap().is_empty());

        let valid = handler.update_configuration(
            3,
            br#"{"ingress":[{"hostname":"app.example.com","service":"http://localhost:8080"}]}"#,
        );
        assert_eq!(valid.latest_applied_version, 3);
        assert!(valid.error.is_empty());
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert_eq!(seen.lock().unwrap()[0].version, 3);
        assert_eq!(seen.lock().unwrap()[0].hostnames, vec!["app.example.com"]);

        let invalid_after_valid = handler.update_configuration(4, b"{");
        assert_eq!(invalid_after_valid.latest_applied_version, 3);
        assert!(!invalid_after_valid.error.is_empty());
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn edge_configuration_handler_ignores_versions_not_newer_than_applied() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = seen.clone();
        let handler = EdgeConfigurationHandler::new(Some(Arc::new(move |config| {
            seen_clone.lock().unwrap().push(config);
        })));
        let newer =
            br#"{"ingress":[{"hostname":"new.example.com","service":"http://localhost:1"}]}"#;
        let older =
            br#"{"ingress":[{"hostname":"old.example.com","service":"http://localhost:1"}]}"#;

        // Pushes run in separate stream tasks, so they can be handled out of order.
        assert_eq!(
            handler
                .update_configuration(6, newer)
                .latest_applied_version,
            6
        );
        let stale = handler.update_configuration(5, older);
        assert_eq!(stale.latest_applied_version, 6);
        assert!(stale.error.is_empty());
        let repeated = handler.update_configuration(6, newer);
        assert_eq!(repeated.latest_applied_version, 6);

        let seen = seen.lock().unwrap();
        assert_eq!(
            seen.len(),
            1,
            "stale or repeated pushes reached the callback"
        );
        assert_eq!(seen[0].hostnames, vec!["new.example.com"]);
    }

    #[tokio::test]
    async fn shared_configuration_handler_deduplicates_and_orders_concurrent_pushes() {
        let versions = Arc::new(Mutex::new(Vec::new()));
        let handler = Arc::new(EdgeConfigurationHandler::new(Some(Arc::new({
            let versions = versions.clone();
            move |config| {
                versions.lock().unwrap().push(config.version);
            }
        }))));

        let payload =
            br#"{"ingress":[{"hostname":"ha.example.com","service":"http://localhost:80"}]}"#;
        let mut set = tokio::task::JoinSet::new();
        for version in [1, 2, 2, 1, 3, 2, 3] {
            let handler = handler.clone();
            set.spawn(async move {
                handler.update_configuration(version, payload);
            });
        }
        while let Some(joined) = set.join_next().await {
            joined.unwrap();
        }

        let seen = versions.lock().unwrap();
        assert!(!seen.is_empty());
        assert!(seen.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(*seen.last().unwrap(), 3);
        assert_eq!(
            handler
                .update_configuration(3, payload)
                .latest_applied_version,
            3
        );
    }
}
