use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::Result;

mod dns;
mod http;
mod ssh;
pub(super) const DNS_ADDRESS: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 53);

const MAX_RELAYS: usize = 16;
const MAX_PEERS: usize = 32;
const IDLE_UDP: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Transport {
    Tcp,
    Udp,
}

#[derive(Clone, Default)]
pub struct Network {
    endpoints: BTreeMap<(Transport, SocketAddrV4), Endpoint>,
}

#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    tcp: String,
    udp: String,
    http: String,
    https: String,
    dns: String,
    git_over_ssh: BTreeMap<String, ssh::Settings>,
}

#[derive(Clone)]
enum Endpoint {
    Socket(SocketAddr),
    Http(http::Gateway),
    Dns(Arc<dns::Names>),
    Git(ssh::Gateway),
}

enum Listener {
    Tcp(std::net::TcpListener),
    Udp(std::net::UdpSocket),
}

impl Network {
    pub fn load(workspace: &Path, uid: u32, gid: u32) -> Result<Self> {
        fn setting(name: &str) -> Result<String> {
            match std::env::var(name) {
                Ok(value) => Ok(value),
                Err(std::env::VarError::NotPresent) => Ok(String::new()),
                Err(error) => Err(error.into()),
            }
        }
        let git = setting("TARU_GIT_OVER_SSH")?;
        Self::from_settings(
            Settings {
                tcp: setting("TARU_TCP")?,
                udp: setting("TARU_UDP")?,
                http: setting("TARU_HTTP")?,
                https: setting("TARU_HTTPS")?,
                dns: setting("TARU_DNS")?,
                git_over_ssh: if git.is_empty() {
                    BTreeMap::new()
                } else {
                    serde_json::from_str(&git)?
                },
            },
            workspace,
            uid,
            gid,
        )
    }

    pub fn from_settings(settings: Settings, workspace: &Path, uid: u32, gid: u32) -> Result<Self> {
        let mut network = Self::default();
        for (name, transport, value) in [
            ("TCP", Transport::Tcp, settings.tcp),
            ("UDP", Transport::Udp, settings.udp),
        ] {
            for rule in value.split_whitespace() {
                let (local, target) = rule.split_once('=').ok_or_else(|| {
                    format!("{name}: use [LOOPBACK:]PORT=IP:PORT (bracket upstream IPv6 addresses)")
                })?;
                let local = local_address(local)?;
                let target: SocketAddr = target.parse()?;
                if target.port() == 0
                    || target.ip().is_unspecified()
                    || target.ip().is_multicast()
                    || target.ip() == std::net::IpAddr::V4(Ipv4Addr::BROADCAST)
                {
                    return Err(
                        format!("{name}: expected nonzero ports and a unicast address").into(),
                    );
                }
                if network
                    .endpoints
                    .insert((transport, local), Endpoint::Socket(target))
                    .is_some()
                {
                    return Err(format!("{name}: duplicate local endpoint {local}").into());
                }
            }
        }
        for (name, scheme, value) in [
            ("HTTP", "http", settings.http),
            ("HTTPS", "https", settings.https),
        ] {
            for rule in value.split_whitespace() {
                let (local, origin) = rule
                    .split_once('=')
                    .ok_or_else(|| format!("{name}: use [LOOPBACK:]PORT={scheme}://HOST[:PORT]"))?;
                let local = local_address(local)?;
                let endpoint = Endpoint::Http(http::Gateway::new(origin, scheme)?);
                if network
                    .endpoints
                    .insert((Transport::Tcp, local), endpoint)
                    .is_some()
                {
                    return Err(format!("{name}: duplicate local TCP endpoint {local}").into());
                }
            }
        }
        for (local, settings) in settings.git_over_ssh {
            let local = local_address(&local)?;
            let gateway = ssh::Gateway::new(settings, workspace, uid, gid)?;
            if network
                .endpoints
                .insert((Transport::Tcp, local), Endpoint::Git(gateway))
                .is_some()
            {
                return Err(format!("Git over SSH: duplicate local TCP endpoint {local}").into());
            }
        }
        if network.endpoints.len() > MAX_RELAYS {
            return Err("at most 16 network relays can be configured".into());
        }
        let mut names = dns::Names::new();
        for rule in settings.dns.split_whitespace() {
            let (name, address) = rule.split_once('=').ok_or("DNS: use NAME=LOOPBACK")?;
            let name = dns::parse_name(name).ok_or("DNS: invalid service name")?;
            let address: Ipv4Addr = address.parse()?;
            if !network
                .endpoints
                .keys()
                .any(|(_, endpoint)| *endpoint.ip() == address)
            {
                return Err(format!(
                    "DNS: `{name}` must point to an address with a configured relay"
                )
                .into());
            }
            if names.insert(name, address).is_some() || names.len() > 64 {
                return Err("DNS: duplicate name or more than 64 names".into());
            }
        }
        if !names.is_empty() {
            let names = Arc::new(names);
            for transport in [Transport::Tcp, Transport::Udp] {
                network.endpoints.insert(
                    (transport, SocketAddrV4::new(DNS_ADDRESS, dns::PORT)),
                    Endpoint::Dns(Arc::clone(&names)),
                );
            }
        }
        Ok(network)
    }

