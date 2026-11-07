// The inbound half of the sync protocol: a std::net HTTP server with six
// endpoints, mounted on a thread for the whole run while sync is enabled.
// Every endpoint that touches the workspace answers through the engine's
// job channel — the workspace itself is UI-thread property, so the socket
// threads never hold more than bytes.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::Sender;

const MAX_REQUEST_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_REQUEST_LINE_BYTES: usize = 4 * 1024;
const MAX_HEADER_LINE_BYTES: usize = 4 * 1024;
const MAX_HEADER_BYTES: usize = 16 * 1024;
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const MAX_ACTIVE_CONNECTIONS: usize = 8;

use super::engine::{DeviceInfo, Job, PeerRecord};

pub struct SyncServer {
    pub self_info: DeviceInfo,
    pub tx: Sender<Job>,
}

impl SyncServer {
    pub fn bind(port: u16) -> Result<TcpListener, String> {
        TcpListener::bind(("0.0.0.0", port)).map_err(|e| format!("sync bind: {e}"))
    }

    /// Serve forever on an already-bound listener (the caller spawns the
    /// thread; `services::lan_server` has the same shape).
    pub fn serve(&self, listener: TcpListener) {
        let active = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let previous = active.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            if previous >= MAX_ACTIVE_CONNECTIONS {
                active.fetch_sub(1, std::sync::atomic::Ordering::Release);
                let _ = respond_text(&stream, 503, "too many requests");
                continue;
            }
            let server = SyncServer {
                self_info: self.self_info.clone(),
                tx: self.tx.clone(),
            };
            let active = active.clone();
            std::thread::spawn(move || {
                let _ = server.handle(stream);
                active.fetch_sub(1, std::sync::atomic::Ordering::Release);
            });
        }
    }

    fn handle(&self, stream: TcpStream) -> std::io::Result<()> {
        stream.set_read_timeout(Some(REQUEST_TIMEOUT))?;
        stream.set_write_timeout(Some(REQUEST_TIMEOUT))?;
        let mut reader = BufReader::new(&stream);
        let request_line = match read_bounded_line(&mut reader, MAX_REQUEST_LINE_BYTES) {
            Ok(Some(line)) => line,
            Ok(None) => return Ok(()),
            Err(_) => return respond_text(&stream, 431, "request line too large or incomplete"),
        };
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let path = parts.next().unwrap_or("").to_string();
        let mut content_length = 0usize;
        let mut saw_content_length = false;
        let mut saw_transfer_encoding = false;
        let mut header_bytes = 0usize;
        loop {
            let line = match read_bounded_line(&mut reader, MAX_HEADER_LINE_BYTES) {
                Ok(Some(line)) => line,
                Ok(None) => return respond_text(&stream, 400, "incomplete request headers"),
                Err(_) => return respond_text(&stream, 431, "request headers too large or incomplete"),
            };
            header_bytes = header_bytes.saturating_add(line.len());
            if header_bytes > MAX_HEADER_BYTES {
                return respond_text(&stream, 431, "request headers too large");
            }
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if line.starts_with(' ') || line.starts_with('\t') {
                return respond_text(&stream, 400, "folded request headers are not supported");
            }
            let Some((name, value)) = line.split_once(':') else {
                return respond_text(&stream, 400, "malformed request header");
            };
            if name.eq_ignore_ascii_case("content-length") {
                let parsed = match value.trim().parse::<usize>() {
                    Ok(n) => n,
                    Err(_) => return respond_text(&stream, 400, "invalid content length"),
                };
                if saw_content_length && parsed != content_length {
                    return respond_text(&stream, 400, "conflicting content lengths");
                }
                content_length = parsed;
                saw_content_length = true;
            } else if name.eq_ignore_ascii_case("transfer-encoding") {
                saw_transfer_encoding = true;
            }
        }
        if saw_transfer_encoding {
            return respond_text(&stream, 400, "transfer encoding is not supported");
        }
        if content_length > MAX_REQUEST_BODY_BYTES {
            return respond_text(&stream, 413, "request body too large");
        }
        let mut body = vec![0u8; content_length];
        if content_length > 0 {
            reader.read_exact(&mut body)?;
        }
        let body = String::from_utf8_lossy(&body).into_owned();

        let path = path.split('?').next().unwrap_or("").to_string();
        let reply = match (&method[..], &path[..]) {
            ("GET", "/sync/info") => {
                respond_text(&stream, 200, &self.self_info.to_json())
            }
            ("GET", "/sync/snapshot") => match ask(&self.tx, |reply| Job::ExportSnapshot { reply }) {
                Some(snap) => respond_text(&stream, 200, &snap.to_json()),
                None => respond_text(&stream, 503, "the app is shutting down"),
            },
            ("POST", "/sync/snapshot") => {
                let ip = stream
                    .peer_addr()
                    .map(|a| a.ip().to_string())
                    .unwrap_or_default();
                let (status, text) = match SyncSnapshotIn::parse(&body) {
                    Ok(snap) => {
                        // the sender names itself in the snapshot; that is what
                        // the shadow for this merge is keyed by
                        let peer = PeerRecord {
                            id: snap.device_id.clone(),
                            name: snap.device.clone(),
                            kind: String::new(),
                            ip: ip.clone(),
                            port: stream
                                .peer_addr()
                                .map(|a| a.port())
                                .unwrap_or(crate::services::sync::SYNC_PORT),
                            paired: true,
                            last_seen: super::engine::now_unix(),
                            last_sync: String::new(),
                        };
                        match ask(&self.tx, |reply| Job::ApplyRemote {
                            peer,
                            snapshot: snap,
                            bytes: Vec::new(),
                            reply,
                        }) {
                            Some(Ok(merged)) => (200, merged.to_json()),
                            Some(Err(e)) => (409, e),
                            None => (503, "the app is shutting down".into()),
                        }
                    }
                    Err(e) => (400, e),
                };
                respond_text(&stream, status, &text)
            }
            ("GET", p) if p.starts_with("/sync/attachment/") => {
                let id = p
                    .strip_prefix("/sync/attachment/")
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
                match ask(&self.tx, |reply| Job::AttachmentBytes { id, reply }) {
                    Some(bytes) => respond_bytes(&stream, 200, &bytes),
                    None => respond_text(&stream, 404, "no such attachment"),
                }
            }
            ("POST", "/sync/hello") => {
                // Discovery's answer half: a hello arrives over unicast TCP —
                // the channel no Wi-Fi driver filters — carrying the sender's
                // card and coming from the sender's real address. Record the
                // sender, answer with this device's card. A hello never
                // triggers a hello: the answer is a response, not an
                // announcement (the same rule LocalSend's protocol names as
                // `announce: false`), so two devices cannot talk each other
                // into a loop, and the caller's next hello is a fresh exchange.
                let (status, text) = match DeviceInfo::from_json(&body) {
                    Ok(device) => {
                        let ip = stream
                            .peer_addr()
                            .map(|a| a.ip().to_string())
                            .unwrap_or_default();
                        let _ = self.tx.send(Job::Discovered { device, ip });
                        (200, self.self_info.to_json())
                    }
                    Err(e) => (400, e),
                };
                respond_text(&stream, status, &text)
            }
            ("POST", "/sync/pair") => {
                let (status, text) = match DeviceInfo::from_json(&body) {
                    Ok(device) => {
                        let ip = stream
                            .peer_addr()
                            .map(|a| a.ip().to_string())
                            .unwrap_or_default();
                        match ask(&self.tx, |reply| Job::InboundPair { device, ip, reply }) {
                            Some(true) => (200, "ok".into()),
                            _ => (503, "pairing refused".into()),
                        }
                    }
                    Err(e) => (400, e),
                };
                respond_text(&stream, status, &text)
            }
            ("GET", "/") | ("GET", "/sync") => respond_text(
                &stream,
                200,
                "Quire LAN sync\n\nGET  /sync/info             this device\nGET  /sync/snapshot       the workspace snapshot\nPOST /sync/snapshot       merge a snapshot and answer the merged one\nGET  /sync/attachment/<id> one attachment's bytes\nPOST /sync/pair           pair with the sending device\nPOST /sync/hello          discovery's unicast answer: record the sender, answer its card\n",
            ),
            _ => respond_text(&stream, 404, "not found"),
        };
        reply
    }
}

