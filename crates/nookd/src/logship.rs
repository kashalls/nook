//! Log shipping: journal entries, as `journalctl -o json` prints them, to
//! syslog servers and collectors over TCP or TLS.

use std::io::{self, BufRead, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nook_config::{LogDestination, LogFormat};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use serde_json::{Map, Value, json};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// A server that stops reading is treated as gone after this long.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// How often the position in the journal is saved. A crash can resend up to
/// this much.
const SAVE_EVERY: Duration = Duration::from_secs(1);

/// The file with the request to sign a certificate, in the runtime directory.
pub const REQUEST: &str = "client.csr";

/// One journal entry.
pub struct Entry<'a>(&'a Map<String, Value>);

impl Entry<'_> {
    fn str(&self, key: &str) -> Option<&str> {
        self.0
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    }

    fn num(&self, key: &str) -> Option<u64> {
        self.str(key).and_then(|s| s.parse().ok())
    }

    pub fn cursor(&self) -> Option<&str> {
        self.str("__CURSOR")
    }

    /// The journal keeps text that isn't UTF-8 as an array of bytes.
    fn message(&self) -> String {
        match self.0.get("MESSAGE") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(bytes)) => {
                let b: Vec<u8> = bytes
                    .iter()
                    .filter_map(|v| v.as_u64().and_then(|n| u8::try_from(n).ok()))
                    .collect();
                String::from_utf8_lossy(&b).into_owned()
            }
            _ => String::new(),
        }
    }

    fn severity(&self) -> u64 {
        self.num("PRIORITY").filter(|p| *p <= 7).unwrap_or(6)
    }

    /// Kernel messages are facility 0 and audit records 13; the rest say,
    /// or count as daemons.
    fn facility(&self) -> u64 {
        match self.str("_TRANSPORT") {
            Some("kernel") => 0,
            Some("audit") => 13,
            _ => self
                .num("SYSLOG_FACILITY")
                .filter(|f| *f <= 23)
                .unwrap_or(3),
        }
    }

    fn app(&self) -> Option<&str> {
        self.str("SYSLOG_IDENTIFIER").or_else(|| self.str("_COMM"))
    }

    /// RFC 3339 in UTC with microseconds, such as `2026-12-13T05:30:15.123456Z`.
    fn time(&self) -> String {
        let us = self.num("__REALTIME_TIMESTAMP").unwrap_or(0);
        let (secs, frac) = (us / 1_000_000, us % 1_000_000);
        let (day, s) = (secs / 86_400, secs % 86_400);
        // Howard Hinnant's civil_from_days.
        let z = day + 719_468;
        let (era, doe) = (z / 146_097, z % 146_097);
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = yoe + era * 400 + u64::from(m <= 2);
        format!(
            "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{frac:06}Z",
            s / 3600,
            s / 60 % 60,
            s % 60
        )
    }
}

/// A syslog header field: printable ASCII without spaces, at most `max`
/// characters, or `-` when empty.
fn field(s: Option<&str>, max: usize) -> String {
    let f: String = s
        .unwrap_or_default()
        .chars()
        .map(|c| if c.is_ascii_graphic() { c } else { '_' })
        .take(max)
        .collect();
    if f.is_empty() { "-".into() } else { f }
}

/// `e` as one message in `format`, framed for a stream.
pub fn frame(e: &Entry, format: LogFormat) -> Vec<u8> {
    match format {
        LogFormat::Rfc5424 => {
            let msg = format!(
                "<{}>1 {} {} {} {} - - {}",
                e.facility() * 8 + e.severity(),
                e.time(),
                field(e.str("_HOSTNAME"), 255),
                field(e.app(), 48),
                field(e.str("_PID"), 128),
                e.message()
            );
            format!("{} {msg}", msg.len()).into_bytes()
        }
        LogFormat::JsonLines => {
            let mut o = json!({
                "time": e.time(),
                "host": e.str("_HOSTNAME"),
                "unit": e.str("_SYSTEMD_UNIT"),
                "identifier": e.app(),
                "pid": e.num("_PID"),
                "priority": e.severity(),
                "facility": e.facility(),
                "transport": e.str("_TRANSPORT"),
                "message": e.message(),
            });
            if let Some(m) = o.as_object_mut() {
                m.retain(|_, v| !v.is_null());
            }
            let mut line = o.to_string().into_bytes();
            line.push(b'\n');
            line
        }
    }
}

/// Where the position in the journal is kept for `endpoint`.
pub fn cursor_file(state: &Path, endpoint: &str) -> PathBuf {
    let name: String = endpoint
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    state.join(format!("{name}.cursor"))
}