    pub fn has_resolver(&self) -> bool {
        self.endpoints
            .contains_key(&(Transport::Udp, SocketAddrV4::new(DNS_ADDRESS, dns::PORT)))
    }

    pub fn is_offline(&self) -> bool {
        self.endpoints.is_empty()
    }

    pub fn services(&self) -> Vec<taru::executor::NetworkService> {
        use taru::executor::NetworkService;
        self.endpoints
            .iter()
            .map(|((transport, _), endpoint)| match endpoint {
                Endpoint::Socket(_) if *transport == Transport::Tcp => NetworkService::TcpRelay,
                Endpoint::Socket(_) => NetworkService::UdpRelay,
                Endpoint::Http(gateway) if gateway.is_https() => NetworkService::HttpsReadGateway,
                Endpoint::Http(_) => NetworkService::HttpReadGateway,
                Endpoint::Dns(_) => NetworkService::PrivateDns,
                Endpoint::Git(_) => NetworkService::GitOverSshReadGateway,
            })
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    pub fn open(&self) -> Result<Option<(File, JoinSet<()>)>> {
        if self.is_offline() {
            return Ok(None);
        }
        let endpoints = self.endpoints.clone();
        // The dedicated setup thread never performs host-network operations after unshare.
        let (namespace, listeners) = std::thread::spawn(move || create_namespace(endpoints))
            .join()
            .map_err(|_| "network namespace setup thread panicked")??;
        let mut relays = JoinSet::new();
        for (listener, target) in listeners {
            match (listener, target) {
                (Listener::Tcp(listener), Endpoint::Socket(target)) => {
                    relays.spawn(tcp(TcpListener::from_std(listener)?, target));
                }
                (Listener::Udp(socket), Endpoint::Socket(target)) => {
                    relays.spawn(udp(UdpSocket::from_std(socket)?, target));
                }
                (Listener::Tcp(listener), Endpoint::Http(gateway)) => {
                    relays.spawn(gateway.serve(TcpListener::from_std(listener)?));
                }
                (Listener::Tcp(listener), Endpoint::Dns(names)) => {
                    relays.spawn(dns::tcp(TcpListener::from_std(listener)?, names));
                }
                (Listener::Udp(socket), Endpoint::Dns(names)) => {
                    relays.spawn(dns::udp(UdpSocket::from_std(socket)?, names));
                }
                (Listener::Tcp(listener), Endpoint::Git(gateway)) => {
                    relays.spawn(gateway.serve(TcpListener::from_std(listener)?));
                }
                _ => return Err("HTTP gateway requires a TCP listener".into()),
            }
        }
        Ok(Some((namespace, relays)))
    }
}

fn local_address(value: &str) -> Result<SocketAddrV4> {
    let address = match value.parse::<u16>() {
        Ok(port) => SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
        Err(_) => value.parse()?,
    };
    if !address.ip().is_loopback() || *address.ip() == DNS_ADDRESS || address.port() == 0 {
        return Err("relay must bind a nonzero port on a sandbox IPv4 loopback address other than 127.0.0.53".into());
    }
    Ok(address)
}

fn create_namespace(
    endpoints: BTreeMap<(Transport, SocketAddrV4), Endpoint>,
) -> io::Result<(File, Vec<(Listener, Endpoint)>)> {
    // SAFETY: this modifies only the dedicated thread's namespace.
    if unsafe { libc::unshare(libc::CLONE_NEWNET) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let namespace = File::open("/proc/thread-self/ns/net")?;
    let control = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    // SAFETY: ifreq is zero-initialized, named "lo", and live for both ioctls.
    unsafe {
        let mut request: libc::ifreq = std::mem::zeroed();
        request.ifr_name[..2].copy_from_slice(&[b'l' as _, b'o' as _]);
        if libc::ioctl(control.as_raw_fd(), libc::SIOCGIFFLAGS, &mut request) != 0 {
            return Err(io::Error::last_os_error());
        }
        request.ifr_ifru.ifru_flags |= libc::IFF_UP as libc::c_short;
        if libc::ioctl(control.as_raw_fd(), libc::SIOCSIFFLAGS, &request) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    let mut listeners = Vec::new();
    for ((transport, address), target) in endpoints {
        let listener = match transport {
            Transport::Tcp => {
                let listener = std::net::TcpListener::bind(address)?;
                listener.set_nonblocking(true)?;
                Listener::Tcp(listener)
            }
            Transport::Udp => {
                let socket = std::net::UdpSocket::bind(address)?;
                socket.set_nonblocking(true)?;
                Listener::Udp(socket)
            }
        };
        listeners.push((listener, target));
    }
    Ok((namespace, listeners))
}

async fn tcp(listener: TcpListener, target: SocketAddr) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            _ = connections.join_next(), if !connections.is_empty() => (),
            incoming = listener.accept() => {
                let Ok((mut client, _)) = incoming else { break };
                if connections.len() < MAX_PEERS {
                    connections.spawn(async move {
                        if let Ok(Ok(mut upstream)) = tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(target)).await {
                            let _ = copy_bidirectional(&mut client, &mut upstream).await;
                        }
                    });
                }
            }
        }
    }
}

