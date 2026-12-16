//! Operator-invoked, explicitly pinned IMAP transport preview. No archive or scheduler.
use crate::{eml_import::{MAX_FILE, canonical_account}, legacy_import::read_stable_source};
use base64::{Engine, engine::general_purpose::STANDARD};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use rustix::fs::{FileType, fstat};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned,
    pki_types::{CertificateDer, ServerName}};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream},
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const SESSION_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_LINE: usize = 1_024;
const MAX_EXAMINE_LINES: usize = 32;
const MAX_LOGIN: usize = 255;
const MAX_SECRET: usize = 512;
const MAX_CREDENTIAL_FRAME: usize = MAX_LOGIN + MAX_SECRET + 2;
pub const MAX_EXPLICIT_UIDS:usize=8;
pub(crate) const MAX_FETCH_FILE: usize = 8 * 1024 * 1024;
const MAX_BATCH_RAW:usize=MAX_FILE;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid IMAP preview scope or trust material")]
    Config,
    #[error("expected one private credential pipe with a bounded two-line input")]
    Credentials,
    #[error("private mailbox identity does not match the selected account fingerprint")]
    AccountScope,
    #[error("IMAP preview connection, deadline or TLS verification failed")]
    Transport,
    #[error("IMAP transport timed out")]
    Timeout,
    #[error("server rejected or does not support the selected authentication")]
    Authentication,
    #[error("IMAP response outside the supported read-only subset")]
    Protocol,
    #[error("IMAP UIDVALIDITY does not match the selected epoch")]
    Epoch,
    #[error("IMAP message exceeds the configured byte limit")]
    TooLarge,
    #[error("IMAP response was truncated or incomplete")]
    Truncated,
    #[error("IMAP message is no longer present in the selected mailbox")]
    Missing,
}

type Result<T> = std::result::Result<T, Error>;

pub struct Settings<'a> {
    pub hostname: &'a str,
    pub endpoint: SocketAddr,
    pub ca_der: &'a Path,
    pub leaf_sha256: &'a str,
    pub mailbox: &'a str,
    pub uidvalidity: u32,
    pub uid: u32,
}

#[derive(Debug, Serialize)]
pub struct Preview {
    mode: &'static str,
    uidvalidity: u32,
    uid: u32,
    octets: usize,
    archive_written: bool,
}

impl Settings<'_> {
    fn validate_endpoint(&self) -> Result<()> {
        let host = self.hostname;
        if !(3..=253).contains(&host.len()) || !host.contains('.') || host.parse::<std::net::IpAddr>().is_ok()
            || !host.split('.').all(|label| (1..=63).contains(&label.len())
                && !label.starts_with('-') && !label.ends_with('-')
                && label.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'))
            || self.endpoint.port() == 0 || self.endpoint.ip().is_unspecified()
            || self.endpoint.ip().is_multicast() || self.endpoint.ip() == std::net::Ipv4Addr::BROADCAST
            || matches!(self.endpoint, SocketAddr::V6(ip) if ip.scope_id() != 0 || ip.flowinfo() != 0)
            || self.mailbox != "INBOX"
            || self.leaf_sha256.len() != 64 || !self.leaf_sha256.bytes().all(|b|
                b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(Error::Config);
        }
        Ok(())
    }

    fn validate(&self) -> Result<()> {
        self.validate_endpoint()?;
        if self.uidvalidity == 0 || self.uid == 0 {
            return Err(Error::Config);
        }
        Ok(())
    }
}