/// Send every entry in `journal` to `out`, flushing each, and save the cursor
/// of the last one sent with `save`. Returns when `journal` ends or a write
/// fails.
pub fn ship(
    journal: impl BufRead,
    out: &mut impl Write,
    format: LogFormat,
    mut save: impl FnMut(&str),
) -> io::Result<()> {
    let mut last: Option<String> = None;
    let mut saved = Instant::now();
    let result = (|| {
        for line in journal.lines() {
            let line = line?;
            let Ok(Value::Object(m)) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let e = Entry(&m);
            out.write_all(&frame(&e, format))?;
            out.flush()?;
            if let Some(c) = e.cursor() {
                last = Some(c.to_string());
            }
            if saved.elapsed() >= SAVE_EVERY
                && let Some(c) = &last
            {
                save(c);
                saved = Instant::now();
            }
        }
        Ok(())
    })();
    if let Some(c) = &last {
        save(c);
    }
    result
}

/// The PEM key in `state`, made the first time, and the request to sign a
/// certificate for it in `run`, where nookd reads it.
#[cfg(unix)]
pub fn own_key(state: &Path, run: &Path, host: &str) -> io::Result<String> {
    use std::fs;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let file = state.join("key.pem");
    let old = match fs::read_to_string(&file) {
        Ok(pem) => Some(pem),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let (request, key) = nook_api::pki::request(host, old.as_deref()).map_err(io::Error::other)?;
    if old.is_none() {
        let tmp = state.join("key.pem.new");
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(key.as_bytes())?;
        f.sync_all()?;
        fs::rename(&tmp, &file)?;
    }
    let file = run.join(REQUEST);
    fs::write(&file, request)?;
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644))?;
    Ok(key)
}

