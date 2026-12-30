//! Reflect this device's traffic back through the WireGuard app (IOS-JIT-2).
use boringtun::noise::{Packet, Tunn, TunnResult, errors::WireGuardError};
use std::{io, net::Ipv4Addr, time::Duration};
use tokio::net::UdpSocket;
use zeroize::Zeroizing;

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    server_private_key: Zeroizing<[u8; 32]>,
    client_public_key: [u8; 32],
    port: u16,
}

struct Reflector {
    socket: UdpSocket,
    tunnel: Tunn,
}

/// A bind failure matters only if no other loopback VPN reaches the device.
pub async fn with_loopback<T>(
    config: Option<Config>,
    enable: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    let Some(config) = config else {
        return enable.await;
    };
    let port = config.port;
    match Reflector::bind(config).await {
        Ok(reflector) => reflector.during(enable).await,
        Err(error) => {
            let reason = format!("WireGuard loopback port {port} unavailable: {error}");
            eprintln!("{reason}");
            match enable.await {
                Err(why) if why.starts_with("10.7.0.1 unreachable:") => {
                    Err(format!("{reason}; {why}"))
                }
                result => result,
            }
        }
    }
}

impl Reflector {
    async fn bind(config: Config) -> io::Result<Self> {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, config.port)).await?;
        let tunnel = Tunn::new(
            (*config.server_private_key).into(),
            config.client_public_key.into(),
            None,
            None,
            0,
            None,
        );
        Ok(Self { socket, tunnel })
    }

    /// The probes and the reflector have independent Tokio scheduling budgets.
    async fn during<T>(self, enable: impl Future<Output = T>) -> T {
        let task = tokio::spawn(self.run());
        let result = enable.await;
        task.abort();
        let _ = task.await;
        result
    }

    async fn run(self) {
        let Self { socket, mut tunnel } = self;
        let mut peer = None;
        // Until authentication only handshake retries may use this address.
        let mut pending_peer = None;
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        // One UDP datagram in each direction. Once decrypted, the input buffer
        // has room for the same packet with WireGuard framing restored.
        let mut wire = vec![0; 65536];
        let mut plain = vec![0; 65536];
        loop {
            let received = tokio::select! {
                _ = tick.tick() => {
                    if let (Some(addr), TunnResult::WriteToNetwork(packet)) =
                        (peer.or(pending_peer), tunnel.update_timers(&mut wire))
                    {
                        let _ = socket.send_to(packet, addr).await;
                    }
                    continue;
                }
                received = socket.recv_from(&mut wire) => received,
            };
            let Ok((len, addr)) = received else { break };
            // Empty input asks BoringTun to drain its private send queue.
            if len == 0 {
                continue;
            }
            match tunnel.decapsulate(Some(addr.ip()), &wire[..len], &mut plain) {
                // WireGuard can outlive the helper and send data under its old
                // session. Start a fresh handshake without trusting that sender.
                TunnResult::Err(WireGuardError::NoCurrentSession)
                    if peer.is_none() && addr.ip().is_loopback() =>
                {
                    if let TunnResult::WriteToNetwork(init) =
                        tunnel.format_handshake_initiation(&mut plain, false)
                    {
                        pending_peer = Some(addr);
                        let _ = socket.send_to(init, addr).await;
                    }
                }
                TunnResult::WriteToNetwork(reply) => {
                    // Cookie challenges can precede peer authentication.
                    if matches!(
                        Tunn::parse_incoming_packet(reply),
                        Ok(Packet::HandshakeResponse(_) | Packet::PacketData(_))
                    ) {
                        peer = Some(addr);
                        pending_peer = None;
                    }
                    let _ = socket.send_to(reply, addr).await;
                    while let TunnResult::WriteToNetwork(packet) =
                        tunnel.decapsulate(None, &[], &mut plain)
                    {
                        if let Some(peer) = peer {
                            let _ = socket.send_to(packet, peer).await;
                        }
                    }
                }
                TunnResult::WriteToTunnelV4(packet, _) => {
                    peer = Some(addr);
                    pending_peer = None;
                    if reflect(packet)
                        && let TunnResult::WriteToNetwork(reply) =
                            tunnel.encapsulate(packet, &mut wire)
                    {
                        let _ = socket.send_to(reply, addr).await;
                    }
                }
                _ => {}
            }
        }
    }
}

