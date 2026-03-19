use reddwarf_storage::{KVStore, KeyEncoder, RedbBackend};
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::{Arc, RwLock};
use tokio::net::UdpSocket;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

/// Configuration for the embedded DNS server
#[derive(Debug, Clone)]
pub struct DnsServerConfig {
    /// Address to listen on (e.g. "10.96.0.10:53" or "0.0.0.0:10053")
    pub listen_addr: String,
    /// Cluster domain suffix
    pub cluster_domain: String,
    /// How often to refresh the service map from storage (seconds)
    pub refresh_interval_secs: u64,
}

impl Default for DnsServerConfig {
    fn default() -> Self {
        Self {
            listen_addr: "0.0.0.0:10053".to_string(),
            cluster_domain: "cluster.local".to_string(),
            refresh_interval_secs: 5,
        }
    }
}

/// A minimal DNS server that resolves `{service}.{namespace}.svc.cluster.local`
/// to the corresponding ClusterIP by reading services from storage.
pub struct DnsServer {
    storage: Arc<RedbBackend>,
    config: DnsServerConfig,
    /// Cache of service name -> ClusterIP, keyed by "{name}.{namespace}"
    records: Arc<RwLock<HashMap<String, Ipv4Addr>>>,
}

impl DnsServer {
    pub fn new(storage: Arc<RedbBackend>, config: DnsServerConfig) -> Self {
        Self {
            storage,
            config,
            records: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Run the DNS server
    pub async fn run(&self, token: CancellationToken) -> crate::error::Result<()> {
        // Refresh records before starting
        self.refresh_records();

        let socket = UdpSocket::bind(&self.config.listen_addr)
            .await
            .map_err(|e| {
                crate::error::RuntimeError::network_error(format!(
                    "Failed to bind DNS server on {}: {}",
                    self.config.listen_addr, e
                ))
            })?;

        info!("DNS server listening on {}", self.config.listen_addr);

        let mut buf = [0u8; 512];
        let mut refresh_interval = tokio::time::interval(std::time::Duration::from_secs(
            self.config.refresh_interval_secs,
        ));
        refresh_interval.tick().await; // consume first tick

        loop {
            tokio::select! {
                _ = token.cancelled() => {
                    info!("DNS server shutting down");
                    return Ok(());
                }
                _ = refresh_interval.tick() => {
                    self.refresh_records();
                }
                result = socket.recv_from(&mut buf) => {
                    match result {
                        Ok((len, src)) => {
                            let query = &buf[..len];
                            match self.handle_query(query) {
                                Some(response) => {
                                    if let Err(e) = socket.send_to(&response, src).await {
                                        warn!("Failed to send DNS response to {}: {}", src, e);
                                    }
                                }
                                None => {
                                    // Send NXDOMAIN / SERVFAIL
                                    if let Some(response) = build_nxdomain(query) {
                                        let _ = socket.send_to(&response, src).await;
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            warn!("DNS recv error: {}", e);
                        }
                    }
                }
            }
        }
    }

    /// Refresh the service -> ClusterIP map from storage
    fn refresh_records(&self) {
        let prefix = KeyEncoder::encode_prefix("v1", "Service", None);
        let entries = match self.storage.scan(prefix.as_bytes()) {
            Ok(entries) => entries,
            Err(e) => {
                error!("DNS: failed to scan services: {}", e);
                return;
            }
        };

        let mut new_records = HashMap::new();

        for (_key, value) in entries {
            if let Ok(svc) = serde_json::from_slice::<k8s_openapi::api::core::v1::Service>(&value) {
                let name = match svc.metadata.name.as_deref() {
                    Some(n) => n,
                    None => continue,
                };
                let namespace = svc.metadata.namespace.as_deref().unwrap_or("default");
                let cluster_ip = match svc.spec.as_ref().and_then(|s| s.cluster_ip.as_ref()) {
                    Some(ip) if !ip.is_empty() && ip != "None" => ip,
                    _ => continue,
                };

                if let Ok(ip) = cluster_ip.parse::<Ipv4Addr>() {
                    let key = format!("{}.{}", name, namespace);
                    new_records.insert(key, ip);
                }
            }
        }

        debug!("DNS: refreshed {} service records", new_records.len());

        if let Ok(mut records) = self.records.write() {
            *records = new_records;
        }
    }

    /// Handle a DNS query, returning a response if we can answer it
    fn handle_query(&self, query: &[u8]) -> Option<Vec<u8>> {
        // Minimum DNS header is 12 bytes
        if query.len() < 12 {
            return None;
        }

        // Parse the question name
        let (qname, qname_end) = parse_dns_name(query, 12)?;

        // Verify we have enough bytes for qtype + qclass (4 bytes after name)
        if qname_end + 4 > query.len() {
            return None;
        }

        let qtype = u16::from_be_bytes([query[qname_end], query[qname_end + 1]]);
        // Only handle A records (type 1)
        if qtype != 1 {
            return None;
        }

        // Try to resolve: expect format "{service}.{namespace}.svc.{cluster_domain}"
        let suffix = format!(".svc.{}", self.config.cluster_domain);
        let name_lower = qname.to_lowercase();
        let without_suffix = name_lower.strip_suffix(&suffix)?;

        // Split into service.namespace
        let parts: Vec<&str> = without_suffix.splitn(2, '.').collect();
        if parts.len() != 2 {
            return None;
        }
        let (svc_name, ns_name) = (parts[0], parts[1]);
        let lookup_key = format!("{}.{}", svc_name, ns_name);

        let ip = {
            let records = self.records.read().ok()?;
            records.get(&lookup_key).copied()?
        };

        debug!("DNS: resolved {} -> {}", qname, ip);

        // Build response
        Some(build_a_response(query, qname_end + 4, ip))
    }
}

/// Parse a DNS wire-format name starting at `offset` in `buf`.
/// Returns (dotted-name, offset-after-name).
fn parse_dns_name(buf: &[u8], mut offset: usize) -> Option<(String, usize)> {
    let mut parts = Vec::new();
    let mut total_len = 0usize;

    loop {
        if offset >= buf.len() {
            return None;
        }

        let len = buf[offset] as usize;
        if len == 0 {
            offset += 1;
            break;
        }

        // Check for compression pointer (top 2 bits set)
        if len & 0xC0 == 0xC0 {
            // We don't follow compression pointers for simplicity
            // (queries usually don't use them)
            return None;
        }

        offset += 1;
        if offset + len > buf.len() {
            return None;
        }

        total_len += len + 1;
        if total_len > 253 {
            return None; // Name too long
        }

        let label = std::str::from_utf8(&buf[offset..offset + len]).ok()?;
        parts.push(label.to_string());
        offset += len;
    }

    if parts.is_empty() {
        return None;
    }

    Some((parts.join("."), offset))
}

/// Build a DNS A record response
fn build_a_response(query: &[u8], question_end: usize, ip: Ipv4Addr) -> Vec<u8> {
    let mut resp = Vec::with_capacity(question_end + 16);

    // Copy header
    resp.extend_from_slice(&query[..2]); // Transaction ID

    // Flags: QR=1 (response), AA=1 (authoritative), RA=1 (recursion available)
    resp.push(0x84); // QR=1, Opcode=0, AA=1, TC=0, RD=0
    resp.push(0x00); // RA=0, Z=0, RCODE=0 (no error)

    // QDCOUNT = 1
    resp.push(0x00);
    resp.push(0x01);
    // ANCOUNT = 1
    resp.push(0x00);
    resp.push(0x01);
    // NSCOUNT = 0
    resp.push(0x00);
    resp.push(0x00);
    // ARCOUNT = 0
    resp.push(0x00);
    resp.push(0x00);

    // Copy question section
    resp.extend_from_slice(&query[12..question_end]);

    // Answer section: pointer to name in question
    resp.push(0xC0); // Compression pointer
    resp.push(0x0C); // Offset 12 (start of question name)

    // Type A
    resp.push(0x00);
    resp.push(0x01);
    // Class IN
    resp.push(0x00);
    resp.push(0x01);
    // TTL = 30 seconds
    resp.push(0x00);
    resp.push(0x00);
    resp.push(0x00);
    resp.push(0x1E);
    // RDLENGTH = 4
    resp.push(0x00);
    resp.push(0x04);
    // RDATA: IPv4 address
    let octets = ip.octets();
    resp.extend_from_slice(&octets);

    resp
}

/// Build an NXDOMAIN response for unresolvable queries
fn build_nxdomain(query: &[u8]) -> Option<Vec<u8>> {
    if query.len() < 12 {
        return None;
    }

    let mut resp = Vec::with_capacity(query.len());

    // Copy transaction ID
    resp.extend_from_slice(&query[..2]);

    // Flags: QR=1, AA=1, RCODE=3 (NXDOMAIN)
    resp.push(0x84);
    resp.push(0x03);

    // QDCOUNT = 1, ANCOUNT = 0, NSCOUNT = 0, ARCOUNT = 0
    resp.push(0x00);
    resp.push(0x01);
    resp.push(0x00);
    resp.push(0x00);
    resp.push(0x00);
    resp.push(0x00);
    resp.push(0x00);
    resp.push(0x00);

    // Copy question section from original query
    resp.extend_from_slice(&query[12..]);

    Some(resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a DNS query for a given name (A record, IN class)
    fn build_dns_query(name: &str) -> Vec<u8> {
        let mut buf = Vec::new();

        // Header
        buf.extend_from_slice(&[0xAB, 0xCD]); // Transaction ID
        buf.extend_from_slice(&[0x01, 0x00]); // Flags: RD=1
        buf.extend_from_slice(&[0x00, 0x01]); // QDCOUNT=1
        buf.extend_from_slice(&[0x00, 0x00]); // ANCOUNT=0
        buf.extend_from_slice(&[0x00, 0x00]); // NSCOUNT=0
        buf.extend_from_slice(&[0x00, 0x00]); // ARCOUNT=0

        // Question: encode name
        for label in name.split('.') {
            buf.push(label.len() as u8);
            buf.extend_from_slice(label.as_bytes());
        }
        buf.push(0x00); // End of name

        // Type A (1)
        buf.extend_from_slice(&[0x00, 0x01]);
        // Class IN (1)
        buf.extend_from_slice(&[0x00, 0x01]);

        buf
    }

    #[test]
    fn test_parse_dns_name() {
        let query = build_dns_query("my-svc.default.svc.cluster.local");
        let (name, end) = parse_dns_name(&query, 12).unwrap();
        assert_eq!(name, "my-svc.default.svc.cluster.local");
        // After name: 1 + 6 + 1 + 7 + 1 + 3 + 1 + 7 + 1 + 5 + 1 = label data + null
        assert!(end > 12);
    }

    #[test]
    fn test_build_a_response() {
        let query = build_dns_query("my-svc.default.svc.cluster.local");
        let (_, qname_end) = parse_dns_name(&query, 12).unwrap();
        let question_end = qname_end + 4;
        let ip = Ipv4Addr::new(10, 96, 0, 1);

        let resp = build_a_response(&query, question_end, ip);

        // Check transaction ID preserved
        assert_eq!(resp[0], 0xAB);
        assert_eq!(resp[1], 0xCD);
        // Check QR=1 in flags
        assert!(resp[2] & 0x80 != 0);
        // Check ANCOUNT=1
        assert_eq!(resp[6], 0x00);
        assert_eq!(resp[7], 0x01);
        // Check IP is in last 4 bytes
        let len = resp.len();
        assert_eq!(resp[len - 4], 10);
        assert_eq!(resp[len - 3], 96);
        assert_eq!(resp[len - 2], 0);
        assert_eq!(resp[len - 1], 1);
    }

    #[test]
    fn test_build_nxdomain() {
        let query = build_dns_query("nonexistent.default.svc.cluster.local");
        let resp = build_nxdomain(&query).unwrap();

        // Check transaction ID preserved
        assert_eq!(resp[0], 0xAB);
        assert_eq!(resp[1], 0xCD);
        // Check RCODE=3 (NXDOMAIN)
        assert_eq!(resp[3] & 0x0F, 3);
    }

    #[test]
    fn test_handle_query_resolves() {
        let storage = Arc::new(
            reddwarf_storage::RedbBackend::new(
                &tempfile::tempdir().unwrap().path().join("dns-test.redb"),
            )
            .unwrap(),
        );
        let dns = DnsServer::new(storage, DnsServerConfig::default());

        // Manually insert a record
        {
            let mut records = dns.records.write().unwrap();
            records.insert("my-svc.default".to_string(), Ipv4Addr::new(10, 96, 0, 1));
        }

        let query = build_dns_query("my-svc.default.svc.cluster.local");
        let resp = dns.handle_query(&query);
        assert!(resp.is_some());

        let resp = resp.unwrap();
        let len = resp.len();
        // Check the IP in the response
        assert_eq!(resp[len - 4], 10);
        assert_eq!(resp[len - 3], 96);
        assert_eq!(resp[len - 2], 0);
        assert_eq!(resp[len - 1], 1);
    }

    #[test]
    fn test_handle_query_nxdomain() {
        let storage = Arc::new(
            reddwarf_storage::RedbBackend::new(
                &tempfile::tempdir().unwrap().path().join("dns-test2.redb"),
            )
            .unwrap(),
        );
        let dns = DnsServer::new(storage, DnsServerConfig::default());

        let query = build_dns_query("nonexistent.default.svc.cluster.local");
        let resp = dns.handle_query(&query);
        assert!(resp.is_none()); // No record found
    }

    #[test]
    fn test_handle_query_wrong_domain() {
        let storage = Arc::new(
            reddwarf_storage::RedbBackend::new(
                &tempfile::tempdir().unwrap().path().join("dns-test3.redb"),
            )
            .unwrap(),
        );
        let dns = DnsServer::new(storage, DnsServerConfig::default());

        let query = build_dns_query("google.com");
        let resp = dns.handle_query(&query);
        assert!(resp.is_none());
    }

    #[test]
    fn test_parse_short_query() {
        // Too short for DNS header
        assert!(parse_dns_name(&[0; 5], 12).is_none());
    }
}