struct Credentials {
    secret_frame: Zeroizing<Vec<u8>>,
    separator: usize,
}
impl Credentials {
    #[allow(dead_code)]
    fn from_parts(account: &str, password: &str) -> Result<Self> {
        if !(1..=MAX_LOGIN).contains(&account.len()) || !canonical_account(account)
            || !(1..=MAX_SECRET).contains(&password.len())
            || !password.bytes().all(|b| (b' '..=b'~').contains(&b))
        {
            return Err(Error::Credentials);
        }
        let mut secret_frame = Zeroizing::new(Vec::with_capacity(account.len() + password.len() + 2));
        secret_frame.extend_from_slice(account.as_bytes());
        secret_frame.push(b'\n');
        secret_frame.extend_from_slice(password.as_bytes());
        secret_frame.push(b'\n');
        Ok(Self { secret_frame, separator: account.len() })
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn load() -> Result<Self> {
        let stdin = io::stdin();
        let mode = fstat(&stdin).map_err(|_| Error::Credentials)?.st_mode;
        if FileType::from_raw_mode(mode as _) != FileType::Fifo { return Err(Error::Credentials); }
        let mut secret_frame = Zeroizing::new(Vec::with_capacity(MAX_CREDENTIAL_FRAME + 1));
        stdin.lock().take((MAX_CREDENTIAL_FRAME + 1) as u64)
            .read_to_end(&mut secret_frame).map_err(|_| Error::Credentials)?;
        if secret_frame.len() > MAX_CREDENTIAL_FRAME || secret_frame.last() != Some(&b'\n') {
            return Err(Error::Credentials);
        }
        let separator = secret_frame.iter().position(|&b| b == b'\n').ok_or(Error::Credentials)?;
        let account = std::str::from_utf8(&secret_frame[..separator]).map_err(|_| Error::Credentials)?;
        if !(1..=MAX_LOGIN).contains(&account.len()) || !canonical_account(account) {
            return Err(Error::Credentials);
        }
        let password = &secret_frame[separator + 1..secret_frame.len() - 1];
        if !(1..=MAX_SECRET).contains(&password.len()) || !password.iter().all(|b| (b' '..=b'~').contains(b)) {
            return Err(Error::Credentials);
        }
        Ok(Self { secret_frame, separator })
    }

    fn account(&self) -> Result<&str> {
        std::str::from_utf8(&self.secret_frame[..self.separator]).map_err(|_| Error::Credentials)
    }

    fn wire(&self) -> Result<Zeroizing<Vec<u8>>> {
        let account = &self.secret_frame[..self.separator];
        let password = &self.secret_frame[self.separator + 1..self.secret_frame.len() - 1];
        let mut payload = Zeroizing::new(Vec::with_capacity(2 + account.len() + password.len()));
        payload.push(0); // no explicit authorization identity or delegation
        payload.extend_from_slice(account);
        payload.push(0);
        payload.extend_from_slice(password);
        let encoded_len = payload.len().div_ceil(3) * 4;
        let mut encoded = Zeroizing::new(vec![0; encoded_len + 2]);
        if STANDARD.encode_slice(payload.as_slice(), &mut encoded[..encoded_len])
            .map_err(|_| Error::Credentials)? != encoded_len
        {
            return Err(Error::Credentials);
        }
        encoded[encoded_len..].copy_from_slice(b"\r\n");
        Ok(encoded)
    }
}

struct DeadlineSocket(TcpStream);
impl DeadlineSocket {
    // Each socket operation has its own bounded idle timeout; a healthy
    // multi-message sync may legitimately run longer than one MAILBOX_TIMEOUT.
}
impl Read for DeadlineSocket {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.0.set_read_timeout(Some(SESSION_TIMEOUT))?;
        self.0.read(buffer)
    }
}
impl Write for DeadlineSocket {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.0.set_write_timeout(Some(SESSION_TIMEOUT))?;
        self.0.write(buffer)
    }
    fn flush(&mut self) -> io::Result<()> { self.0.flush() }
}

fn transport(_: io::Error) -> Error { Error::Transport }
fn transport_io(error: io::Error) -> Error {
    if matches!(error.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) {
        Error::Timeout
    } else if error.kind() == io::ErrorKind::UnexpectedEof {
        Error::Truncated
    } else {
        Error::Transport
    }
}

type Tls = StreamOwned<ClientConnection, DeadlineSocket>;

fn connect(settings: &Settings<'_>) -> Result<(Tls, [u8; 32])> {
    let cert = read_stable_source(settings.ca_der, 16 * 1024).map_err(|_| Error::Config)?;
    let ca_hash = Sha256::digest(&cert).into();
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from(cert)).map_err(|_| Error::Config)?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13]).map_err(|_| Error::Config)?
        .with_root_certificates(roots).with_no_client_auth();
    let host = ServerName::try_from(settings.hostname.to_owned()).map_err(|_| Error::Config)?;
    let mut tls = ClientConnection::new(Arc::new(config), host).map_err(|_| Error::Transport)?;
    let socket = TcpStream::connect_timeout(&settings.endpoint, CONNECT_TIMEOUT).map_err(transport)?;
    let mut socket = DeadlineSocket(socket);
    while tls.is_handshaking() { tls.complete_io(&mut socket).map_err(transport)?; }
    let leaf = tls.peer_certificates().and_then(|chain| chain.first()).ok_or(Error::Transport)?;
    if hex::encode(Sha256::digest(leaf.as_ref())) != settings.leaf_sha256 {
        return Err(Error::Transport);
    }
    Ok((StreamOwned::new(tls, socket), ca_hash))
}

