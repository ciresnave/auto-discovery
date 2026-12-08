//! UPnP (Universal Plug and Play) and SSDP protocol implementation with real multicast support

use crate::{
    config::DiscoveryConfig,
    error::Result,
    protocols::DiscoveryProtocol,
    registry::ServiceRegistry,
    service::ServiceInfo,
    types::{ProtocolType, ServiceType},
};
use async_trait::async_trait;
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    net::UdpSocket,
    sync::{RwLock, oneshot},
    task::JoinHandle,
};
use tracing::{debug, error, info};

/// SSDP (Simple Service Discovery Protocol) implementation for UPnP discovery
pub struct SsdpProtocol {
    registry: Arc<ServiceRegistry>,
    /// Background listener task handle
    listener_handle: Option<JoinHandle<()>>,
    /// Shutdown channel sender
    shutdown_tx: Option<oneshot::Sender<()>>,
    /// Registered services for responding to search requests
    registered_services: Arc<RwLock<HashMap<String, ServiceInfo>>>,
}

impl SsdpProtocol {
    /// Create a new SSDP protocol instance
    ///
    /// SSDP currently reads no settings from the configuration.
    pub fn new(_config: DiscoveryConfig) -> Result<Self> {
        let registry = Arc::new(ServiceRegistry::new());
        let registered_services = Arc::new(RwLock::new(HashMap::new()));

        Ok(Self {
            registry,
            listener_handle: None,
            shutdown_tx: None,
            registered_services,
        })
    }

    /// Start the SSDP listener
    pub async fn start_listener(&mut self) -> Result<()> {
        if self.listener_handle.is_some() {
            return Ok(());
        }

        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        self.shutdown_tx = Some(shutdown_tx);

        let registered_services = self.registered_services.clone();
        let handle = tokio::spawn(async move {
            if let Err(e) = Self::run_listener(registered_services, shutdown_rx).await {
                error!("SSDP listener error: {}", e);
            }
        });

        self.listener_handle = Some(handle);
        info!("SSDP listener started");

        Ok(())
    }

    /// Start the SSDP listener in the background
    async fn run_listener(
        registered_services: Arc<RwLock<HashMap<String, ServiceInfo>>>,
        mut shutdown_rx: oneshot::Receiver<()>,
    ) -> Result<()> {
        let socket = UdpSocket::bind("0.0.0.0:1900").await?;
        socket.set_broadcast(true)?;

        socket.join_multicast_v4(
            "239.255.255.250".parse().unwrap(),
            "0.0.0.0".parse().unwrap(),
        )?;

        let mut buf = [0u8; 1024];

        loop {
            tokio::select! {
                _ = &mut shutdown_rx => break,
                result = socket.recv_from(&mut buf) => {
                    match result {
                        Ok((len, addr)) => {
                            let message = String::from_utf8_lossy(&buf[..len]);
                            if message.contains("M-SEARCH") {
                                // Handle M-SEARCH request
                                let search_target = Self::parse_search_target(&message);
                                let services = registered_services.read().await;
                                for service in services.values() {
                                    if Self::service_matches_search(&search_target, service) {
                                        let _ = Self::send_response(&socket, addr, service).await;
                                    }
                                }
                            }
                        }
                        Err(_) => break,
                    }
                }
            }
        }

        Ok(())
    }

    /// Parse search target from M-SEARCH message
    fn parse_search_target(message: &str) -> String {
        for line in message.lines() {
            if let Some(stripped) = line.strip_prefix("ST:") {
                return stripped.trim().to_string();
            }
        }
        "ssdp:all".to_string()
    }

    /// Check if a service matches the search target
    fn service_matches_search(search_target: &str, service: &ServiceInfo) -> bool {
        match search_target {
            "ssdp:all" | "upnp:rootdevice" => true,
            target => {
                // Check if the search target matches the service type
                target == service.service_type.to_string()
                    || service.service_type.to_string().contains(target)
            }
        }
    }

