// The client halves: a blocking HTTP/1.0 request good enough for the four
// endpoints the sync server speaks, and the UDP discovery pair (an announcer
// that broadcasts this device's info, a listener that reports the peers it
// hears). Same dependency discipline as `services::lan_server`: std::net and
// nothing else, so the Android `.so` links it without a TLS story.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpStream, UdpSocket};
use std::sync::mpsc::Sender;
use std::time::Duration;

use super::engine::{DeviceInfo, Job};
use super::{DISCOVERY_MULTICAST_GROUP, DISCOVERY_PORT, SYNC_PORT};

/// How long a hello may take before the answer is worthless — a device that
/// needs longer than this on its own LAN is a device the next beat finds
/// again anyway.
const HELLO_TIMEOUT: Duration = Duration::from_secs(3);

fn connect(host: &str, port: u16, timeout: Duration, io: Duration) -> Result<TcpStream, String> {
    let addr = (host, port);
    let stream = TcpStream::connect_timeout(
        &std::net::ToSocketAddrs::to_socket_addrs(&addr)
            .map_err(|e| e.to_string())?
            .next()
            .ok_or_else(|| format!("{host}:{port} resolved to nothing"))?,
        timeout,
    )
    .map_err(|e| connect_error(host, port, &e))?;
    stream.set_read_timeout(Some(io)).ok();
    stream.set_write_timeout(Some(io)).ok();
    Ok(stream)
}

/// A connect failure, with the one hint that saves the next hour of reading
/// raw numbers: WSAEACCES (10013) is Windows saying *a firewall refused the
/// socket*, not the peer refusing the connection. The desktop's sync log
/// showed「connect 192.168.88.158:5878: … (os error 10013)」for a phone that
/// answered every probe through the proxy — the cause was a third-party
/// firewall, and the message gave no way to know that.
fn connect_error(host: &str, port: u16, error: &std::io::Error) -> String {
    let hint = if cfg!(windows) && error.raw_os_error() == Some(10013) {
        " — a local firewall or security app is blocking Quire's LAN access"
    } else {
        ""
    };
    format!("connect {host}:{port}: {error}{hint}")
}

/// One GET. The sync server always answers with a Content-Length body, so
/// the response is read to that length rather than to EOF.
///
/// `io` bounds each socket read once connected — a probe that must fail fast
/// on a peer that accepts the handshake but never speaks (a frozen process's
/// kernel still answers TCP) passes a short one; bulk transfers keep the
/// long default, because a peer that is actively merging simply reads slowly.
pub fn http_get(host: &str, port: u16, path: &str, timeout: Duration) -> Result<(u16, Vec<u8>), String> {
    http_get_io(host, port, path, timeout, Duration::from_secs(30))
}