/// A connection to `d`, with TLS if its endpoint asks for it. `key` is the one
/// its certificate is for.
pub fn connect(d: &LogDestination, key: &str) -> io::Result<Box<dyn Write + Send>> {
    let invalid = |m: String| io::Error::new(io::ErrorKind::InvalidInput, m);
    let (tls, host, port) = d.parts().map_err(invalid)?;
    let mut last = io::Error::new(io::ErrorKind::NotFound, format!("{host} has no address"));
    let mut tcp = None;
    for addr in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(s) => {
                tcp = Some(s);
                break;
            }
            Err(e) => last = e,
        }
    }
    let tcp = tcp.ok_or(last)?;
    tcp.set_write_timeout(Some(WRITE_TIMEOUT))?;
    tcp.set_nodelay(true)?;
    if !tls {
        return Ok(Box::new(tcp));
    }
    let mut roots = rustls::RootCertStore::empty();
    for c in CertificateDer::pem_slice_iter(d.ca.as_deref().unwrap_or_default().as_bytes()) {
        let c = c.map_err(|e| invalid(format!("ca: {e}")))?;
        roots.add(c).map_err(|e| invalid(format!("ca: {e}")))?;
    }
    // Syslog servers rarely offer post-quantum key exchange, so this uses
    // rustls's usual choices rather than the API's.
    let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(io::Error::other)?
    .with_root_certificates(roots);
    let cfg = match &d.cert {
        None => cfg.with_no_client_auth(),
        Some(pem) => {
            let chain = CertificateDer::pem_slice_iter(pem.as_bytes())
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| invalid(format!("cert: {e}")))?;
            let key = PrivateKeyDer::from_pem_slice(key.as_bytes())
                .map_err(|e| invalid(format!("key: {e}")))?;
            cfg.with_client_auth_cert(chain, key)
                .map_err(|e| invalid(format!("cert isn't one for this host's key: {e}")))?
        }
    };
    let name = ServerName::try_from(host.to_string()).map_err(|e| invalid(e.to_string()))?;
    let conn = rustls::ClientConnection::new(Arc::new(cfg), name).map_err(io::Error::other)?;
    let mut s = rustls::StreamOwned::new(conn, tcp);
    while s.conn.is_handshaking() {
        s.conn.complete_io(&mut s.sock)?;
    }
    Ok(Box::new(s))
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    const JOURNAL: &str = r#"{"__CURSOR":"c1","__REALTIME_TIMESTAMP":"1797139815123456","_HOSTNAME":"nas","SYSLOG_IDENTIFIER":"nookd","_PID":"42","PRIORITY":"4","_TRANSPORT":"stdout","_SYSTEMD_UNIT":"nookd.service","MESSAGE":"pool tank: ONLINE -> DEGRADED"}
not json
{"__CURSOR":"c2","__REALTIME_TIMESTAMP":"1797139816000000","_HOSTNAME":"nas","_TRANSPORT":"kernel","PRIORITY":"3","MESSAGE":[104,105,255]}
"#;

    #[test]
    fn rfc5424_is_octet_counted_with_the_journal_fields() {
        let mut out = Vec::new();
        let mut saved = Vec::new();
        ship(Cursor::new(JOURNAL), &mut out, LogFormat::Rfc5424, |c| {
            saved.push(c.to_string())
        })
        .unwrap();
        let out = String::from_utf8(out).unwrap();
        let first =
            "<28>1 2026-12-13T05:30:15.123456Z nas nookd 42 - - pool tank: ONLINE -> DEGRADED";
        let second = "<3>1 2026-12-13T05:30:16.000000Z nas - - - - hi\u{fffd}";
        assert_eq!(
            out,
            format!("{} {first}{} {second}", first.len(), second.len())
        );
        assert_eq!(saved.last().map(String::as_str), Some("c2"));
    }

    #[test]
    fn json_lines_leave_out_what_the_entry_lacks() {
        let mut out = Vec::new();
        ship(Cursor::new(JOURNAL), &mut out, LogFormat::JsonLines, |_| {}).unwrap();
        let lines: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["unit"], "nookd.service");
        assert_eq!(lines[0]["pid"], 42);
        assert_eq!(lines[0]["priority"], 4);
        assert_eq!(lines[1]["facility"], 0);
        assert!(lines[1].get("unit").is_none());
    }

    #[test]
    fn a_failed_write_still_saves_what_was_sent() {
        struct OneThenFail(usize);
        impl Write for OneThenFail {
            fn write(&mut self, b: &[u8]) -> io::Result<usize> {
                self.0 += 1;
                if self.0 > 1 {
                    Err(io::Error::from(io::ErrorKind::BrokenPipe))
                } else {
                    Ok(b.len())
                }
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut saved = Vec::new();
        let r = ship(
            Cursor::new(JOURNAL),
            &mut OneThenFail(0),
            LogFormat::JsonLines,
            |c| saved.push(c.to_string()),
        );
        assert!(r.is_err());
        assert_eq!(saved, ["c1"]);
    }

    #[test]
    fn cursor_files_are_named_for_the_endpoint() {
        assert_eq!(
            cursor_file(Path::new("/s"), "tls://siem.lan:6514"),
            Path::new("/s/tls___siem_lan_6514.cursor")
        );
    }

    /// A CA and what it signed: for a server named `localhost`, and for the key
    /// in `key`.
    #[cfg(unix)]
    fn certificates(key: &str) -> (String, String, (String, String)) {
        use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};

        let ca_key = KeyPair::generate().unwrap();
        let mut p = CertificateParams::default();
        p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = p.self_signed(&ca_key).unwrap().pem();
        let issuer = Issuer::new(p, ca_key);
        let sign = |name: &str, key: &KeyPair| {
            let p = CertificateParams::new([name.to_string()]).unwrap();
            p.signed_by(key, &issuer).unwrap().pem()
        };
        let server = KeyPair::generate().unwrap();
        (
            ca,
            sign("nas", &KeyPair::from_pem(key).unwrap()),
            (sign("localhost", &server), server.serialize_pem()),
        )
    }

    #[cfg(unix)]
    #[test]
    fn a_server_that_asks_gets_the_hosts_certificate() {
        use std::io::Read;

        let dir = tempfile::tempdir().unwrap();
        let key = own_key(dir.path(), dir.path(), "nas").unwrap();
        assert_eq!(own_key(dir.path(), dir.path(), "nas").unwrap(), key);
        let (ca, cert, (server, server_key)) = certificates(&key);

        let der = |pem: &str| CertificateDer::from_pem_slice(pem.as_bytes()).unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(der(&ca)).unwrap();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let clients = rustls::server::WebPkiClientVerifier::builder_with_provider(
            Arc::new(roots),
            provider.clone(),
        )
        .build()
        .unwrap();
        let cfg = Arc::new(
            rustls::ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_client_cert_verifier(clients)
                .with_single_cert(
                    vec![der(&server)],
                    PrivateKeyDer::from_pem_slice(server_key.as_bytes()).unwrap(),
                )
                .unwrap(),
        );
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let d = LogDestination {
            endpoint: format!("tls://localhost:{}", listener.local_addr().unwrap().port()),
            format: LogFormat::JsonLines,
            ca: Some(ca),
            cert: Some(cert.clone()),
        };
        // What arrives over one connection, and the certificate it came with.
        let serve = std::thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            let conn = rustls::ServerConnection::new(cfg).unwrap();
            let mut s = rustls::StreamOwned::new(conn, tcp);
            let mut got = [0; 5];
            s.read_exact(&mut got).unwrap();
            (
                got,
                s.conn.peer_certificates().unwrap()[0].clone().into_owned(),
            )
        });
        let mut out = connect(&d, &key).unwrap();
        out.write_all(b"hello").unwrap();
        out.flush().unwrap();
        assert_eq!(serve.join().unwrap(), (*b"hello", der(&cert)));

        let other = nook_api::pki::request("nas", None).unwrap().1;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let d = LogDestination {
            endpoint: format!("tls://localhost:{port}"),
            ..d
        };
        let e = connect(&d, &other).err().unwrap().to_string();
        assert!(e.contains("isn't one for this host's key"), "{e}");
    }
}