/// The request body of the snapshot endpoints — the same struct the pull
/// reads, parsed where the response is written so the error text can travel.
struct SyncSnapshotIn;

impl SyncSnapshotIn {
    fn parse(body: &str) -> Result<super::model::SyncSnapshot, String> {
        super::model::SyncSnapshot::from_json(body)
    }
}

/// Ask the UI thread and block on the answer. `make` builds the job around a
/// fresh reply channel; `None` means the app went away mid-request.
fn ask<T>(tx: &Sender<Job>, make: impl FnOnce(mpsc::Sender<T>) -> Job) -> Option<T> {
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    tx.send(make(reply_tx)).ok()?;
    reply_rx.recv().ok()
}

use std::sync::mpsc;

/// Read one UTF-8 line without allowing an unterminated peer to grow a String
/// without bound. The limit includes the terminating newline.
fn read_bounded_line<R: BufRead>(reader: &mut R, limit: usize) -> std::io::Result<Option<String>> {
    let mut bytes = Vec::with_capacity(limit.min(256));
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if bytes.is_empty() {
                return Ok(None);
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "unterminated HTTP line",
            ));
        }
        let end = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|index| index + 1)
            .unwrap_or(available.len());
        if bytes.len().saturating_add(end) > limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "HTTP line exceeds configured limit",
            ));
        }
        bytes.extend_from_slice(&available[..end]);
        let finished = available[end - 1] == b'\n';
        reader.consume(end);
        if finished {
            return String::from_utf8(bytes)
                .map(Some)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e));
        }
    }
}

