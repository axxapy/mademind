//! Host check for requests let in without a signature: the defence against
//! DNS rebinding. A web page can point its own domain at 127.0.0.1 and then
//! read "its" server from the visitor's browser; the request comes from this
//! machine, but its Host still names that domain. So only names an outsider
//! can't own are accepted: IP literals, localhost, this machine's own names,
//! and whatever `[http] allowed_hosts` adds.

use std::net::{IpAddr, Ipv6Addr};
use std::process::Command;
use std::sync::mpsc;
use std::time::Duration;

use axum::http::{header, HeaderMap, Uri};

#[derive(Debug, Default)]
pub struct AllowedHosts(Vec<String>);

impl AllowedHosts {
    /// `extra` = `[http] allowed_hosts`; this machine's names are added.
    pub fn new(extra: &[String]) -> AllowedHosts {
        let names = machine_names().into_iter().chain(extra.iter().cloned());
        AllowedHosts(names.filter_map(|n| host_part(&n)).collect())
    }

    /// Is every host the request names acceptable? (The header, and the
    /// authority in the request target: HTTP/2, or an absolute URI.) No Host at
    /// all is fine: browsers always send one, only simple tools don't.
    pub fn accept(&self, uri: &Uri, headers: &HeaderMap) -> bool {
        uri.authority().is_none_or(|a| self.allows(a.as_str()))
            && headers
                .get_all(header::HOST)
                .iter()
                .all(|v| v.to_str().is_ok_and(|h| self.allows(h)))
    }

    fn allows(&self, host: &str) -> bool {
        let Some(h) = host_part(host) else {
            return false;
        };
        h.parse::<IpAddr>().is_ok()
            || h == "localhost"
            || h.ends_with(".localhost")
            || h == "host.docker.internal"
            || self.0.contains(&h)
    }
}

/// The host of a `host[:port]`, normalised: lower case, no IPv6 brackets, no
/// trailing dot. None if it isn't a well-formed host.
fn host_part(s: &str) -> Option<String> {
    let port_ok = |p: &str| p.bytes().all(|b| b.is_ascii_digit());
    if let Some(rest) = s.strip_prefix('[') {
        let (ip, port) = rest.split_once(']')?;
        let ip: Ipv6Addr = ip.parse().ok()?;
        let ok = port.is_empty() || port.strip_prefix(':').is_some_and(port_ok);
        return ok.then(|| ip.to_string());
    }
    if let Ok(ip) = s.parse::<Ipv6Addr>() {
        return Some(ip.to_string()); // allowed_hosts entry without brackets
    }
    let host = match s.split_once(':') {
        Some((h, port)) if port_ok(port) => h,
        Some(_) => return None,
        None => s,
    };
    let host = host.strip_suffix('.').unwrap_or(host);
    let valid = !host.is_empty()
        && !host.starts_with('.')
        && host
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.'));
    valid.then(|| host.to_lowercase())
}

/// This machine's hostname: as set, its first label, and the full name.
fn machine_names() -> Vec<String> {
    let run = |args: &[&str]| {
        let out = Command::new("hostname").args(args).output().ok()?;
        let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (out.status.success() && !name.is_empty()).then_some(name)
    };
    let mut names: Vec<String> = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|n| n.trim().to_string())
        .or_else(|| run(&[]))
        .into_iter()
        .collect();
    // The full name may take a DNS lookup; don't let a dead resolver hold up
    // the start.
    if cfg!(unix) {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(run(&["-f"]));
        });
        if let Ok(full) = rx.recv_timeout(Duration::from_secs(2)) {
            names.extend(full);
        }
    }
    let short: Vec<String> = names
        .iter()
        .filter_map(|n| n.split_once('.'))
        .map(|(first, _)| first.to_string())
        .collect();
    names.extend(short);
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts() {
        let a = AllowedHosts(vec!["warp".into(), "notes.example".into()]);
        for ok in [
            "127.0.0.1",
            "127.0.0.1:8888",
            "192.168.1.5:80",
            "[::1]",
            "[::1]:8888",
            "[2001:DB8::1]:8888",
            "localhost",
            "LocalHost:8888",
            "localhost.",
            "localhost.:8888",
            "app.localhost:8888",
            "host.docker.internal:8888",
            "WARP:8888",
            "notes.example.:8888",
        ] {
            assert!(a.allows(ok), "{ok}");
        }
        for no in [
            "",
            ":8888",
            "evil.example",
            "evil.example:8888",
            "localhost.evil.example",
            "127.0.0.1.evil.example",
            "evil-localhost",
            "warp.evil.example",
            "sub.notes.example",
            "host.docker.internal.evil.example",
            "evil@localhost",
            "localhost:80:80",
            "localhost:x",
            "localhost/x",
            "[::1",
            "[::1]x",
            "[evil.example]",
            ".localhost",
        ] {
            assert!(!a.allows(no), "{no}");
        }
    }

    #[test]
    fn configured_and_own_names() {
        let a = AllowedHosts::new(&["Notes.Example.".into(), "mademind:8888".into()]);
        assert!(a.allows("notes.example:8888"));
        assert!(a.allows("mademind"));
        let own = machine_names();
        assert!(!own.is_empty());
        for n in own {
            assert!(a.allows(&n), "{n}");
        }
    }

    #[test]
    fn every_named_host_counts() {
        let a = AllowedHosts::default();
        let req = |uri: &str, hosts: &[&str]| {
            let mut h = HeaderMap::new();
            for v in hosts {
                h.append(header::HOST, v.parse().unwrap());
            }
            a.accept(&uri.parse().unwrap(), &h)
        };
        assert!(req("/query", &["localhost"]));
        assert!(req("/query", &[])); // HTTP/1.0-style, never a browser
        assert!(!req("/query", &["evil.example"]));
        assert!(!req("/query", &["localhost", "evil.example"]));
        // HTTP/2 sends the authority instead
        assert!(req("http://localhost:8888/query", &[]));
        assert!(!req("http://evil.example/query", &[]));
        assert!(!req("http://evil.example/query", &["localhost"]));
    }
}