fn line(reader: &mut impl BufRead) -> Result<Zeroizing<Vec<u8>>> {
    let mut bytes = Zeroizing::new(Vec::with_capacity(MAX_LINE + 3));
    reader.take((MAX_LINE + 3) as u64).read_until(b'\n', &mut bytes).map_err(transport_io)?;
    let len = bytes.len().checked_sub(2).ok_or(Error::Protocol)?;
    if len > MAX_LINE || &bytes[len..] != b"\r\n" || !bytes[..len].iter().all(|b| (b' '..=b'~').contains(b)) {
        return Err(Error::Protocol);
    }
    bytes.truncate(len);
    Ok(bytes)
}

fn text(bytes: &[u8]) -> Result<&str> {
    std::str::from_utf8(bytes).map_err(|_| Error::Protocol)
}

fn send<S: Read + Write>(wire: &mut BufReader<S>, cmd: &[u8]) -> Result<()> {
    wire.get_mut().write_all(cmd).and_then(|_| wire.get_mut().flush()).map_err(transport_io)
}

/// Require an exact response tag and status token, without treating server
/// response text as instructions or reporting it in diagnostics.
fn status<'a>(response: &'a str, tag: &str, state: &str) -> Option<&'a str> {
    let (token, remainder) = response.split_once(' ')?;
    if token != tag { return None; }
    let (status, message) = remainder.split_once(' ').unwrap_or((remainder, ""));
    status.eq_ignore_ascii_case(state).then_some(message)
}

fn code(response: &str) -> Option<&str> {
    let (inside, rest) = response.strip_prefix('[')?.split_once(']')?;
    (rest.is_empty() || rest.starts_with(' ')).then_some(inside)
}

fn number(value: &str, zero: bool) -> Option<u32> {
    if value.is_empty() || value.len() > 10 || !value.bytes().all(|b| b.is_ascii_digit())
        || (value.starts_with('0') && (!zero || value != "0"))
    {
        return None;
    }
    value.parse().ok()
}

fn authenticate<S: Read + Write>(wire: &mut BufReader<S>, credentials: Credentials) -> Result<()> {
    let greeting = line(wire)?;
    if status(text(&greeting)?, "*", "OK").is_none() { return Err(Error::Protocol); }
    send(wire, b"a1 CAPABILITY\r\n")?;
    let caps = line(wire)?;
    let items = status(text(&caps)?, "*", "CAPABILITY").ok_or(Error::Protocol)?;
    if !items.split_ascii_whitespace().any(|v| v.eq_ignore_ascii_case("AUTH=PLAIN"))
        || !items.split_ascii_whitespace().any(|v|
            v.eq_ignore_ascii_case("IMAP4rev1") || v.eq_ignore_ascii_case("IMAP4rev2"))
    {
        return Err(Error::Authentication);
    }
    if status(text(&line(wire)?)?, "a1", "OK").is_none() { return Err(Error::Protocol); }
    send(wire, b"a2 AUTHENTICATE PLAIN\r\n")?;
    let continuation = line(wire)?;
    if !matches!(continuation.as_slice(), b"+" | b"+ ") { return Err(Error::Authentication); }
    let response = credentials.wire()?;
    drop(credentials);
    send(wire, &response)?;
    drop(response);
    if status(text(&line(wire)?)?, "a2", "OK").is_none() { return Err(Error::Authentication); }
    Ok(())
}