pub fn http_get_io(
    host: &str,
    port: u16,
    path: &str,
    timeout: Duration,
    io: Duration,
) -> Result<(u16, Vec<u8>), String> {
    let mut stream = connect(host, port, timeout, io)?;
    let req = format!("GET {path} HTTP/1.0\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("write: {e}"))?;
    read_response(stream)
}

/// One POST with a UTF-8 body; the answer is read as text.
pub fn http_post(
    host: &str,
    port: u16,
    path: &str,
    body: &str,
    timeout: Duration,
) -> Result<(u16, String), String> {
    http_post_io(host, port, path, body, timeout, Duration::from_secs(30))
}

pub fn http_post_io(
    host: &str,
    port: u16,
    path: &str,
    body: &str,
    timeout: Duration,
    io: Duration,
) -> Result<(u16, String), String> {
    let mut stream = connect(host, port, timeout, io)?;
    let req = format!(
        "POST {path} HTTP/1.0\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("write: {e}"))?;
    let (status, bytes) = read_response(stream)?;
    Ok((status, String::from_utf8_lossy(&bytes).into_owned()))
}

fn read_response(stream: TcpStream) -> Result<(u16, Vec<u8>), String> {
    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader
        .read_line(&mut status_line)
        .map_err(|e| format!("read status: {e}"))?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("bad status line: {status_line:?}"))?;
    let mut content_length: Option<usize> = None;
    loop {
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .map_err(|e| format!("read header: {e}"))?;
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some(v) = line
            .strip_prefix("Content-Length:")
            .or_else(|| line.strip_prefix("content-length:"))
        {
            content_length = v.trim().parse().ok();
        }
    }
    let mut body = Vec::new();
    match content_length {
        Some(len) => {
            reader
                .take(len as u64)
                .read_to_end(&mut body)
                .map_err(|e| format!("read body: {e}"))
        }
        None => reader
            .read_to_end(&mut body)
            .map_err(|e| format!("read body: {e}")),
    }?;
    Ok((status, body))
}

/// This host's LAN address, as the kernel routes it — a UDP socket `connect`ed
/// to a public endpoint without a single byte sent: the kernel resolves the
/// route and hands back the local end, which is the address a peer on the LAN
/// reaches and the interface a broadcast should leave by. `None` when there is
/// no route out (an internet-free LAN among the cases) and the caller binds
/// the wildcard instead.
fn lan_bind_addr() -> Option<String> {
    let sock = UdpSocket::bind(("0.0.0.0", 0)).ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    Some(sock.local_addr().ok()?.ip().to_string())
}

/// Broadcast this device's info every `interval` until the process ends.
/// A datagram that fails (no Wi-Fi, airplane mode) just skips a beat — the
/// loop is deliberately dumb so it can run forever.
///
/// Every beat takes both roads: limited broadcast for the networks that pass
/// it, and the [`DISCOVERY_MULTICAST_GROUP`] for the drivers that filter
/// broadcast but pass a subscribed group. A send that fails on one road still
/// goes out on the other, and the loop does not care which — the listener
/// joins the group itself, so no road needs coordinating with anything.
///
/// The socket binds the LAN address ([`lan_bind_addr`]) rather than the
/// wildcard when it can. A wildcard-bound limited broadcast leaves by
/// Windows' idea of the sending interface, which on a machine with virtual
/// adapters need not be the LAN — the beat then never reaches a peer that is
/// sitting right there (this was a real failure: bound to nothing, a desktop
/// on ***REMOVED*** announced into a WSL vEthernet while the tablet on the
/// same Wi-Fi heard nothing). Bound to the LAN address, the beat leaves the
/// interface the peers actually share.
pub fn spawn_announcer(info: DeviceInfo, interval: Duration) {
    std::thread::Builder::new()
        .name("sync-announce".into())
        .spawn(move || {
            let bind = lan_bind_addr();
            let socket = match bind.as_deref() {
                Some(ip) => UdpSocket::bind((ip, 0)),
                None => UdpSocket::bind(("0.0.0.0", 0)),
            };
            let socket = match socket {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("quire: sync discovery announce unavailable ({e})");
                    return;
                }
            };
            socket.set_broadcast(true).ok();
            // The beat is for others; hearing it back is this device's own
            // id filtered anyway, but not sending it is cheaper than parsing it.
            socket.set_multicast_loop_v4(false).ok();
            let payload = info.to_json();
            loop {
                let _ = socket.send_to(
                    payload.as_bytes(),
                    ("255.255.255.255", DISCOVERY_PORT),
                );
                let _ = socket.send_to(
                    payload.as_bytes(),
                    (DISCOVERY_MULTICAST_GROUP, DISCOVERY_PORT),
                );
                std::thread::sleep(interval);
            }
        })
        .ok();
}

/// Listen for announcements and hand every one that is not this device to
/// `on_seen` (device, ip). One thread for the life of the process.
pub fn spawn_listener(self_id: String, on_seen: impl Fn(DeviceInfo, String) + Send + 'static) {
    std::thread::Builder::new()
        .name("sync-listen".into())
        .spawn(move || {
            let socket = match UdpSocket::bind(("0.0.0.0", DISCOVERY_PORT)) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("quire: sync discovery listen unavailable ({e})");
                    return;
                }
            };
            // The second road in. Joining is best effort: when no interface
            // answers (a network that suppresses group membership), broadcast
            // reception is what remains — exactly what this socket did before
            // the group existed. A device that filters broadcast but passes
            // the group is the case the join is here for.
            let _ = socket.join_multicast_v4(&DISCOVERY_MULTICAST_GROUP, &Ipv4Addr::UNSPECIFIED);
            let mut buf = [0u8; 2048];
            loop {
                let (n, from) = match socket.recv_from(&mut buf) {
                    Ok(v) => v,
                    Err(_) => {
                        std::thread::sleep(Duration::from_secs(1));
                        continue;
                    }
                };
                let Ok(text) = std::str::from_utf8(&buf[..n]) else {
                    continue;
                };
                let Ok(device) = DeviceInfo::from_json(text) else {
                    continue;
                };
                if device.id == self_id {
                    continue;
                }
                on_seen(device, from.ip().to_string());
            }
        })
        .ok();
}