    /// Send a response to an M-SEARCH request
    async fn send_response(
        socket: &UdpSocket,
        addr: SocketAddr,
        service: &ServiceInfo,
    ) -> Result<()> {
        let response = format!(
            "HTTP/1.1 200 OK\r\n\
            CACHE-CONTROL: max-age=1800\r\n\
            DATE: {}\r\n\
            EXT:\r\n\
            LOCATION: http://{}/\r\n\
            SERVER: AutoDiscovery/1.0 UPnP/1.0\r\n\
            ST: upnp:rootdevice\r\n\
            USN: uuid:{}::upnp:rootdevice\r\n\
            \r\n",
            http_date(jiff::Timestamp::now()),
            SocketAddr::new(service.address, service.port),
            service.id
        );

        socket.send_to(response.as_bytes(), addr).await?;
        Ok(())
    }

    /// Send an SSDP search request
    async fn send_search_request(service_type: &str, timeout_secs: u64) -> Result<UdpSocket> {
        let socket = UdpSocket::bind("0.0.0.0:0").await?;
        socket.set_broadcast(true)?;

        let search_msg = format!(
            "M-SEARCH * HTTP/1.1\r\n\
            HOST: 239.255.255.250:1900\r\n\
            MAN: \"ssdp:discover\"\r\n\
            ST: {service_type}\r\n\
            MX: {timeout_secs}\r\n\
            \r\n"
        );

        let multicast_addr: SocketAddr = "239.255.255.250:1900".parse().unwrap();
        socket
            .send_to(search_msg.as_bytes(), multicast_addr)
            .await?;

        Ok(socket)
    }

    /// Send an SSDP announcement
    async fn send_announcement(service: &ServiceInfo, notification_type: &str) -> Result<()> {
        let socket = UdpSocket::bind("0.0.0.0:0").await?;
        socket.set_broadcast(true)?;

        let announcement = format!(
            "NOTIFY * HTTP/1.1\r\n\
            HOST: 239.255.255.250:1900\r\n\
            CACHE-CONTROL: max-age=1800\r\n\
            LOCATION: http://{}/\r\n\
            NT: upnp:rootdevice\r\n\
            NTS: {}\r\n\
            USN: uuid:{}::upnp:rootdevice\r\n\
            SERVER: AutoDiscovery/1.0 UPnP/1.0\r\n\
            \r\n",
            SocketAddr::new(service.address, service.port),
            notification_type,
            service.id
        );

        let multicast_addr: SocketAddr = "239.255.255.250:1900".parse().unwrap();
        socket
            .send_to(announcement.as_bytes(), multicast_addr)
            .await?;

        Ok(())
    }

    /// Parse service information from SSDP response
    fn parse_service_from_response(response: &str, addr: SocketAddr) -> Option<ServiceInfo> {
        let mut location = None;
        let mut usn = None;

        for line in response.lines() {
            if let Some(stripped) = line.strip_prefix("LOCATION:") {
                location = Some(stripped.trim().to_string());
            } else if let Some(stripped) = line.strip_prefix("USN:") {
                usn = Some(stripped.trim().to_string());
            }
        }

        if let (Some(location), Some(usn)) = (location, usn) {
            let service_id = usn.split("::").next().unwrap_or("unknown").to_string();
            let (host, port) = parse_location(&location)?;
            let mut service = ServiceInfo::new(
                service_id,
                "upnp._tcp",
                port,
                Some(vec![("location", &location), ("usn", &usn)]),
            )
            .ok()?;

            // A hostname, loopback or unspecified address in LOCATION is not reachable as written
            // (an unset service address is 127.0.0.1), so use the responder's address then.
            service.address = host
                .filter(|ip| !ip.is_loopback() && !ip.is_unspecified())
                .unwrap_or_else(|| addr.ip());

            Some(service)
        } else {
            None
        }
    }
}

#[async_trait]
impl DiscoveryProtocol for SsdpProtocol {
    fn protocol_type(&self) -> ProtocolType {
        ProtocolType::Upnp
    }