fn examine_with_epoch<S: Read + Write>(wire: &mut BufReader<S>, expected: Option<u32>)
    -> Result<(u32, u32)> {
    send(wire, b"a3 EXAMINE INBOX\r\n")?;
    let mut epoch = None;
    let mut exists = None;
    for _ in 0..MAX_EXAMINE_LINES {
        let bytes = line(wire)?;
        let response = text(&bytes)?;
        if let Some(message) = status(response, "a3", "OK") {
            if !code(message).is_some_and(|c| c.eq_ignore_ascii_case("READ-ONLY")) {
                return Err(Error::Protocol);
            }
            let epoch = epoch.ok_or(Error::Protocol)?;
            if expected.is_some_and(|expected| epoch != expected) { return Err(Error::Epoch); }
            return Ok((epoch, exists.ok_or(Error::Protocol)?));
        }
        if let Some(message) = status(response, "*", "OK") {
            let code = code(message).ok_or(Error::Protocol)?;
            let (kind, data) = code.split_once(' ').ok_or(Error::Protocol)?;
            if kind.eq_ignore_ascii_case("UIDVALIDITY") {
                let current = number(data, false).ok_or(Error::Protocol)?;
                if expected.is_some_and(|expected| current != expected) { return Err(Error::Epoch); }
                if epoch.replace(current).is_some() { return Err(Error::Protocol); }
            } else {
                let allowed_numeric = ["UIDNEXT", "UNSEEN", "HIGHESTMODSEQ"]
                    .iter().any(|k| kind.eq_ignore_ascii_case(k))
                    && !data.is_empty() && data.len() <= 20
                    && data.bytes().all(|b| b.is_ascii_digit());
                let allowed_flags = kind.eq_ignore_ascii_case("PERMANENTFLAGS") && flags(data);
                if !allowed_numeric && !allowed_flags { return Err(Error::Protocol); }
            }
        } else if let Some(data) = status(response, "*", "FLAGS") {
            if !flags(data) { return Err(Error::Protocol); }
        } else {
            let (value, kind) = response.strip_prefix("* ").and_then(|s| s.split_once(' ')).ok_or(Error::Protocol)?;
            let value = number(value, true).ok_or(Error::Protocol)?;
            if kind.eq_ignore_ascii_case("EXISTS") {
                if exists.replace(value).is_some() { return Err(Error::Protocol); }
            } else if !kind.eq_ignore_ascii_case("RECENT") {
                return Err(Error::Protocol);
            }
        }
    }
    Err(Error::Protocol)
}

fn flags(value: &str) -> bool {
    value.strip_prefix('(').and_then(|s| s.strip_suffix(')'))
        .is_some_and(|s| !s.contains(['(', ')', '[', ']', '{', '}', '"']))
}

fn untagged_count(response: &str) -> Option<u32> {
    let mut fields = response.split(' ');
    if fields.next() != Some("*") { return None; }
    let count = fields.next().and_then(|value| number(value, false))?;
    let kind = fields.next()?;
    if fields.next().is_some() { return None; }
    (kind.eq_ignore_ascii_case("EXISTS") || kind.eq_ignore_ascii_case("RECENT"))
        .then_some(count)
}

fn fetch_one<S: Read + Write>(wire: &mut BufReader<S>, tag:&str, uid: u32, exists: u32,
    max_bytes:usize, body: &mut impl Write) -> Result<usize>
{
    if max_bytes==0||max_bytes>MAX_FETCH_FILE{return Err(Error::Protocol);}
    send(wire, format!("{tag} UID FETCH {uid} (UID RFC822.SIZE BODY.PEEK[]<0.{}>)\r\n", max_bytes + 1).as_bytes())?;
    let mut current_exists = exists;
    let bytes = loop {
        let candidate = line(wire)?;
        if status(text(&candidate)?, tag, "NO").is_some() { return Err(Error::Missing); }
        if let Some(count) = untagged_count(text(&candidate)?) {
            current_exists = current_exists.max(count);
            continue;
        }
        break candidate;
    };
    let response = text(&bytes)?;
    let mut fields = response.split(' ');
    if fields.next() != Some("*")
        || fields.next().and_then(|s| number(s, false)).is_none_or(|n| n > current_exists)
        || !fields.next().is_some_and(|s| s.eq_ignore_ascii_case("FETCH"))
        || !fields.next().is_some_and(|s| s.eq_ignore_ascii_case("(UID"))
        || fields.next().and_then(|s| number(s, false)) != Some(uid)
        || !fields.next().is_some_and(|s| s.eq_ignore_ascii_case("RFC822.SIZE"))
    {
        return Err(Error::Protocol);
    }
    let size = fields.next().and_then(|s| number(s, false)).ok_or(Error::Protocol)? as usize;
    if size > max_bytes || size > MAX_FETCH_FILE {
        return Err(Error::TooLarge);
    }
    if !fields.next().is_some_and(|s| s.eq_ignore_ascii_case("BODY[]<0>")) {
        return Err(Error::Protocol);
    }
    let literal = fields.next().and_then(|v| v.strip_prefix('{')?.strip_suffix('}'))
        .and_then(|v| number(v, false)).ok_or(Error::Protocol)? as usize;
    if literal != size || fields.next().is_some() { return Err(Error::Truncated); }

    // The caller supplies either a discard sink or a bounded in-memory buffer.
    // No wire event can choose a path or write to an archive.
    let mut scratch = Zeroizing::new([0_u8; 4_096]);
    let mut remaining = literal;
    while remaining != 0 {
        let step = remaining.min(scratch.len());
        wire.read_exact(&mut scratch[..step]).map_err(transport_io)?;
        body.write_all(&scratch[..step]).map_err(transport)?;
        remaining -= step;
    }
    if line(wire)?.as_slice() != b")" { return Err(Error::Truncated); }
    let complete = line(wire)?;
    if !status(text(&complete)?, tag, "OK").is_some_and(|s| !s.starts_with('[')) {
        return Err(Error::Protocol);
    }
    Ok(literal)
}