/// Answer an announcement the way it begs to be answered: a unicast hello to
/// the announcer's HTTP server, carrying this device's own card.
///
/// Discovery used to be two blind broadcasts — each side visible only when the
/// *other* side's beat arrived, so a driver that filters broadcast (and
/// Android's do, unless the shell holds the multicast lock) left one device
/// announcing into the void and the other hearing nothing either. The hello
/// turns one received beat into a conversation. Whoever hears a beat speaks
/// over TCP — a channel no Wi-Fi driver filters — to the announcer's own
/// server; that server records the sender and answers with its card, and the
/// caller records the answer. A single packet landing in either direction is
/// therefore enough for both sides to hold each other, fresh.
///
/// One hello per beat, not one per exchange: the throttle in the caller keeps
/// this at one POST per quiet window per peer, and the server's answer never
/// triggers a hello of its own — the reply is a response, not an announcement,
/// which is what keeps two devices from talking each other into a loop.
pub fn hello_peer(me: &DeviceInfo, device: &DeviceInfo, ip: &str, jobs: &Sender<Job>) {
    let me = me.clone();
    let device = device.clone();
    let ip = ip.to_string();
    let jobs = jobs.clone();
    std::thread::Builder::new()
        .name("sync-hello".into())
        .spawn(move || {
            // A code without a port names [`SYNC_PORT`]; an announcement always
            // carries one, but a QR-built card may not — same door, same rule.
            let port = if device.port == 0 { SYNC_PORT } else { device.port };
            let answer = match http_post(&ip, port, "/sync/hello", &me.to_json(), HELLO_TIMEOUT) {
                Ok((200, body)) => DeviceInfo::from_json(&body).ok(),
                _ => None,
            };
            if let Some(seen) = answer {
                // The card from the answer, keyed by the address it was asked
                // at — the sender's real LAN address, which is the one fact a
                // broadcast datagram also carries. `via_hello: true`: first
                // contact made by unicast starts the stranger on the
                // unpaired TTLs, not a permanent row (engine.rs).
                let _ = jobs.send(Job::Discovered {
                    device: seen,
                    ip,
                    via_hello: true,
                });
            }
        })
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The response reader against a hand-rolled HTTP/1.0 reply — the same
    /// bytes `services::lan_server`-style servers put on the wire. The
    /// server half reads the request first and drains the socket after
    /// answering, so the reply is delivered rather than RST away.
    #[test]
    fn reads_a_content_length_body() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 1024];
            let _ = stream.read(&mut request);
            let _ = stream.write_all(
                b"HTTP/1.0 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 5\r\n\r\nhello",
            );
            let _ = stream.flush();
            // keep the connection open until the client is done reading
            let mut rest = Vec::new();
            let _ = stream.read_to_end(&mut rest);
        });
        let (status, body) = http_get("127.0.0.1", port, "/", Duration::from_secs(5)).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, b"hello");
    }

    /// A peer that completes the TCP handshake and then says nothing — the
    /// exact signature of a frozen process, whose kernel accepts the
    /// connection while its userspace never runs — is told apart from a peer
    /// that is merely slow by the read timeout, and the read timeout is
    /// actually honored: the request fails inside the window instead of
    /// hanging on the transport's slow default.
    #[test]
    fn a_silent_peer_fails_inside_the_io_window() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        // Accept and hold — never write a byte.
        std::thread::spawn(move || {
            let socket = listener.accept().unwrap();
            std::thread::sleep(Duration::from_secs(10));
            drop(socket);
        });

        let started = std::time::Instant::now();
        let result = http_get_io("127.0.0.1", port, "/", Duration::from_secs(5), Duration::from_millis(800));
        assert!(
            result.is_err(),
            "a peer that never speaks must fail, not hang: {result:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the read timeout bounds the wait, not the 30s default: {:?}",
            started.elapsed()
        );
    }
}
