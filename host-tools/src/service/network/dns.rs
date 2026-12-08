use std::collections::BTreeMap;
use std::io;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};
use tokio::task::JoinSet;

pub(super) const PORT: u16 = 53;
const MAX_QUERY: usize = 1232;
const MAX_TCP_CLIENTS: usize = 8;
const A: u16 = 1;
const IN: u16 = 1;
const NAME_ERROR: u16 = 3;
const REFUSED: u16 = 5;

pub(super) type Names = BTreeMap<String, Ipv4Addr>;

pub(super) fn parse_name(name: &str) -> Option<String> {
    let name = name.strip_suffix('.').unwrap_or(name);
    (name.len() <= 253
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        }))
    .then(|| name.to_ascii_lowercase())
}

fn answer(query: &[u8], names: &Names) -> Option<Vec<u8>> {
    let header = query.get(..12)?;
    let flags = u16::from_be_bytes([header[2], header[3]]);
    if flags & 0xf800 != 0 || header[4..10] != [0, 1, 0, 0, 0, 0] {
        return None;
    }
    let mut end = 12;
    let mut name = String::new();
    loop {
        let size = *query.get(end)? as usize;
        end += 1;
        if size == 0 {
            break;
        }
        if size > 63 || end + size > 267 {
            return None; // No compressed or oversized question names.
        }
        if !name.is_empty() {
            name.push('.');
        }
        let label = std::str::from_utf8(query.get(end..end + size)?).ok()?;
        if label.contains('.') {
            return None;
        }
        name.push_str(label);
        end += size;
    }
    let kind = u16::from_be_bytes(query.get(end..end + 2)?.try_into().ok()?);
    let class = u16::from_be_bytes(query.get(end + 2..end + 4)?.try_into().ok()?);
    let (code, address) = if class != IN {
        (REFUSED, None)
    } else if let Some(address) = parse_name(&name).and_then(|name| names.get(&name)) {
        (0, (kind == A).then_some(address))
    } else {
        (NAME_ERROR, None)
    };
    // Respond authoritatively without advertising or performing recursion.
    let mut reply = Vec::from(&header[..2]);
    reply.extend_from_slice(&(0x8400 | (flags & 0x0100) | code).to_be_bytes());
    reply.extend_from_slice(&[0, 1, 0, u8::from(address.is_some()), 0, 0, 0, 0]);
    reply.extend_from_slice(query.get(12..end + 4)?);
    if let Some(address) = address {
        // Owner points to the question; class IN, type A, TTL 0, four address octets.
        reply.extend_from_slice(&[0xc0, 0x0c, 0, 1, 0, 1, 0, 0, 0, 0, 0, 4]);
        reply.extend_from_slice(&address.octets());
    }
    Some(reply)
}

pub(super) async fn udp(socket: UdpSocket, names: Arc<Names>) {
    let mut packet = [0; MAX_QUERY + 1];
    while let Ok((len, peer)) = socket.recv_from(&mut packet).await {
        if len <= MAX_QUERY
            && let Some(reply) = answer(&packet[..len], &names)
        {
            let _ = socket.send_to(&reply, peer).await;
        }
    }
}

pub(super) async fn tcp(listener: TcpListener, names: Arc<Names>) {
    let mut clients = JoinSet::new();
    loop {
        tokio::select! {
            _ = clients.join_next(), if !clients.is_empty() => (),
            incoming = listener.accept() => {
                let Ok((mut stream, _)) = incoming else { break };
                if clients.len() < MAX_TCP_CLIENTS {
                    let names = Arc::clone(&names);
                    clients.spawn(async move {
                        let _ = tokio::time::timeout(Duration::from_secs(3), async {
                            let len = stream.read_u16().await? as usize;
                            if len <= MAX_QUERY {
                                let mut packet = [0; MAX_QUERY];
                                stream.read_exact(&mut packet[..len]).await?;
                                if let Some(reply) = answer(&packet[..len], &names) {
                                    stream.write_u16(reply.len() as u16).await?;
                                    stream.write_all(&reply).await?;
                                }
                            }
                            Ok::<(), io::Error>(())
                        }).await;
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_exact_and_unknown_questions_are_not_forwarded() {
        let names = Names::from([("registry.test".into(), Ipv4Addr::new(127, 0, 0, 2))]);
        let mut query = b"\x00\x04\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\x08Registry\x04test\x00\x00\x01\x00\x01".to_vec();
        let response = answer(&query, &names).unwrap();
        assert_eq!(&response[response.len() - 4..], &[127, 0, 0, 2]);
        assert_eq!(response[3] & 0x8f, 0);
        let kind = query.len() - 3;
        query[kind] = 28;
        assert_eq!(answer(&query, &names).unwrap()[7], 0);
        query[13] = b'Z';
        assert_eq!(answer(&query, &names).unwrap()[3] & 0x0f, 3);
        query[12] = 0xc0;
        assert!(answer(&query, &names).is_none());
        assert!(answer(&query[..11], &names).is_none());
    }
}