/// Fetch only a bounded prefix of a message. Used for safe header/summary
/// fallback when RFC822.SIZE is over the body budget; EXAMINE keeps the
/// mailbox read-only and the literal is never allowed to exceed `max_bytes`.
fn fetch_prefix_one<S: Read + Write>(wire: &mut BufReader<S>, tag: &str, uid: u32, exists: u32,
    max_bytes: usize, body: &mut impl Write) -> Result<usize>
{
    if max_bytes == 0 || max_bytes > MAX_FETCH_FILE { return Err(Error::Protocol); }
    send(wire, format!("{tag} UID FETCH {uid} (UID RFC822.SIZE BODY.PEEK[]<0.{}>)\r\n",
        max_bytes.saturating_sub(1)).as_bytes())?;
    let mut current_exists = exists;
    let bytes = loop {
        let candidate = line(wire)?;
        if status(text(&candidate)?, tag, "NO").is_some() { return Err(Error::Missing); }
        if let Some(count) = untagged_count(text(&candidate)?) {
            current_exists = current_exists.max(count);
            continue;
        }
        break candidate;
    };
    let response = text(&bytes)?;
    let mut fields = response.split(' ');
    if fields.next() != Some("*")
        || fields.next().and_then(|s| number(s, false)).is_none_or(|n| n > current_exists)
        || !fields.next().is_some_and(|s| s.eq_ignore_ascii_case("FETCH"))
        || !fields.next().is_some_and(|s| s.eq_ignore_ascii_case("(UID"))
        || fields.next().and_then(|s| number(s, false)) != Some(uid)
        || !fields.next().is_some_and(|s| s.eq_ignore_ascii_case("RFC822.SIZE"))
    {
        return Err(Error::Protocol);
    }
    let _size = fields.next().and_then(|s| number(s, false)).ok_or(Error::Protocol)? as usize;
    if !fields.next().is_some_and(|s| s.eq_ignore_ascii_case("BODY[]<0>")) {
        return Err(Error::Protocol);
    }
    let literal = fields.next().and_then(|v| v.strip_prefix('{')?.strip_suffix('}'))
        .and_then(|v| number(v, false)).ok_or(Error::Protocol)? as usize;
    if literal > max_bytes || fields.next().is_some() { return Err(Error::Truncated); }
    let mut scratch = Zeroizing::new([0_u8; 4_096]);
    let mut remaining = literal;
    while remaining != 0 {
        let step = remaining.min(scratch.len());
        wire.read_exact(&mut scratch[..step]).map_err(transport_io)?;
        body.write_all(&scratch[..step]).map_err(transport)?;
        remaining -= step;
    }
    if line(wire)?.as_slice() != b")" { return Err(Error::Truncated); }
    let complete = line(wire)?;
    if !status(text(&complete)?, tag, "OK").is_some_and(|s| !s.starts_with('[')) {
        return Err(Error::Protocol);
    }
    Ok(literal)
}

