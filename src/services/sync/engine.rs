// The engine: who is on the network, who is trusted, and the loop that keeps
// two workspaces converged.
//
// Threads (all plain std, all started by `start`):
//   the HTTP server   — the inbound endpoints (`super::server`)
//   the announcer     — UDP broadcast every few seconds (`super::transport`)
//   the listener      — peers heard on the wire → `Job::Discovered`
//   the worker        — runs one pull-merge-push cycle per `Cmd::SyncWith`
//
// Everything that touches the workspace (an Rc, UI-thread property) crosses
// the `Job` channel to `install`'s Slint timer instead — the same shape the
// flush service would use if it needed the document and did not have the
// repository instead.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::model::SyncSnapshot;
use super::server::SyncServer;
use super::{transport, SYNC_PORT};

/// How this device announces itself. `id` is stable across runs (a settings
/// row), so a rename or a DHCP change does not orphan a pairing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    /// "windows" / "android" / "linux" / "macos" / "other"
    pub kind: String,
    pub port: u16,
}

impl DeviceInfo {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    pub fn from_json(s: &str) -> Result<DeviceInfo, String> {
        serde_json::from_str(s).map_err(|e| format!("bad device info: {e}"))
    }

    pub fn kind() -> String {
        if cfg!(target_os = "android") {
            "android".into()
        } else if cfg!(target_os = "windows") {
            "windows".into()
        } else if cfg!(target_os = "macos") {
            "macos".into()
        } else if cfg!(target_os = "linux") {
            "linux".into()
        } else {
            "other".into()
        }
    }

    /// A readable default: the machine's name, or a kind + short id.
    pub fn default_name(_id: &str) -> String {
        let host = std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .unwrap_or_default();
        if !host.is_empty() && host != "localhost" {
            return host;
        }
        format!("Quire ({})", DeviceInfo::kind())
    }
}

/// One line of the peers table, persisted as a settings row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeerRecord {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub ip: String,
    pub port: u16,
    pub paired: bool,
    /// Unix seconds of the last announcement seen (0 = never).
    pub last_seen: u64,
    /// RFC 3339 of the last successful sync ("" = never).
    pub last_sync: String,
}

/// One line of the sync log, newest last, capped by the writer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogLine {
    pub at: String,
    pub peer: String,
    pub ok: bool,
    pub message: String,
}

/// A job for the UI thread. Every variant carries its own reply channel so
/// the background side can block until the workspace answered.
pub enum Job {
    /// The full snapshot of this device's workspace.
    ExportSnapshot {
        reply: Sender<SyncSnapshot>,
    },
    /// The ids of the attachments this device already stores.
    ListLocalAttachments {
        reply: Sender<Vec<u64>>,
    },
    /// Merge a peer's snapshot into the session (fetching the attachment
    /// bytes it brought along) and answer the merged snapshot.
    ApplyRemote {
        /// Who the snapshot came from — the shadow it merges against is keyed
        /// by this id, so it has to travel with the rows.
        peer: PeerRecord,
        snapshot: SyncSnapshot,
        bytes: Vec<(u64, Vec<u8>)>,
        reply: Sender<Result<SyncSnapshot, String>>,
    },
    /// The raw bytes of one of this device's attachments.
    AttachmentBytes {
        id: u64,
        reply: Sender<Vec<u8>>,
    },
    /// A device asked to pair; true accepts it.
    InboundPair {
        device: DeviceInfo,
        ip: String,
        reply: Sender<bool>,
    },
    /// A device was heard on the wire (or probed by hand). `via_hello` marks
    /// the unicast `/sync/hello` route: the only discovery channel a
    /// broadcast-filtered phone has, and the one route a one-off probe — a
    /// script, a port scanner — can also speak. A hello from a device the
    /// book has never met records it **unpaired**: it becomes a full peer on
    /// its first successful round (the promotion lives in the shells), and
    /// otherwise evaporates on the TTLs below instead of squatting in the
    /// book forever.
    Discovered {
        device: DeviceInfo,
        ip: String,
        via_hello: bool,
    },
    /// A push-only round's answer: the peer merged this side's snapshot and
    /// the answered state is what both sides now agree on. The shell writes
    /// it and stores it as this peer's shadow.
    ApplyMerged {
        peer: PeerRecord,
        snapshot: SyncSnapshot,
        reply: Sender<Result<SyncSnapshot, String>>,
    },
    /// A pairing just completed (this side asked, or answered a request):
    /// the peer becomes trusted and is written to the peers table.
    Paired {
        device: DeviceInfo,
        ip: String,
    },
    /// A sync attempt finished; the caller writes the peer row and the log.
    SyncDone {
        peer_id: String,
        ok: bool,
        message: String,
    },
    /// The periodic tick; the pump decides whether anyone is due.
    AutoTick,
}

