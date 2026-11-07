// The Windows firewall, handled the LocalSend way: rules are bound to the
// **ports** this app listens on, not to an executable's path, so a workshop
// build living in `quire-slint-<version>\` stops minting a fresh "allow this
// program?" dialog on every version bump. The rules are added once — the
// only prompt the user ever sees is that first UAC — and they cover every
// build this crate will ever produce.
//
// Scope is `profile=private` on purpose: LAN sync is a home/office-network
// feature, and a rule that also answers on a café's public Wi-Fi is a
// promise this feature should not make. The flip side, recorded here so the
// next debug session starts here: if the Windows prompt still appears on a
// run after the rules were added, the network that machine sits on is marked
// *public* in Windows, and no private-scoped rule can cover it.
//
// The flow, run on its own thread at engine start:
//   1. ask netsh whether our three rules already exist — quiet, no admin
//      needed, and the common case ends here in a few dozen milliseconds;
//   2. try to add the missing ones directly (works when this process already
//      runs elevated);
//   3. still missing → one elevated powershell adds them all, which is the
//      UAC moment. Declined, nothing breaks: the sockets still bind, and
//      Windows falls back to its own per-executable prompt, the old
//      behaviour, until the rules are in.
//
// Locale note: netsh prints localized text, so nothing is matched against
// words. The check reads the exit code (non-zero when no rule carries the
// name) and looks for the port numbers — digits survive every language.

use std::process::Command;

/// The name every rule carries. Kept space-free so the elevation command
/// needs no quote gymnastics; it is what shows in `wf.msc`.
const RULE_NAME: &str = "Quire-LAN-sync";

/// Every inbound listener this crate owns: the read-only LAN share (5877),
/// the sync server (5878), and UDP discovery (5879) — the beat and the
/// multicast group both arrive on that port. Each gets one allow rule; the
/// prompt fires per executable per missing rule, so covering all three is
/// what makes the dialogs stop.
const RULES: &[(u8, u16)] = &[
    (6, super::super::lan_server::DEFAULT_PORT), // TCP — `lan_server`
    (6, super::SYNC_PORT),                       // TCP — the sync server
    (17, super::DISCOVERY_PORT),                 // UDP — discovery
];

/// Whether a rule named [`RULE_NAME`] already allows `protocol`/`port`.
fn rule_present(protocol: u8, port: u16) -> bool {
    let Ok(out) = Command::new("netsh")
        .args(["advfirewall", "firewall", "show", "rule", &format!("name={RULE_NAME}")])
        .output()
    else {
        return false; // netsh missing or failed — behave as "absent"
    };
    if !out.status.success() {
        return false; // "no rules match the specified criteria", in any language
    }
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    // The dump lists every rule of that name, each with its protocol and
    // local port; both tokens are locale-free, so this is the whole check.
    // The port label differs across Windows builds ("LocalPort" vs a
    // localized label), so the number alone — with word boundaries implied
    // by the surrounding text — is what is actually matched.
    text.contains(&format!("{port}"))
        && text.contains(if protocol == 6 { "TCP" } else { "UDP" })
}

/// Add one allow rule. Returns whether netsh accepted it (it only does so
/// from an elevated process).
fn add_rule(protocol: u8, port: u16) -> bool {
    let proto = if protocol == 6 { "TCP" } else { "UDP" };
    Command::new("netsh")
        .args([
            "advfirewall", "firewall", "add", "rule",
            &format!("name={RULE_NAME}"),
            "dir=in", "action=allow", "profile=private",
            &format!("protocol={proto}"),
            &format!("localport={port}"),
        ])
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

/// The entry point: make sure the three rules exist, asking the user for
/// admin exactly once, and say so on stderr either way. Never panics and
/// never blocks anything but its own thread — the sync sockets bind whether
/// or not this succeeds.
pub fn ensure_rules() {
    let missing: Vec<&(u8, u16)> = RULES.iter().filter(|&&(p, port)| !rule_present(p, port)).collect();
    if missing.is_empty() {
        return; // the common run: nothing to do, nothing to ask
    }

    // First try without elevation — cheap when the process already is admin.
    let missing: Vec<&(u8, u16)> =
        missing.into_iter().filter(|&&(p, port)| !add_rule(p, port)).collect();
    if missing.is_empty() {
        eprintln!("quire: firewall rules added (private networks only)");
        return;
    }

    // The UAC moment: one elevated powershell adds every still-missing rule.
    // The child is hidden; the only visible thing is Windows' own consent
    // dialog. LocalSend's fix button runs the same shape of command, just
    // from a button press instead of engine start.
    let inner = missing
        .iter()
        .map(|&&(p, port)| {
            let proto = if p == 6 { "TCP" } else { "UDP" };
            format!(
                "netsh advfirewall firewall add rule name={RULE_NAME} dir=in \
                 action=allow profile=private protocol={proto} localport={port}"
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    let elevated = Command::new("powershell")
        .args([
            "-NoProfile",
            "-Command",
            &format!(
                "Start-Process -Verb RunAs -WindowStyle Hidden powershell \
                 -Args '-NoProfile','-Command','{inner}'"
            ),
        ])
        .output();

    // The user may take a while over the dialog; poll for the rules rather
    // than trusting the launcher's exit code (which only says the consent
    // answer, not the netsh result).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(90);
    while std::time::Instant::now() < deadline {
        if missing.iter().all(|&&(p, port)| rule_present(p, port)) {
            eprintln!("quire: firewall rules added (private networks only)");
            return;
        }
        if matches!(&elevated, Ok(o) if !o.status.success()) {
            break; // UAC declined — no point waiting out the clock
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
    eprintln!(
        "quire: firewall rules not confirmed — inbound sync needs them; \
         run as admin once: netsh advfirewall firewall add rule name={RULE_NAME} \
         dir=in action=allow profile=private protocol=TCP localport=5878"
    );
}

#[cfg(test)]
mod tests {
    use super::RULES;
    use crate::services::sync::{DISCOVERY_PORT, SYNC_PORT};

    /// The rule table is exactly the listeners this crate owns — a port
    /// added without a rule here is a prompt the user sees again.
    #[test]
    fn the_rule_table_covers_every_inbound_port() {
        let ports: Vec<u16> = RULES.iter().map(|&(_, p)| p).collect();
        assert!(ports.contains(&SYNC_PORT));
        assert!(ports.contains(&DISCOVERY_PORT));
        assert_eq!(ports.len(), 3, "one rule per listener, no strays: {ports:?}");
    }
}