fn reflect(packet: &mut [u8]) -> bool {
    if packet.len() < 20 || packet[0] >> 4 != 4 {
        return false;
    }
    let header = usize::from(packet[0] & 15) * 4;
    if !(20..=packet.len()).contains(&header)
        || usize::from(u16::from_be_bytes([packet[2], packet[3]])) != packet.len()
        || packet[12..16] != [10, 7, 0, 2]
        || packet[16..20] != [10, 7, 0, 1]
    {
        return false;
    }
    // IPv4 and the TCP/UDP pseudo-header sum the same words in either order.
    packet[12..20].rotate_left(4);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use boringtun::x25519::{PublicKey, StaticSecret};

    fn checksum(bytes: &[u8]) -> u16 {
        let mut sum = bytes
            .chunks(2)
            .map(|pair| {
                u32::from(u16::from_be_bytes([
                    pair[0],
                    pair.get(1).copied().unwrap_or(0),
                ]))
            })
            .sum::<u32>();
        while sum > 0xffff {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        !(sum as u16)
    }

    fn transport_checksum(packet: &[u8]) -> u16 {
        let mut data = packet[12..20].to_vec();
        data.extend([0, packet[9]]);
        data.extend(((packet.len() - 20) as u16).to_be_bytes());
        data.extend(&packet[20..]);
        checksum(&data)
    }

    fn packet(protocol: u8, port: u16, payload: &[u8]) -> Vec<u8> {
        let mut packet = vec![
            0x45, 0, 0, 0, 0, 1, 0, 0, 64, protocol, 0, 0, 10, 7, 0, 2, 10, 7, 0, 1,
        ];
        packet.extend(50000u16.to_be_bytes());
        packet.extend(port.to_be_bytes());
        let offset = if protocol == 6 {
            packet.resize(40, 0);
            packet[32] = 0x50;
            packet[33] = if payload.is_empty() { 0x02 } else { 0x18 };
            packet.extend(payload);
            36
        } else {
            packet.extend((8 + payload.len() as u16).to_be_bytes());
            packet.extend([0, 0]);
            packet.extend(payload);
            26
        };
        let len = packet.len() as u16;
        packet[2..4].copy_from_slice(&len.to_be_bytes());
        let ip = checksum(&packet[..20]);
        packet[10..12].copy_from_slice(&ip.to_be_bytes());
        let transport = transport_checksum(&packet);
        packet[offset..offset + 2].copy_from_slice(&transport.to_be_bytes());
        packet
    }

    // spec: IOS-JIT-2
    #[test]
    fn swap_preserves_ipv4_tcp_and_udp_checksums() {
        for protocol in [6, 17] {
            let original = packet(protocol, 49152, &[1, 2, 3]);
            let mut reflected = original.clone();
            assert!(reflect(&mut reflected));
            assert_eq!(&reflected[..12], &original[..12]);
            assert_eq!(&reflected[12..20], &[10, 7, 0, 1, 10, 7, 0, 2]);
            assert_eq!(&reflected[20..], &original[20..]);
            assert_eq!(checksum(&reflected[..20]), 0);
            assert_eq!(transport_checksum(&reflected), 0);
        }
    }

    // spec: IOS-JIT-2
    #[test]
    fn rejects_other_addresses_ipv6_and_malformed_headers() {
        let mut ip = packet(6, 49152, &[]);
        for len in 0..20 {
            assert!(!reflect(&mut ip[..len]));
        }
        for (index, value) in [
            (0, 0x65),
            (0, 0x44),
            (0, 0x4f),
            (3, 19),
            (3, 41),
            (15, 3),
            (19, 2),
        ] {
            let mut bad = ip.clone();
            bad[index] = value;
            assert!(!reflect(&mut bad));
        }
    }

    // spec: IOS-JIT-2
    #[tokio::test]
    async fn missing_keys_or_busy_port_leave_the_vpn_path_available() {
        let occupied = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = occupied.local_addr().unwrap().port();
        let config = || {
            Some(Config {
                server_private_key: Zeroizing::new([1; 32]),
                client_public_key: [2; 32],
                port,
            })
        };
        let unreachable = "10.7.0.1 unreachable: timed out (connecting)";
        let fail = |why: &str| std::future::ready(Err::<(), _>(why.to_owned()));
        assert_eq!(
            with_loopback(None, fail(unreachable)).await.unwrap_err(),
            unreachable
        );
        assert_eq!(
            with_loopback(config(), async { Ok(49152) }).await,
            Ok(49152)
        );
        assert_eq!(
            with_loopback(config(), fail("Pair verify failed"))
                .await
                .unwrap_err(),
            "Pair verify failed"
        );
        let post_pairing = "RemotePairing tunnel connection failed: timed out";
        assert_eq!(
            with_loopback(config(), fail(post_pairing))
                .await
                .unwrap_err(),
            post_pairing
        );
        let message = with_loopback(config(), fail(unreachable))
            .await
            .unwrap_err();
        assert!(message.starts_with(&format!("WireGuard loopback port {port} unavailable: ")));
        assert!(message.ends_with(unreachable));
        drop(occupied);
        assert_eq!(
            with_loopback(config(), fail(unreachable))
                .await
                .unwrap_err(),
            unreachable
        );
    }

    // spec: IOS-JIT-2
    #[tokio::test]
    async fn loopback_handshake_burst_and_shutdown() {
        let client = StaticSecret::from([1; 32]);
        let server = StaticSecret::from([2; 32]);
        let client_public_key = PublicKey::from(&client).to_bytes();
        let config = |port| Config {
            server_private_key: Zeroizing::new(server.to_bytes()),
            client_public_key,
            port,
        };
        let reflector = Reflector::bind(config(0)).await.unwrap();
        let addr = reflector.socket.local_addr().unwrap();
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        socket.connect(addr).await.unwrap();
        let socket = std::sync::Arc::new(socket);
        let mut tunnel = Tunn::new(client, PublicKey::from(&server), None, None, 1, None);
        let exchange = async {
            let mut wire = [0; 2048];
            let mut plain = [0; 2048];
            // The first packet starts a handshake and waits in the client queue.
            let first = packet(17, 62078, &[1, 2, 3]);
            let TunnResult::WriteToNetwork(init) = tunnel.encapsulate(&first, &mut wire) else {
                panic!("missing handshake");
            };
            socket.send(init).await.unwrap();
            let len = socket.recv(&mut wire).await.unwrap();
            let mut result = tunnel.decapsulate(Some(addr.ip()), &wire[..len], &mut plain);
            while let TunnResult::WriteToNetwork(out) = result {
                socket.send(out).await.unwrap();
                result = tunnel.decapsulate(None, &[], &mut plain);
            }
            assert!(matches!(result, TunnResult::Done));

            // One full batch of concurrent connection attempts on a current-thread runtime.
            let mut expected = vec![first];
            let mut sends = tokio::task::JoinSet::new();
            let probes = (49152..49152 + 128).map(|port| packet(6, port, &[]));
            let streams = (0..16).map(|n| packet(6, 50001 + n % 4, &[n as u8; 1280]));
            for ip in probes.chain(streams) {
                let TunnResult::WriteToNetwork(out) = tunnel.encapsulate(&ip, &mut wire) else {
                    panic!("missing data");
                };
                let datagram = out.to_vec();
                let sender = socket.clone();
                sends.spawn(async move { sender.send(&datagram).await.unwrap() });
                expected.push(ip);
            }
            sends.join_all().await;
            for ip in &mut expected {
                assert!(reflect(ip));
            }
            while !expected.is_empty() {
                let len = socket.recv(&mut wire).await.unwrap();
                let TunnResult::WriteToTunnelV4(ip, _) =
                    tunnel.decapsulate(Some(addr.ip()), &wire[..len], &mut plain)
                else {
                    panic!("missing reflected packet")
                };
                let index = expected.iter().position(|item| item == ip).unwrap();
                expected.swap_remove(index);
            }
        };
        tokio::time::timeout(Duration::from_secs(5), reflector.during(exchange))
            .await
            .unwrap();
        // The app restarts but iOS leaves the WireGuard tunnel connected.
        for drop_first in [false, true] {
            let restarted = Reflector::bind(config(addr.port())).await.unwrap();
            let resume = async {
                let mut wire = [0; 2048];
                let mut plain = [0; 2048];
                let mut syn = packet(6, 49152, &[]);
                let TunnResult::WriteToNetwork(old) = tunnel.encapsulate(&syn, &mut wire) else {
                    panic!("expected data from the previous session");
                };
                socket.send(old).await.unwrap();
                if drop_first {
                    // Lose the first recovery request. Only the timer can send another.
                    let len = socket.recv(&mut wire).await.unwrap();
                    assert!(matches!(
                        Tunn::parse_incoming_packet(&wire[..len]),
                        Ok(Packet::HandshakeInit(_))
                    ));
                }
                let len = socket.recv(&mut wire).await.unwrap();
                let TunnResult::WriteToNetwork(response) =
                    tunnel.decapsulate(Some(addr.ip()), &wire[..len], &mut plain)
                else {
                    panic!("missing fresh handshake")
                };
                socket.send(response).await.unwrap();
                let len = socket.recv(&mut wire).await.unwrap();
                assert!(matches!(
                    tunnel.decapsulate(Some(addr.ip()), &wire[..len], &mut plain),
                    TunnResult::Done
                ));
                // TCP retransmits the first SYN after the new session is established.
                let TunnResult::WriteToNetwork(retry) = tunnel.encapsulate(&syn, &mut wire) else {
                    panic!("missing retransmission");
                };
                socket.send(retry).await.unwrap();
                let len = socket.recv(&mut wire).await.unwrap();
                let TunnResult::WriteToTunnelV4(ip, _) =
                    tunnel.decapsulate(Some(addr.ip()), &wire[..len], &mut plain)
                else {
                    panic!("missing reflection after restart")
                };
                assert!(reflect(&mut syn));
                assert_eq!(ip, syn);
            };
            tokio::time::timeout(Duration::from_secs(10), restarted.during(resume))
                .await
                .unwrap();
        }
    }
}