/// A command from the UI thread to the worker.
pub enum Cmd {
    /// Run a full pull-merge-push against one peer.
    SyncWith(PeerRecord),
    /// Push this side's snapshot only: the peer merges, applies, and answers
    /// the agreed state, which this side adopts — one request instead of the
    /// full round's pull-and-push.
    PushWith(PeerRecord),
    /// Ask a discovered device to pair (a POST to its /sync/pair).
    PairWith(PeerRecord),
}

pub struct Engine {
    pub self_info: DeviceInfo,
    pub jobs: Sender<Job>,
    pub cmds: Sender<Cmd>,
}

/// Timestamp helpers shared by the pump.
pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn now_rfc3339() -> String {
    // Readable without a date crate: a civil-from-days conversion of the
    // unix second into UTC ("2026-09-23 14:05"). The peers table shows this
    // string, so the format is for a reader, not for a parser.
    let secs = now_unix() as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (h, m) = (rem / 3600, (rem % 3600) / 60);
    // Howard Hinnant's civil_from_days
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    format!("{year:04}-{month:02}-{d:02} {h:02}:{m:02}")
}

/// Peer-book lifetimes. A book row is a cache of "this device was on this
/// LAN speaking this protocol", not a contract — a row that has not been
/// heard from in days is a guess about an address that DHCP may have
/// reassigned, and dialing stale rows on every write-kick is why the
/// real-time push used to queue behind a wall of two-second timeouts.
///
/// Three numbers, one direction (a row only ever ages out; any sighting
/// resets it):
/// - [`PEER_UNPAIRED_TTL_SECS`] — a hello-only stranger (never yet had one
///   successful round) vanishes a day after its last sighting.
/// - [`PEER_STALE_SECS`] — even a paired row stops being dialed by the
///   automatic rounds after a week of silence; the device's own return
///   (its beats, its reconcile round) recovers everything a skipped push
///   would have carried.
/// - [`PEER_PRUNE_SECS`] — two weeks of silence and the row leaves the book
///   entirely; a reinstall mints a new id anyway.
pub const PEER_UNPAIRED_TTL_SECS: u64 = 24 * 3600;
pub const PEER_STALE_SECS: u64 = 7 * 24 * 3600;
pub const PEER_PRUNE_SECS: u64 = 14 * 24 * 3600;

/// How fresh an unpaired row must be for the automatic rounds to dial it:
/// a hello just arrived means the peer is demonstrably there, and one round
/// is what promotes it. A stale unpaired row is a probe's residue.
const PEER_FRESH_SECS: u64 = 60;

/// Whether an **automatic** round may dial this row now. The manual 刷新 is
/// deliberately not filtered by this — the press is the user's will, stated.
pub fn auto_round_eligible(peer: &PeerRecord, now: u64) -> bool {
    if peer.last_seen == 0 {
        // Never heard from: a hand-entered address. Dialing it is the intent
        // the pairing stated; there is nothing to time out except the intent.
        return peer.paired;
    }
    let age = now.saturating_sub(peer.last_seen);
    if age >= PEER_STALE_SECS {
        return false;
    }
    if !peer.paired && age >= PEER_FRESH_SECS {
        return false;
    }
    true
}