async fn udp(socket: UdpSocket, target: SocketAddr) {
    let socket = Arc::new(socket);
    let mut peers: HashMap<SocketAddr, mpsc::Sender<Vec<u8>>> = HashMap::new();
    let mut sessions = JoinSet::new();
    let mut packet = vec![0; 65535];
    loop {
        tokio::select! {
            _ = sessions.join_next(), if !sessions.is_empty() => {
                peers.retain(|_, sender| !sender.is_closed());
            },
            incoming = socket.recv_from(&mut packet) => {
                let Ok((len, peer)) = incoming else { break };
                if let Some(sender) = peers.get(&peer).filter(|sender| !sender.is_closed()) {
                    let _ = sender.try_send(packet[..len].to_vec());
                } else if sessions.len() < MAX_PEERS {
                    let (sender, input) = mpsc::channel(8);
                    let _ = sender.try_send(packet[..len].to_vec());
                    peers.insert(peer, sender);
                    sessions.spawn(udp_session(Arc::clone(&socket), peer, target, input));
                }
            }
        }
    }
}

async fn udp_session(
    socket: Arc<UdpSocket>,
    peer: SocketAddr,
    target: SocketAddr,
    mut input: mpsc::Receiver<Vec<u8>>,
) -> io::Result<()> {
    let bind = if target.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let upstream = UdpSocket::bind(bind).await?;
    upstream.connect(target).await?;
    let mut response = vec![0; 65535];
    loop {
        tokio::select! {
            payload = input.recv() => match payload {
                Some(payload) => { upstream.send(&payload).await?; }
                None => return Ok(()),
            },
            len = upstream.recv(&mut response) => { socket.send_to(&response[..len?], peer).await?; },
            _ = tokio::time::sleep(IDLE_UDP) => return Ok(()),
        }
    }
}