    /// Discover services of the specified types with timeout
    async fn discover_services(
        &self,
        service_types: Vec<ServiceType>,
        timeout: Option<Duration>,
    ) -> Result<Vec<ServiceInfo>> {
        let mut services = Vec::new();
        let timeout_duration = timeout
            .unwrap_or(Duration::from_secs(10))
            .min(Duration::from_secs(30));
        let start_time = Instant::now();

        debug!(
            "Starting UPnP discovery for service types: {:?}",
            service_types
        );

        // Send search request for each service type
        for service_type in service_types {
            let socket =
                Self::send_search_request(&service_type.to_string(), timeout_duration.as_secs())
                    .await?;

            let mut buf = [0u8; 2048];
            while start_time.elapsed() < timeout_duration {
                let remaining = timeout_duration - start_time.elapsed();
                if remaining.is_zero() {
                    break;
                }

                match tokio::time::timeout(remaining, socket.recv_from(&mut buf)).await {
                    Ok(Ok((len, addr))) => {
                        let response = String::from_utf8_lossy(&buf[..len]);
                        if let Some(service) = Self::parse_service_from_response(&response, addr) {
                            debug!("Discovered UPnP service: {:?}", service);
                            services.push(service);
                        }
                    }
                    Ok(Err(_)) => break,
                    Err(_) => break,
                }
            }
        }

        info!("UPnP discovery found {} services", services.len());
        Ok(services)
    }

    async fn register_service(&self, service: ServiceInfo) -> Result<()> {
        // Store in our registered services for responding to searches
        let mut services = self.registered_services.write().await;
        services.insert(service.id.to_string(), service.clone());

        // Send announcement
        Self::send_announcement(&service, "ssdp:alive").await?;

        info!(
            "Registered UPnP service: {} ({}:{})",
            service.name, service.address, service.port
        );
        Ok(())
    }

    async fn unregister_service(&self, service: &ServiceInfo) -> Result<()> {
        let service_id = service.id.to_string();

        // Remove from our registered services
        let mut services = self.registered_services.write().await;
        if let Some(service) = services.remove(&service_id) {
            // Send byebye announcement
            Self::send_announcement(&service, "ssdp:byebye").await?;
            info!(
                "Unregistered UPnP service: {} ({}:{})",
                service.name, service.address, service.port
            );
        }

        Ok(())
    }

    async fn verify_service(&self, service: &ServiceInfo) -> Result<bool> {
        // For UPnP, check if the service is in our registered services
        let services = self.registered_services.read().await;
        let is_registered = services.contains_key(&service.id.to_string());

        if is_registered {
            debug!(
                "UPnP service verified: {} ({}:{})",
                service.name, service.address, service.port
            );
            Ok(true)
        } else {
            debug!(
                "UPnP service not found in registered services: {} ({}:{})",
                service.name, service.address, service.port
            );
            Ok(false)
        }
    }

    async fn is_available(&self) -> bool {
        // UPnP/SSDP is generally available on most networks
        true
    }

    fn set_registry(&mut self, registry: Arc<ServiceRegistry>) {
        self.registry = registry;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    #[cfg_attr(
        not(feature = "network-tests"),
        ignore = "binds network sockets; enable with --features network-tests"
    )]
    async fn test_ssdp_protocol_creation() {
        let config = DiscoveryConfig::new();
        let protocol = SsdpProtocol::new(config);
        assert!(protocol.is_ok());
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "network-tests"),
        ignore = "binds network sockets; enable with --features network-tests"
    )]
    async fn test_search_target_parsing() {
        let message = "M-SEARCH * HTTP/1.1\r\nST: upnp:rootdevice\r\n\r\n";
        let target = SsdpProtocol::parse_search_target(message);
        assert_eq!(target, "upnp:rootdevice");
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "network-tests"),
        ignore = "binds network sockets; enable with --features network-tests"
    )]
    async fn test_service_matching() {
        let service = ServiceInfo::new("test-service", "upnp._tcp", 8080, None).unwrap();

        assert!(SsdpProtocol::service_matches_search("ssdp:all", &service));
        assert!(SsdpProtocol::service_matches_search(
            "upnp:rootdevice",
            &service
        ));
        assert!(!SsdpProtocol::service_matches_search(
            "specific:service",
            &service
        ));
    }

    #[tokio::test]
    #[ignore = "needs real multicast; run with --ignored on a LAN"]
    async fn test_service_registration() {
        let config = DiscoveryConfig::new();
        let protocol = SsdpProtocol::new(config).unwrap();

        let service = ServiceInfo::new("test-service", "upnp._tcp", 8080, None).unwrap();

        let result = protocol.register_service(service).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    #[ignore = "needs real multicast; run with --ignored on a LAN"]
    async fn test_service_discovery() {
        let config = DiscoveryConfig::new();
        let protocol = SsdpProtocol::new(config).unwrap();

        let service_type = ServiceType::new("upnp._tcp").unwrap();
        let service_types = vec![service_type];
        let timeout = Some(Duration::from_secs(1));

        let result = protocol.discover_services(service_types, timeout).await;
        assert!(result.is_ok());
    }
}