type Fetched = (usize, Option<Zeroizing<String>>, [u8; 32]);
type Session = (BufReader<Tls>, Option<Zeroizing<String>>, [u8; 32],u32);

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn start_selected_session(settings:&Settings<'_>,expected_account:Option<&str>)->Result<Session> {
    settings.validate()?;
    let credentials = Credentials::load()?;
    let account = if let Some(expected) = expected_account {
        let account = credentials.account()?;
        if hex::encode(Sha256::digest(account.as_bytes())) != expected {
            return Err(Error::AccountScope);
        }
        Some(Zeroizing::new(account.to_owned()))
    } else { None };
    let (tls, ca_hash) = connect(settings)?;
    let mut wire = BufReader::new(tls);
    authenticate(&mut wire, credentials)?;
    let (_, exists) = examine_with_epoch(&mut wire, Some(settings.uidvalidity))?;
    if exists == 0 { return Err(Error::Protocol); }
    Ok((wire,account,ca_hash,exists))
}

fn logout<S:Read+Write>(wire:&mut BufReader<S>,tag:&str)->Result<()> {
    send(wire,format!("{tag} LOGOUT\r\n").as_bytes())?;
    if status(text(&line(wire)?)?, "*", "BYE").is_none()
        || status(text(&line(wire)?)?, tag, "OK").is_none()
    {
        return Err(Error::Protocol);
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn fetch_from_private_stdin(settings: &Settings<'_>, expected_account: Option<&str>,
    body: &mut impl Write) -> Result<Fetched>
{
    let (mut wire,account,ca_hash,exists)=start_selected_session(settings,expected_account)?;
    let octets = fetch_one(&mut wire, "a4", settings.uid, exists, MAX_FILE, body)?;
    logout(&mut wire,"a5")?;
    Ok((octets, account, ca_hash))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn valid_uid_selection(uids:&[u32],previous:u32)->bool {
    (2..=MAX_EXPLICIT_UIDS).contains(&uids.len()) && uids[0]>previous
        && uids.windows(2).all(|pair|pair[0]<pair[1])
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
type ExplicitBatch = (Zeroizing<String>, [u8; 32], Vec<Zeroizing<Vec<u8>>>);

/// One pinned TLS session with exactly the supplied, validated UID sequence.
/// Refuse an oversized literal before copying any of it into an item buffer.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn fetch_explicit_batch(settings:&Settings<'_>,expected_account:&str,uids:&[u32])
    ->Result<ExplicitBatch> {
    if !valid_uid_selection(uids,0)||uids.first().copied()!=Some(settings.uid) {return Err(Error::Config);}
    let (mut wire,account,ca_hash,exists)=start_selected_session(settings,Some(expected_account))?;
    let mut remaining=MAX_BATCH_RAW;
    let mut bodies=Vec::with_capacity(uids.len());
    for (index,&uid) in uids.iter().enumerate() {
        if remaining==0 {return Err(Error::Protocol);}
        let mut buffer=Zeroizing::new(Vec::new());
        let tag=format!("a{}",index+4);
        let used=fetch_one(&mut wire,&tag,uid,exists,remaining,&mut *buffer)?;
        if used!=buffer.len(){return Err(Error::Protocol);}
        remaining=remaining.checked_sub(used).ok_or(Error::Protocol)?;
        bodies.push(buffer);
    }
    logout(&mut wire,"a99")?;
    Ok((account.ok_or(Error::AccountScope)?,ca_hash,bodies))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn fetch_for_import(settings: &Settings<'_>, expected_account: &str,
    body: &mut Zeroizing<Vec<u8>>) -> Result<(Zeroizing<String>, [u8; 32])>
{
    let (octets, account, ca_hash) = fetch_from_private_stdin(settings, Some(expected_account), &mut **body)?;
    if octets != body.len() { return Err(Error::Protocol); }
    Ok((account.ok_or(Error::AccountScope)?, ca_hash))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn preview_from_private_stdin(settings: &Settings<'_>) -> Result<Preview> {
    let (octets, _, _) = fetch_from_private_stdin(settings, None, &mut io::sink())?;
    Ok(Preview { mode: "imap-readonly-preview", uidvalidity: settings.uidvalidity,
        uid: settings.uid, octets, archive_written: false })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    struct Pipe {
        reads: Cursor<Vec<u8>>,
        writes: Vec<u8>,
    }
    impl Read for Pipe {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.reads.read(buffer)
        }
    }
    impl Write for Pipe {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.writes.extend_from_slice(buffer);
            Ok(buffer.len())
        }
        fn flush(&mut self) -> io::Result<()> { Ok(()) }
    }

    #[test]
    fn uid_search_uses_bounded_range_and_filters_stale_low_uid() {
        let mut pipe = Pipe {
            reads: Cursor::new(b"* SEARCH 1 2 3 5 7\r\na4 OK SEARCH completed\r\n".to_vec()),
            writes: Vec::new(),
        };
        let mut wire = BufReader::new(pipe);
        let uids = search_after(&mut wire, "a4", 2, 2).unwrap();
        assert_eq!(uids, vec![3, 5]);
        assert_eq!(wire.get_ref().writes, b"a4 UID SEARCH UID 3:*\r\n");
    }

    #[test]
    fn uid_search_accepts_large_provider_line_but_rejects_oversized_response() {
        let mut large = b"* SEARCH".to_vec();
        for uid in 1..=1000u32 {
            large.extend_from_slice(format!(" {uid}").as_bytes());
        }
        large.extend_from_slice(b"\r\na4 OK done\r\n");
        let mut wire = BufReader::new(Pipe { reads: Cursor::new(large), writes: Vec::new() });
        let uids = search_after(&mut wire, "a4", 10, 5).unwrap();
        assert_eq!(uids, vec![11, 12, 13, 14, 15]);

        let mut huge = Vec::from(b"* SEARCH 1".as_slice());
        huge.extend(std::iter::repeat(b' ').take(MAX_SEARCH_LINE + 10));
        let mut wire = BufReader::new(Pipe { reads: Cursor::new(huge), writes: Vec::new() });
        assert!(matches!(search_after(&mut wire, "a4", 0, 5), Err(Error::Protocol)));
    }

    #[test]
    fn fetch_classifies_oversize_and_literal_truncation_before_copying() {
        let mut too_large = BufReader::new(Pipe {
            reads: Cursor::new(
                b"* 1 FETCH (UID 9 RFC822.SIZE 9000000 BODY[]<0>{9000000}\r\n".to_vec()
            ),
            writes: Vec::new(),
        });
        assert!(matches!(
            fetch_one(&mut too_large, "a4", 9, 1, MAX_FETCH_FILE, &mut io::sink()),
            Err(Error::TooLarge)
        ));
        let mut truncated = BufReader::new(Pipe {
            reads: Cursor::new(
                b"* 1 FETCH (UID 9 RFC822.SIZE 10 BODY[]<0> {5}\r\n".to_vec()
            ),
            writes: Vec::new(),
        });
        assert!(matches!(
            fetch_one(&mut truncated, "a4", 9, 1, 100, &mut io::sink()),
            Err(Error::Truncated)
        ));
    }
}

const MAX_SEARCH_LINES: usize = 8;
const MAX_SEARCH_RESULTS: usize = 256;
const MAX_SEARCH_LINE: usize = 64 * 1024;

fn search_line(reader: &mut impl BufRead) -> Result<Zeroizing<Vec<u8>>> {
    let mut bytes = Zeroizing::new(Vec::with_capacity(1024));
    reader.take((MAX_SEARCH_LINE + 3) as u64).read_until(b'\n', &mut bytes).map_err(transport_io)?;
    let len = bytes.len().checked_sub(2).ok_or(Error::Protocol)?;
    if len > MAX_SEARCH_LINE || &bytes[len..] != b"\r\n"
        || !bytes[..len].iter().all(|b| (b' '..=b'~').contains(b))
    {
        return Err(Error::Protocol);
    }
    bytes.truncate(len);
    Ok(bytes)
}

fn parse_search_line(response: &str, after: u32, limit: usize, out: &mut Vec<u32>) -> Result<()> {
    let Some(data) = status(response, "*", "SEARCH") else { return Err(Error::Protocol); };
    if data.trim().is_empty() { return Ok(()); }
    for token in data.split_ascii_whitespace() {
        let uid = number(token, false).ok_or(Error::Protocol)?;
        if uid > after && out.len() < limit {
            out.push(uid);
        }
    }
    Ok(())
}

fn search_after<S: Read + Write>(wire: &mut BufReader<S>, tag: &str, after: u32,
    limit: usize) -> Result<Vec<u32>> {
    if limit == 0 || limit > MAX_SEARCH_RESULTS { return Err(Error::Config); }
    if after == u32::MAX { return Ok(Vec::new()); }
    send(wire, format!("{tag} UID SEARCH UID {}:*\r\n", after + 1).as_bytes())?;
    let mut found = Vec::new();
    for _ in 0..MAX_SEARCH_LINES {
        let line = search_line(wire)?;
        let response = text(&line)?;
        if let Some(message) = status(response, tag, "OK") {
            if message.starts_with('[') { return Err(Error::Protocol); }
            found.sort_unstable();
            found.dedup();
            found.truncate(limit);
            return Ok(found);
        }
        parse_search_line(response, after, limit, &mut found)?;
    }
    Err(Error::Protocol)
}

/// One pinned, read-only IMAP session used by the native Email synchronizer.
/// Only EXAMINE, UID SEARCH and bounded UID FETCH with BODY.PEEK are emitted.
pub(crate) struct MailboxSession {
    wire: BufReader<Tls>,
    exists: u32,
    uidvalidity: u32,
    next_tag: u32,
    ca_hash: [u8; 32],
}

impl MailboxSession {
    pub(crate) fn open(settings: &Settings<'_>, account: &str, password: &str)
        -> Result<Self>
    {
        settings.validate_endpoint()?;
        if !canonical_account(account) { return Err(Error::AccountScope); }
        let credentials = Credentials::from_parts(account, password)?;
        let (tls, ca_hash) = connect(settings)?;
        let mut wire = BufReader::new(tls);
        authenticate(&mut wire, credentials)?;
        let (uidvalidity, exists) = examine_with_epoch(&mut wire, None)?;
        Ok(Self { wire, exists, uidvalidity, next_tag: 4, ca_hash })
    }

    pub(crate) fn uidvalidity(&self) -> u32 { self.uidvalidity }
    pub(crate) fn exists(&self) -> u32 { self.exists }
    pub(crate) fn ca_hash(&self) -> [u8; 32] { self.ca_hash }

    pub(crate) fn search_after(&mut self, after: u32, limit: usize) -> Result<Vec<u32>> {
        let tag = format!("a{}", self.next_tag);
        self.next_tag = self.next_tag.saturating_add(1);
        search_after(&mut self.wire, &tag, after, limit)
    }

    pub(crate) fn fetch_uid(&mut self, uid: u32, max_bytes: usize) -> Result<Zeroizing<Vec<u8>>> {
        if uid == 0 { return Err(Error::Config); }
        if max_bytes == 0 || max_bytes > MAX_FETCH_FILE { return Err(Error::Config); }
        let tag = format!("a{}", self.next_tag);
        self.next_tag = self.next_tag.saturating_add(1);
        let mut body = Zeroizing::new(Vec::new());
        let used = fetch_one(&mut self.wire, &tag, uid, self.exists, max_bytes, &mut *body)?;
        if used != body.len() { return Err(Error::Truncated); }
        Ok(body)
    }

    pub(crate) fn fetch_prefix(&mut self, uid: u32, max_bytes: usize)
        -> Result<Zeroizing<Vec<u8>>>
    {
        if uid == 0 { return Err(Error::Config); }
        if max_bytes == 0 || max_bytes > MAX_FETCH_FILE { return Err(Error::Config); }
        let tag = format!("a{}", self.next_tag);
        self.next_tag = self.next_tag.saturating_add(1);
        let mut body = Zeroizing::new(Vec::new());
        let used = fetch_prefix_one(&mut self.wire, &tag, uid, self.exists, max_bytes, &mut *body)?;
        if used != body.len() { return Err(Error::Truncated); }
        Ok(body)
    }

    pub(crate) fn raw_logout(&mut self) -> Result<()> {
        let tag = format!("a{}", self.next_tag);
        self.next_tag = self.next_tag.saturating_add(1);
        logout(&mut self.wire, &tag)
    }

    pub(crate) fn logout(mut self) -> Result<()> {
        self.raw_logout()
    }
}