/// The book minus its dead rows: anything silent for [`PEER_PRUNE_SECS`],
/// and the hello-only strangers that outlived [`PEER_UNPAIRED_TTL_SECS`].
/// Called by the shells when they next write the book; a row that is simply
/// *stale* (but paired and under two weeks) stays — the 同步 page is also
/// the record of what one has synced with.
pub fn prune_peers(peers: Vec<PeerRecord>, now: u64) -> Vec<PeerRecord> {
    peers
        .into_iter()
        .filter(|peer| {
            if peer.last_seen == 0 {
                return true;
            }
            let age = now.saturating_sub(peer.last_seen);
            if age >= PEER_PRUNE_SECS {
                return false;
            }
            !(!peer.paired && age >= PEER_UNPAIRED_TTL_SECS)
        })
        .collect()
}

/// The book minus this device's own row.
///
/// A peer book is keyed by the device id, and one machine can end up carrying
/// its own id: a QR code read from itself, a settings import, or an old build
/// that paired before the discovery listener compared ids. Such a row is not
/// a peer — dialling it merges this workspace with itself, logs a successful
/// round every minute, and keeps the row fresh through `ApplyRemote`, so the
/// self-loop feeds itself forever. Every shell filters the book through here
/// before it is read or dialled; a row that is already on disk disappears the
/// next time the book is written.
pub fn drop_self(peers: Vec<PeerRecord>, self_id: &str) -> Vec<PeerRecord> {
    if self_id.is_empty() {
        return peers;
    }
    peers
        .into_iter()
        .filter(|peer| peer.id != self_id)
        .collect()
}

/// How long the server thread retries its bind before giving up. A previous
/// session's ghost — its job channel dead, its server exiting on the next
/// probe — holds the port for at most one probe window; a fresh engine that
/// starts inside that window waits here rather than running engine-less.
const BIND_RETRY_SECS: u64 = 120;