/// Split an `http`/`https` LOCATION URL into its IP address (`None` for a hostname) and port.
fn parse_location(location: &str) -> Option<(Option<IpAddr>, u16)> {
    let (scheme, rest) = location.split_once("://")?;
    let default_port = match scheme.to_ascii_lowercase().as_str() {
        "http" => 80,
        "https" => 443,
        _ => return None,
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit('@').next()?;

    if let Ok(socket) = authority.parse::<SocketAddr>() {
        return Some((Some(socket.ip()), socket.port()));
    }
    if let Some(v6) = authority.strip_prefix('[') {
        return Some((Some(v6.strip_suffix(']')?.parse().ok()?), default_port));
    }
    match authority.split_once(':') {
        Some((host, port)) if !host.is_empty() => Some((None, port.parse().ok()?)),
        Some(_) => None,
        None if authority.is_empty() => None,
        None => Some((authority.parse().ok(), default_port)),
    }
}

#[cfg(test)]
mod location_tests {
    use super::*;

    fn parse(location: &str) -> Option<(String, u16)> {
        let response = format!("HTTP/1.1 200 OK\r\nLOCATION: {location}\r\nUSN: uuid:a::b\r\n\r\n");
        let responder = "192.0.2.9:50000".parse().unwrap();
        SsdpProtocol::parse_service_from_response(&response, responder)
            .map(|s| (s.address.to_string(), s.port))
    }

    #[test]
    fn address_and_port_come_from_location() {
        let got = |a: &str, p| Some((a.to_string(), p));
        assert_eq!(parse("http://192.0.2.1:8080/d.xml"), got("192.0.2.1", 8080));
        assert_eq!(parse("http://192.0.2.1/"), got("192.0.2.1", 80));
        assert_eq!(parse("https://[2001:db8::1]/"), got("2001:db8::1", 443));
        assert_eq!(parse("http://[2001:db8::1]:81/"), got("2001:db8::1", 81));
        // Not reachable as written: keep the responder's address, take the port.
        assert_eq!(parse("http://127.0.0.1:8080/"), got("192.0.2.9", 8080));
        assert_eq!(parse("http://printer.local:631/"), got("192.0.2.9", 631));
    }

    #[test]
    fn unusable_location_is_rejected() {
        for bad in [
            "",
            "nonsense",
            "ftp://192.0.2.1/",
            "http:///x",
            "http://h:0/",
            "http://h:99999/",
        ] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }
}

/// Format a timestamp as an HTTP-date (RFC 9110 IMF-fixdate), e.g. `Sun, 06 Nov 1994 08:49:37 GMT`.
fn http_date(ts: jiff::Timestamp) -> String {
    jiff::fmt::rfc2822::DateTimePrinter::new()
        .timestamp_to_rfc9110_string(&ts)
        .expect("timestamp is always printable as an HTTP date")
}

#[cfg(test)]
mod http_date_tests {
    use super::http_date;

    #[test]
    fn matches_previous_chrono_format() {
        // Same string the removed chrono call `%a, %d %b %Y %H:%M:%S GMT` produced.
        let ts: jiff::Timestamp = "1994-11-06T08:49:37Z".parse().unwrap();
        assert_eq!(http_date(ts), "Sun, 06 Nov 1994 08:49:37 GMT");
    }
}