fn respond_text(stream: &TcpStream, status: u16, body: &str) -> std::io::Result<()> {
    respond_bytes(stream, status, body.as_bytes())
}

fn respond_bytes(stream: &TcpStream, status: u16, body: &[u8]) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.0 {status} {reason}\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut s = stream;
    s.write_all(head.as_bytes())?;
    s.write_all(body)?;
    s.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::transport;
    use std::sync::mpsc::channel;
    use std::time::Duration;

    /// The discovery conversation, end to end over a real socket: the caller
    /// POSTs its card, the server answers 200 with *its* card, and the posted
    /// card lands on the job channel as a `Discovered` from the caller's own
    /// address — the one fact a unicast request carries that a filtered
    /// broadcast never could.
    #[test]
    fn a_hello_answers_its_card_and_records_the_sender() {
        let listener = SyncServer::bind(0).unwrap();
        let port = listener.local_addr().unwrap().port();
        let me = DeviceInfo {
            id: "server-device".into(),
            name: "Server".into(),
            kind: "test".into(),
            port: 5878,
        };
        let (job_tx, job_rx) = channel();
        let server = SyncServer {
            self_info: me.clone(),
            tx: job_tx,
        };
        std::thread::spawn(move || server.serve(listener));

        let visitor = DeviceInfo {
            id: "visitor-device".into(),
            name: "Visitor".into(),
            kind: "test".into(),
            port: 5878,
        };
        let (status, body) =
            transport::http_post("127.0.0.1", port, "/sync/hello", &visitor.to_json(), Duration::from_secs(5))
                .expect("hello the server");
        assert_eq!(status, 200, "a hello answers itself: {body}");
        let answered = DeviceInfo::from_json(&body).expect("the answer parses");
        assert_eq!(answered, me, "the answer is the server's own card");

        match job_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Job::Discovered { device, ip }) => {
                assert_eq!(device, visitor, "the posted card is what travelled");
                assert_eq!(ip, "127.0.0.1", "the sender's address came from the socket");
            }
            Ok(_) => panic!("a hello records the sender, and nothing else arrived first"),
            Err(e) => panic!("no job arrived for the hello: {e}"),
        }
    }

    /// A body that is not a device card is refused loudly, not silently
    /// recorded: a foreign packet on this port must never become a peer row.
    #[test]
    fn a_hello_with_an_unreadable_body_is_a_400() {
        let listener = SyncServer::bind(0).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (job_tx, _job_rx) = channel();
        let server = SyncServer {
            self_info: DeviceInfo {
                id: "server-device".into(),
                name: "Server".into(),
                kind: "test".into(),
                port: 5878,
            },
            tx: job_tx,
        };
        std::thread::spawn(move || server.serve(listener));

        let (status, _body) =
            transport::http_post("127.0.0.1", port, "/sync/hello", "{not a card", Duration::from_secs(5))
                .expect("the refusal still answers");
        assert_eq!(status, 400);
    }

    /// The legacy pairing handshake still answers 200 and hands the sender to
    /// the job channel. This route has no UI behind it any more (ADR-0029
    /// admits a heard device outright), but it is the wire the loopback test
    /// and any older build speak — a route that quietly disappears from the
    /// match reads as a 404 on the far side, which is exactly how it was
    /// caught: this test exists because an edit once dropped the arm between
    /// the hello route and the index page.
    #[test]
    fn a_pair_request_answers_and_records_the_sender() {
        let listener = SyncServer::bind(0).unwrap();
        let port = listener.local_addr().unwrap().port();
        let me = DeviceInfo {
            id: "server-device".into(),
            name: "Server".into(),
            kind: "test".into(),
            port: 5878,
        };
        let (job_tx, job_rx) = channel();
        let server = SyncServer {
            self_info: me,
            tx: job_tx,
        };
        std::thread::spawn(move || server.serve(listener));

        let visitor = DeviceInfo {
            id: "visitor-device".into(),
            name: "Visitor".into(),
            kind: "test".into(),
            port: 5878,
        };
        // The request runs on its own thread: `/sync/pair` answers through
        // `ask`, which blocks the connection until the job's receiver replies —
        // the same shape the loopback test pumps for. Requesting inline would
        // deadlock the test against its own server.
        let poster = std::thread::spawn(move || {
            transport::http_post(
                "127.0.0.1",
                port,
                "/sync/pair",
                &visitor.to_json(),
                Duration::from_secs(5),
            )
        });
        let answer = job_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the pair job arrives");

        match answer {
            Job::InboundPair { device, ip, reply } => {
                assert_eq!(
                    device,
                    DeviceInfo {
                        id: "visitor-device".into(),
                        name: "Visitor".into(),
                        kind: "test".into(),
                        port: 5878,
                    }
                );
                assert_eq!(ip, "127.0.0.1");
                let _ = reply.send(true);
            }
            _ => panic!("a pair request hands the sender to InboundPair"),
        }
        let (status, body) = poster
            .join()
            .expect("the request thread ends")
            .expect("the pair request answers");
        assert_eq!(status, 200, "{body}");
    }
}
