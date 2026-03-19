use crate::error::Result;
use crate::network::nat::NatManager;
use k8s_openapi::api::core::v1::{Pod, Service};
use reddwarf_core::ResourceEvent;
use reddwarf_storage::{KVStore, KeyEncoder, RedbBackend};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

/// Configuration for the service controller
#[derive(Debug, Clone)]
pub struct ServiceControllerConfig {
    /// Interval between full reconciliation cycles
    pub reconcile_interval: Duration,
}

impl Default for ServiceControllerConfig {
    fn default() -> Self {
        Self {
            reconcile_interval: Duration::from_secs(30),
        }
    }
}

/// Endpoint information for a service
#[derive(Debug, Clone)]
pub struct ServiceEndpoints {
    /// Service name
    pub name: String,
    /// Service namespace
    pub namespace: String,
    /// ClusterIP assigned to this service
    pub cluster_ip: String,
    /// Service ports (port -> target_port)
    pub ports: Vec<(i32, i32)>,
    /// Pod IPs that match the service selector
    pub pod_ips: Vec<String>,
}

/// Service controller that watches for Service and Pod events,
/// resolves service selectors to pod endpoints, and configures NAT rules.
pub struct ServiceController {
    storage: Arc<RedbBackend>,
    event_tx: broadcast::Sender<ResourceEvent>,
    nat_manager: Arc<NatManager>,
    config: ServiceControllerConfig,
}

impl ServiceController {
    pub fn new(
        storage: Arc<RedbBackend>,
        event_tx: broadcast::Sender<ResourceEvent>,
        nat_manager: Arc<NatManager>,
        config: ServiceControllerConfig,
    ) -> Self {
        Self {
            storage,
            event_tx,
            nat_manager,
            config,
        }
    }

    /// Run the controller — reacts to Service and Pod events from the event bus.
    pub async fn run(&self, token: CancellationToken) -> Result<()> {
        info!("Starting service controller");

        // Initial full reconcile
        if let Err(e) = self.reconcile_all().await {
            error!("Initial service reconcile failed: {}", e);
        }

        let mut rx = self.event_tx.subscribe();
        let mut reconcile_tick = tokio::time::interval(self.config.reconcile_interval);
        reconcile_tick.tick().await; // consume first tick

        loop {
            tokio::select! {
                _ = token.cancelled() => {
                    info!("Service controller shutting down");
                    return Ok(());
                }
                _ = reconcile_tick.tick() => {
                    debug!("Service controller periodic reconcile");
                    if let Err(e) = self.reconcile_all().await {
                        error!("Service periodic reconcile failed: {}", e);
                    }
                }
                result = rx.recv() => {
                    match result {
                        Ok(event) => {
                            let kind = event.gvk.kind.as_str();
                            if kind == "Service" || kind == "Pod" {
                                debug!("Service controller handling {} event for {}", kind, event.resource_key.name);
                                if let Err(e) = self.reconcile_all().await {
                                    error!("Service reconcile after event failed: {}", e);
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            warn!("Service controller lagged by {} events, full reconcile", n);
                            if let Err(e) = self.reconcile_all().await {
                                error!("Service reconcile after lag failed: {}", e);
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            info!("Event bus closed, service controller stopping");
                            return Ok(());
                        }
                    }
                }
            }
        }
    }

    /// Full reconcile: for each service, resolve endpoints and sync NAT rules.
    async fn reconcile_all(&self) -> Result<()> {
        let services = self.list_services()?;
        let pods = self.list_pods()?;

        let mut all_endpoints = Vec::new();

        for service in &services {
            let namespace = service.metadata.namespace.as_deref().unwrap_or("default");
            let name = service.metadata.name.as_deref().unwrap_or("unknown");

            let selector = match service.spec.as_ref().and_then(|s| s.selector.as_ref()) {
                Some(s) if !s.is_empty() => s,
                _ => continue, // No selector means no endpoints to track
            };

            let cluster_ip = match service.spec.as_ref().and_then(|s| s.cluster_ip.as_ref()) {
                Some(ip) if !ip.is_empty() && ip != "None" => ip.clone(),
                _ => continue, // No ClusterIP
            };

            // Collect ports
            let ports: Vec<(i32, i32)> = service
                .spec
                .as_ref()
                .and_then(|s| s.ports.as_ref())
                .map(|ports| {
                    ports
                        .iter()
                        .map(|p| {
                            let port = p.port;
                            let target_port = p
                                .target_port
                                .as_ref()
                                .and_then(|tp| match tp {
                                    k8s_openapi::apimachinery::pkg::util::intstr::IntOrString::Int(i) => Some(*i),
                                    k8s_openapi::apimachinery::pkg::util::intstr::IntOrString::String(_) => None,
                                })
                                .unwrap_or(port);
                            (port, target_port)
                        })
                        .collect()
                })
                .unwrap_or_default();

            // Find pods matching the selector
            let matching_ips: Vec<String> = pods
                .iter()
                .filter(|pod| {
                    let pod_ns = pod.metadata.namespace.as_deref().unwrap_or("default");
                    if pod_ns != namespace {
                        return false;
                    }
                    let pod_labels = pod.metadata.labels.as_ref();
                    match pod_labels {
                        Some(labels) => selector.iter().all(|(k, v)| labels.get(k) == Some(v)),
                        None => false,
                    }
                })
                .filter_map(|pod| pod.status.as_ref().and_then(|s| s.pod_ip.as_ref()).cloned())
                .collect();

            debug!(
                "Service {}/{}: ClusterIP={}, endpoints={:?}, ports={:?}",
                namespace, name, cluster_ip, matching_ips, ports
            );

            all_endpoints.push(ServiceEndpoints {
                name: name.to_string(),
                namespace: namespace.to_string(),
                cluster_ip,
                ports,
                pod_ips: matching_ips,
            });
        }

        // Sync NAT rules
        self.nat_manager.sync_rules(&all_endpoints);

        Ok(())
    }

    /// List all services from storage
    fn list_services(&self) -> Result<Vec<Service>> {
        let prefix = KeyEncoder::encode_prefix("v1", "Service", None);
        let entries = self.storage.scan(prefix.as_bytes())?;
        let mut services = Vec::new();
        for (_key, value) in entries {
            if let Ok(svc) = serde_json::from_slice::<Service>(&value) {
                services.push(svc);
            }
        }
        Ok(services)
    }

    /// List all pods from storage
    fn list_pods(&self) -> Result<Vec<Pod>> {
        let prefix = KeyEncoder::encode_prefix("v1", "Pod", None);
        let entries = self.storage.scan(prefix.as_bytes())?;
        let mut pods = Vec::new();
        for (_key, value) in entries {
            if let Ok(pod) = serde_json::from_slice::<Pod>(&value) {
                pods.push(pod);
            }
        }
        Ok(pods)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_service_controller_config_defaults() {
        let config = ServiceControllerConfig::default();
        assert_eq!(config.reconcile_interval, Duration::from_secs(30));
    }
}