impl Engine {
    /// Start the four threads. Called once per run from the controller with
    /// the channel ends the pump will drain. Returns the command channel the
    /// pump uses to ask the worker for a sync cycle.
    pub fn start(self_info: DeviceInfo, jobs: Sender<Job>) -> Sender<Cmd> {
        // windows: keep the firewall from asking about every build. The
        // check is quiet and quick in the common case (the rules already
        // exist); only the very first run ever shows a UAC dialog. It runs
        // beside the bind below, so the old per-executable prompt may still
        // appear this once — from the next build on, the port rules cover
        // every exe path this app will ever live at.
        #[cfg(windows)]
        std::thread::Builder::new()
            .name("sync-firewall".into())
            .spawn(super::firewall::ensure_rules)
            .ok();

        // inbound HTTP. The bind retries: the port may be held by the ghost
        // of a previous session (see the shutdown flag on `SyncServer`) — the
        // ghost exits on the next peer probe, and this thread takes over
        // rather than leaving a running engine without a server.
        let server = super::server::SyncServer::new(self_info.clone(), jobs.clone());
        std::thread::Builder::new()
            .name("sync-server".into())
            .spawn(move || {
                let started = std::time::Instant::now();
                let listener = loop {
                    match SyncServer::bind(SYNC_PORT) {
                        Ok(listener) => break Ok(listener),
                        Err(e) => {
                            if started.elapsed().as_secs() >= BIND_RETRY_SECS {
                                break Err(e);
                            }
                            std::thread::sleep(Duration::from_secs(2));
                        }
                    }
                };
                match listener {
                    Ok(listener) => server.serve(listener),
                    Err(e) => eprintln!("quire: sync server not started: {e}"),
                }
            })
            .ok();

        // discovery: announce + listen
        transport::spawn_announcer(self_info.clone(), Duration::from_secs(4));
        let jobs_listen = jobs.clone();
        let me = self_info.clone();
        let hellos: Mutex<HashMap<String, Instant>> = Mutex::new(HashMap::new());
        transport::spawn_listener(self_info.id.clone(), move |device, ip| {
            let _ = jobs_listen.send(Job::Discovered {
                device: device.clone(),
                ip: ip.clone(),
                via_hello: false,
            });
            // A heard beat is also a question to answer: speak over TCP so a
            // peer whose own beats never arrive — a filtered broadcast, the
            // ordinary case on a phone without the multicast lock — still
            // learns this device, and the answer re-learns its card fresh.
            // Throttled to one exchange per quiet window, because the beat
            // itself arrives every four seconds and one hello per twenty is
            // all the freshness the sixty-second window needs.
            let due = hellos
                .lock()
                .map(|mut last| hello_due(&mut last, &device.id, Instant::now()))
                .unwrap_or(false);
            if due {
                transport::hello_peer(&me, &device, &ip, &jobs_listen);
            }
        });

        // the worker: one sync cycle at a time *per peer*, peers in parallel.
        // A round against a dead address holds its own thread and nothing
        // else; the alive device the user is waiting for no longer queues
        // behind a wall of two-second timeouts. The workspace steps the
        // rounds need still cross the one job channel, so the pump serializes
        // them exactly as before — the parallelism is in the wire waits only.
        let (cmd_tx, cmd_rx): (Sender<Cmd>, Receiver<Cmd>) = std::sync::mpsc::channel();
        let jobs_worker = jobs.clone();
        let me = self_info.clone();
        std::thread::Builder::new()
            .name("sync-worker".into())
            .spawn(move || {
                while let Ok(cmd) = cmd_rx.recv() {
                    let jobs_round = jobs_worker.clone();
                    let me_round = me.clone();
                    std::thread::Builder::new()
                        .name("sync-round".into())
                        .spawn(move || match cmd {
                            Cmd::SyncWith(peer) => sync_with(&peer, &jobs_round),
                            Cmd::PushWith(peer) => push_with(&peer, &jobs_round),
                            Cmd::PairWith(peer) => pair_with(&me_round, &peer, &jobs_round),
                        })
                        .ok();
                }
            })
            .ok();
        cmd_tx
    }
}

/// Ask a discovered peer to pair: one POST with this device's own info. Both
/// sides end up with the other in their peers table — that is the whole
/// handshake (trust on the first exchange; a code would only matter on a
/// network the user does not already control).
fn pair_with(me: &DeviceInfo, peer: &PeerRecord, jobs: &Sender<Job>) {
    match transport::http_post(
        &peer.ip,
        peer.port,
        "/sync/pair",
        &me.to_json(),
        Duration::from_secs(5),
    ) {
        Ok((200, _)) => {
            let _ = jobs.send(Job::Paired {
                device: DeviceInfo {
                    id: peer.id.clone(),
                    name: peer.name.clone(),
                    kind: peer.kind.clone(),
                    port: peer.port,
                },
                ip: peer.ip.clone(),
            });
        }
        Ok((status, body)) => {
            let _ = jobs.send(Job::SyncDone {
                peer_id: peer.id.clone(),
                ok: false,
                message: format!("{}: pairing answered {status}: {body}", peer.name),
            });
        }
        Err(e) => {
            let _ = jobs.send(Job::SyncDone {
                peer_id: peer.id.clone(),
                ok: false,
                message: format!("{}: {e}", peer.name),
            });
        }
    }
}

/// One pull-merge-push cycle against a peer, run on the worker thread. The
/// workspace steps happen on the peer's own UI thread through `Job`s; this
/// thread only moves bytes.

/// One push-only cycle against a peer, run on the worker thread.
///
/// The full round is pull-merge-push: the peer exports its whole workspace,
/// this side merges, and the merged state travels back. Real-time pushes fire
/// on every settled keystroke, and exporting a big library twice per round on
/// a phone's CPU is the difference between "arrived" and "arrived eventually"
/// — so the write-triggered round pushes only: this side's snapshot goes out,
/// the peer merges it against its own shadow for us, applies the agreement,
/// and **answers the agreed state**, which this side adopts too. One request,
/// one merge on each end, both libraries converged — the pull half of the
/// round was pure overhead for a change this side already knows.
///
/// The answer is parsed rather than trusted: it keys this side's shadow, so a
/// body that does not parse fails the round instead of silently shifting the
/// merge base. The probe is the same short-window one `sync_with` uses.
fn push_with(peer: &PeerRecord, jobs: &Sender<Job>) {
    let fail = |msg: String| {
        let _ = jobs.send(Job::SyncDone {
            peer_id: peer.id.clone(),
            ok: false,
            message: msg,
        });
    };

    // ① the peer is alive and is who we paired with
    let (status, info_body) = match transport::http_get_io(
        &peer.ip,
        peer.port,
        "/sync/info",
        Duration::from_secs(2),
        Duration::from_secs(3),
    ) {
        Ok(v) => v,
        Err(e) => return fail(format!("{}: {e}", peer.name)),
    };
    if status != 200 {
        return fail(format!("{}: info answered {status}", peer.name));
    }
    let info = match DeviceInfo::from_json(&String::from_utf8_lossy(&info_body)) {
        Ok(v) => v,
        Err(e) => return fail(e),
    };
    if info.id != peer.id {
        return fail(format!(
            "{}: answered as {} — the address moved to another device",
            peer.name, info.name
        ));
    }

    // ② the snapshot this side is pushing
    let (tx, rx) = std::sync::mpsc::channel();
    if jobs.send(Job::ExportSnapshot { reply: tx }).is_err() {
        return fail("the app is shutting down".into());
    }
    let snapshot = match rx.recv() {
        Ok(v) => v,
        Err(_) => return fail("the app is shutting down".into()),
    };

    // ③ the push: the peer merges and applies, and answers the agreement
    let (status, answer_body) = match transport::http_post(
        &peer.ip,
        peer.port,
        "/sync/snapshot",
        &snapshot.to_json(),
        Duration::from_secs(120),
    ) {
        Ok(v) => v,
        Err(e) => return fail(format!("{}: {e}", peer.name)),
    };
    if status != 200 {
        return fail(format!(
            "{name}: push answered {status}: {answer}",
            name = peer.name,
            answer = answer_body
        ));
    }
    let answer = match SyncSnapshot::from_json(&answer_body) {
        Ok(v) => v,
        Err(e) => return fail(format!("{}: push answer unreadable: {e}", peer.name)),
    };

    // ④ adopt the agreement here as well, and key this side's shadow by it —
    //    the write half runs on the shell, where the workspace lives.
    let (tx, rx) = std::sync::mpsc::channel();
    if jobs
        .send(Job::ApplyMerged {
            peer: peer.clone(),
            snapshot: answer.clone(),
            reply: tx,
        })
        .is_err()
    {
        return fail("the app is shutting down".into());
    }
    if rx.recv().is_err() {
        return fail("the app is shutting down".into());
    }

    let _ = jobs.send(Job::SyncDone {
        peer_id: peer.id.clone(),
        ok: true,
        message: format!(
            "已推送 {name}：{pages} pages, {blocks} blocks, {notes} notes, {tasks} tasks",
            name = peer.name,
            pages = answer.pages.len(),
            blocks = answer.blocks.len(),
            notes = answer.notes.len(),
            tasks = answer.tasks.len()
        ),
    });
}
fn sync_with(peer: &PeerRecord, jobs: &Sender<Job>) {
    let fail = |msg: String| {
        let _ = jobs.send(Job::SyncDone {
            peer_id: peer.id.clone(),
            ok: false,
            message: msg,
        });
    };

    // ① the peer is alive and is who we paired with
    //
    // Two seconds to connect, three to hear back, not the transport's slow
    // defaults: a LAN peer that answers answers in milliseconds, and the
    // round dials every address in the book — the dead ones are why the
    // probe is short, because a dead address holds the one-worker-at-a-time
    // line for the whole handshake while the device the user is waiting for
    // queues behind it. A *frozen* process is the silent case the read
    // timeout exists for: its kernel still completes the TCP handshake, so
    // only a short read tells it apart from a peer that is merely slow.
    let (status, info_body) = match transport::http_get_io(
        &peer.ip,
        peer.port,
        "/sync/info",
        Duration::from_secs(2),
        Duration::from_secs(3),
    ) {
        Ok(v) => v,
        Err(e) => return fail(format!("{}: {e}", peer.name)),
    };
    if status != 200 {
        return fail(format!("{}: info answered {status}", peer.name));
    }
    let info_body = String::from_utf8_lossy(&info_body).into_owned();
    let info = match DeviceInfo::from_json(&info_body) {
        Ok(v) => v,
        Err(e) => return fail(e),
    };
    if info.id != peer.id {
        return fail(format!(
            "{}: answered as {} — the address moved to another device",
            peer.name, info.name
        ));
    }

    // ② which attachments live here already
    let (tx, rx) = std::sync::mpsc::channel();
    if jobs.send(Job::ListLocalAttachments { reply: tx }).is_err() {
        return fail("the app is shutting down".into());
    }
    let local_ids = match rx.recv() {
        Ok(v) => v,
        Err(_) => return fail("the app is shutting down".into()),
    };

    // ③ the peer's snapshot
    let (status, snap_body) =
        match transport::http_get(&peer.ip, peer.port, "/sync/snapshot", Duration::from_secs(60)) {
            Ok(v) => v,
            Err(e) => return fail(format!("{}: {e}", peer.name)),
        };
    if status != 200 {
        return fail(format!(
            "{name}: snapshot answered {status}: {body}",
            name = peer.name,
            status = status,
            body = String::from_utf8_lossy(&snap_body)
        ));
    }
    let remote = match SyncSnapshot::from_json(&String::from_utf8_lossy(&snap_body)) {
        Ok(v) => v,
        Err(e) => return fail(e),
    };

    // ④ the bytes of attachments we lack
    let mut bytes: Vec<(u64, Vec<u8>)> = Vec::new();
    for att in &remote.attachments {
        if local_ids.contains(&att.id) {
            continue;
        }
        match transport::http_get(
            &peer.ip,
            peer.port,
            &format!("/sync/attachment/{}", att.id),
            Duration::from_secs(120),
        ) {
            Ok((200, data)) => bytes.push((att.id, data)),
            Ok((status, _)) => {
                return fail(format!(
                    "{name}: attachment {} answered {status}",
                    att.id,
                    name = peer.name
                ))
            }
            Err(e) => return fail(format!("{}: {e}", peer.name)),
        }
    }

    // ⑤ merge + apply on the UI thread; the answer is our merged snapshot
    let (tx, rx) = std::sync::mpsc::channel();
    if jobs
        .send(Job::ApplyRemote {
            peer: peer.clone(),
            snapshot: remote,
            bytes,
            reply: tx,
        })
        .is_err()
    {
        return fail("the app is shutting down".into());
    }
    let merged = match rx.recv() {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return fail(format!("{}: {e}", peer.name)),
        Err(_) => return fail("the app is shutting down".into()),
    };

    // ⑥ push the merged snapshot; the peer merges it and answers its own
    //    final state (whose row count goes in the log — the loop closes on
    //    its next pull, since our merged already carries both sides' rows)
    let (status, answer) = match transport::http_post(
        &peer.ip,
        peer.port,
        "/sync/snapshot",
        &merged.to_json(),
        Duration::from_secs(120),
    ) {
        Ok(v) => v,
        Err(e) => return fail(format!("{}: {e}", peer.name)),
    };
    if status != 200 {
        return fail(format!(
            "{name}: push answered {status}: {answer}",
            name = peer.name
        ));
    }

    let _ = jobs.send(Job::SyncDone {
        peer_id: peer.id.clone(),
        ok: true,
        message: format!(
            "Synced with {name}: {pages} pages, {blocks} blocks, {dbs} databases, \
             {notes} notes, {tasks} tasks in the merged workspace",
            name = peer.name,
            pages = merged.pages.len(),
            blocks = merged.blocks.len(),
            dbs = merged.databases.len(),
            // SPEC §四十一's rows are counted too: "0 notes" in a line that does
            // not mention notes at all would be the reader's guess, and this log
            // is the only place a user sees what actually moved.
            notes = merged.notes.len(),
            tasks = merged.tasks.len()
        ),
    });
}

/// How long a peer must stay quiet before it may be hello'd again. The beat
/// arrives every four seconds; the sixty-second freshness window the shells
/// draw as 在线 needs one confirmed exchange per twenty, not one per beat.
const HELLO_THROTTLE: Duration = Duration::from_secs(20);

/// Whether `id` may hello now — one hello per peer per [`HELLO_THROTTLE`],
/// decided by the map the listener thread keeps. `true` also stamps the map,
/// so the caller does not need a second lock round.
fn hello_due(last: &mut HashMap<String, Instant>, id: &str, now: Instant) -> bool {
    match last.get(id) {
        Some(at) if now.duration_since(*at) < HELLO_THROTTLE => false,
        _ => {
            last.insert(id.to_string(), now);
            true
        }
    }
}

/// The manual round's target list: one row per address, freshest first.
///
/// A peer book holds *generations* — every reinstall of a desktop minted a
/// new id, and they all carry the same address. Dialing each of them
/// separately is dialing the same machine N times, and every dead address
/// holds the one-worker-at-a-time line for a whole handshake while the device
/// the user is waiting for queues behind them. So the book is sorted
/// freshest-first and collapsed to one row per `(ip, port)` — the freshest of
/// that address — which puts the device that is alive in the first seconds of
/// the round and the addresses that will time out at the back of the line.
///
/// The auto timer never walks through here: its announcing window already
/// keeps the stale rows out, and a rule that only the manual round needs has
/// no business shaping the background cadence.
pub fn one_address_one_row(mut peers: Vec<PeerRecord>) -> Vec<PeerRecord> {
    peers.sort_by(|a, b| b.last_seen.cmp(&a.last_seen));
    let mut seen: std::collections::HashSet<(String, u16)> = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(peers.len());
    for peer in peers {
        if seen.insert((peer.ip.clone(), peer.port)) {
            out.push(peer);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One exchange per quiet window: the first ask goes, the one right behind
    /// it waits, and once the window has passed the peer may be spoken to
    /// again — the stamp moving is what makes that third ask pass.
    #[test]
    fn a_peer_hellos_once_per_quiet_window() {
        let mut last = HashMap::new();
        let now = Instant::now();
        assert!(hello_due(&mut last, "dev-a", now));
        assert!(!hello_due(&mut last, "dev-a", now));
        // A different peer is not made to wait for another's window.
        assert!(hello_due(&mut last, "dev-b", now));
        assert!(hello_due(&mut last, "dev-a", now + HELLO_THROTTLE));
    }

    /// The manual round's list is one row per address, freshest first — the
    /// book in this test is the shape a real one grows into: two generations
    /// of a desktop on one address, an older phone on another, and the one
    /// device that is actually alive. Each address survives exactly once, as
    /// its newest row, and the alive device leads the round.
    #[test]
    fn a_manual_round_dials_one_row_per_address_freshest_first() {
        let row = |id: &str, ip: &str, seen: u64| PeerRecord {
            id: id.into(),
            name: "X".into(),
            kind: String::new(),
            ip: ip.into(),
            port: 5878,
            paired: true,
            last_seen: seen,
            last_sync: String::new(),
        };
        let book = vec![
            row("desktop-old", "192.0.2.10", 100),
            row("tablet", "192.0.2.11", 10_000),
            row("desktop-new", "192.0.2.10", 200),
            row("phone-old", "192.0.2.12", 50),
        ];
        let targets = one_address_one_row(book);
        let ids: Vec<&str> = targets.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["tablet", "desktop-new", "phone-old"],
            "one row per address, the freshest of each, alive first: {ids:?}"
        );
    }

    /// A peer that has gone quiet ages out of the *automatic* rounds on the
    /// three-tier clock: a paired row dials for a week, an unpaired stranger
    /// only while its hello is fresh, and anything two weeks gone is pruned
    /// from the book outright. The manual refresh sees none of this.
    #[test]
    fn the_book_ages_out_on_three_tiers() {
        let now = 10_000_000u64;
        let row = |paired: bool, seen: u64| PeerRecord {
            id: format!("dev-{paired}-{seen}"),
            name: "X".into(),
            kind: String::new(),
            ip: "***REMOVED***".into(),
            port: 5878,
            paired,
            last_seen: seen,
            last_sync: String::new(),
        };
        let fresh_pair = row(true, now - 10);
        let week_gone = row(true, now - PEER_STALE_SECS - 10);
        let fresh_stranger = row(false, now - 10);
        let stale_stranger = row(false, now - PEER_UNPAIRED_TTL_SECS - 10);
        let hand_entered = PeerRecord {
            last_seen: 0,
            ..row(true, 0)
        };

        assert!(auto_round_eligible(&fresh_pair, now));
        assert!(!auto_round_eligible(&week_gone, now), "a week of silence is not dialed");
        assert!(auto_round_eligible(&fresh_stranger, now), "a fresh hello gets its one round");
        assert!(!auto_round_eligible(&stale_stranger, now), "an unproven stranger goes quiet");
        assert!(auto_round_eligible(&hand_entered, now), "a hand-entered address keeps its intent");

        // The prune takes the two-week rows and the day-old strangers; the
        // paired-but-week-gone row stays in the book (the page is also the
        // record of what one has synced with).
        let book = vec![
            fresh_pair.clone(),
            week_gone.clone(),
            stale_stranger.clone(),
            hand_entered.clone(),
        ];
        let kept = prune_peers(book, now);
        let ids: Vec<&str> = kept.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids.len(), 3, "the stranger and nothing paired left: {ids:?}");
        assert!(kept.iter().any(|p| p.id == week_gone.id));
        assert!(kept.iter().any(|p| p.id == hand_entered.id));
        assert!(!kept.iter().any(|p| p.id == stale_stranger.id));

        // Two weeks takes even the paired row.
        let long_gone = row(true, now - PEER_PRUNE_SECS - 10);
        assert!(prune_peers(vec![long_gone], now).is_empty());
    }

    /// This device's own row is not a peer: it is a round that can only merge
    /// the workspace with itself, and its `ApplyRemote` refreshes `last_seen`
    /// so the self-loop keeps itself alive. `drop_self` is the one filter both
    /// shells put in front of the book; an empty self id (a settings read
    /// before the id exists) must not silently empty the book.
    #[test]
    fn the_book_never_contains_this_device() {
        let book = vec![
            PeerRecord {
                id: "android-phone".into(),
                name: "Phone".into(),
                kind: "android".into(),
                ip: "192.0.2.20".into(),
                port: 5878,
                paired: true,
                last_seen: 10,
                last_sync: String::new(),
            },
            PeerRecord {
                id: "windows-self".into(),
                name: "This PC".into(),
                kind: "windows".into(),
                ip: "192.0.2.21".into(),
                port: 5878,
                paired: true,
                last_seen: 10,
                last_sync: String::new(),
            },
        ];
        let kept = drop_self(book.clone(), "windows-self");
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].id, "android-phone");
        assert_eq!(drop_self(book.clone(), "").len(), 2);
    }
}
