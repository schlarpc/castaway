//! The NVHTTP transport — the thin I/O shim under [`crate::nvhttp`].
//!
//! Two things make this more than "issue a GET". First, TLS here is *pinned, not
//! validated*: the host's certificate is self-signed and was handed to us during
//! pairing, so the only correct check is "is this byte-for-byte the certificate we
//! paired with" — a webpki roots check would fail every host, and skipping
//! verification entirely would accept any. Second, our client certificate is presented
//! on every request; it is the credential, and a host that has forgotten it answers
//! `401` with an XML body rather than failing the handshake.
//!
//! That first point is why this module owns its HTTP rather than borrowing a client.
//! ureq 3 takes root certificates, not a rustls `ClientConfig`, so it has nowhere to
//! put a custom [`ServerCertVerifier`] — and a roots check is exactly the wrong one
//! here. NVHTTP is small enough that this costs little: every request is a `GET`,
//! every answer is an XML body, and there is nothing to redirect, cookie, or pool.
//! The split follows rule 3: [`encode_request`] and [`ResponseParser`] are pure and
//! tested against byte fixtures; [`NvHttpClient::send`] only moves bytes between them
//! and a socket. Plain HTTP and HTTPS share the same code path, differing only in
//! the stream the bytes go through.
//!
//! Requests are synchronous and run on a blocking thread, matching how the rest of the
//! workspace treats short control-plane HTTP. Every request but one has a read
//! deadline; pairing phase 1 waits on a person typing a PIN, which is a wait to allow
//! rather than a timeout to tune (see [`Responder`]).

use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned};
use thiserror::Error;
use tracing::debug;

use crate::error::GameStreamError;
use crate::identity::ClientIdentity;
use crate::nvhttp::{Request, Responder, Transport};

/// How long to wait for the TCP handshake — ureq 2's default, which is what this
/// transport ran with before it owned its sockets.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a read or write may stall when the answer waits on the host alone. The
/// slowest such answer is `/launch`, which returns only once the host has started the
/// app and its encoder; moonlight-qt allows it two minutes, so this does too.
pub const HOST_TIMEOUT: Duration = Duration::from_secs(120);

/// The largest response head accepted. NVHTTP heads are a few hundred bytes.
pub const MAX_HEAD_BYTES: usize = 64 * 1024;

/// The largest response body accepted — ureq 2's `into_string` cap, kept rather than
/// tightened: an app list with box art URLs for a large library is the biggest body
/// NVHTTP sends, and nothing here knows how large that gets.
pub const MAX_BODY_BYTES: usize = 10 * 1024 * 1024;

/// The longest chunk-size or trailer line accepted in a chunked body.
const MAX_CHUNK_LINE_BYTES: usize = 4 * 1024;

/// Which step of an exchange a [`GameStreamError::Transport`] came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// Looking the host name up.
    Resolve,
    /// Opening the TCP connection.
    Connect,
    /// The TLS handshake, including the pinned-certificate check.
    Handshake,
    /// Writing the request.
    Send,
    /// Reading the response.
    Receive,
}

impl std::fmt::Display for Stage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Resolve => "name resolution",
            Self::Connect => "connect",
            Self::Handshake => "TLS handshake",
            Self::Send => "send",
            Self::Receive => "receive",
        })
    }
}

/// Bytes on the wire that are not an HTTP/1.1 exchange this client accepts.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum WireError {
    /// The request target would not survive the request line (whitespace or a
    /// control byte in it) — a bug in whoever built it, refused rather than sent.
    #[error("request target is not a valid HTTP request-target")]
    RequestTarget,
    /// No blank line within [`MAX_HEAD_BYTES`].
    #[error("response head exceeds {limit} bytes")]
    HeadTooLarge {
        /// The cap that was hit.
        limit: usize,
    },
    /// The first line is not `HTTP/1.x NNN reason`.
    #[error("malformed status line")]
    StatusLine,
    /// A header line is not `name: value`.
    #[error("malformed header line")]
    Header,
    /// `Content-Length` is not a number, or appears twice with different values.
    #[error("invalid Content-Length")]
    ContentLength,
    /// A `Transfer-Encoding` other than plain `chunked`.
    #[error("unsupported Transfer-Encoding {0:?}")]
    TransferEncoding(String),
    /// A chunk-size line, chunk terminator, or trailer that does not parse.
    #[error("malformed chunked body")]
    Chunk,
    /// The body is larger than the cap.
    #[error("response body exceeds {limit} bytes")]
    BodyTooLarge {
        /// The cap that was hit.
        limit: usize,
    },
    /// The connection closed before the framing said the response was complete.
    #[error("connection closed mid-response")]
    Truncated,
    /// The body is not UTF-8, so it cannot be the XML NVHTTP promises.
    #[error("response body is not UTF-8")]
    NotUtf8,
}

/// A complete response: the status and the de-framed body. The status is carried but
/// not acted on — NVHTTP puts its verdict in the XML, including on a `401`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    /// The status code.
    pub status: u16,
    /// The body with any chunked framing removed.
    pub body: Vec<u8>,
}

/// Serialise a `GET` for `path_and_query` on `authority` (the `Host` header value).
///
/// `Connection: close` is sent so that a host which neither frames its body nor keeps
/// the connection open still ends the response with EOF, which [`ResponseParser`]
/// accepts as the end of an unframed body.
///
/// # Errors
/// [`WireError::RequestTarget`] if the target or authority contains whitespace or a
/// control byte — which would split the request line or inject a header.
pub fn encode_request(authority: &str, path_and_query: &str) -> Result<Vec<u8>, WireError> {
    let visible = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_graphic());
    if !visible(authority) || !visible(path_and_query) || !path_and_query.starts_with('/') {
        return Err(WireError::RequestTarget);
    }
    Ok(
        format!("GET {path_and_query} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n")
            .into_bytes(),
    )
}

/// Where a [`ResponseParser`] is.
#[derive(Debug)]
enum State {
    /// Still collecting the head.
    Head,
    /// A `Content-Length` body with this many bytes still to come.
    Length(usize),
    /// A chunked body.
    Chunked(Chunk),
    /// No framing: the body runs to EOF.
    UntilClose,
}

/// Where a chunked body is.
#[derive(Debug, Clone, Copy)]
enum Chunk {
    /// Expecting a chunk-size line.
    Size,
    /// Inside a chunk with this many data bytes left.
    Data(usize),
    /// After a chunk's data, expecting its CRLF.
    DataEnd,
    /// After the zero-size chunk: trailer lines until a blank one.
    Trailer,
}

/// What feeding bytes to a [`ResponseParser`] produced.
#[derive(Debug, PartialEq, Eq)]
pub enum Progress {
    /// The response is not complete yet; read more.
    NeedMore,
    /// The response is complete. Bytes after it (there should be none, given
    /// `Connection: close`) are ignored.
    Done(Response),
}

/// An incremental HTTP/1.1 response parser: bytes in, a [`Response`] out once the
/// framing says it is complete. Pure — the caller owns the socket.
///
/// Handles `Content-Length`, `Transfer-Encoding: chunked`, and EOF-delimited bodies;
/// skips interim `1xx` responses; and treats `204`/`304` as bodiless. Both the head
/// and the body are capped.
#[derive(Debug)]
pub struct ResponseParser {
    /// Received bytes not yet consumed.
    buf: Vec<u8>,
    state: State,
    status: u16,
    body: Vec<u8>,
}

impl Default for ResponseParser {
    fn default() -> Self {
        Self::new()
    }
}

impl ResponseParser {
    /// A parser waiting for the first byte of a response.
    #[must_use]
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            state: State::Head,
            status: 0,
            body: Vec::new(),
        }
    }

    /// Feed the next bytes read from the connection.
    ///
    /// # Errors
    /// A [`WireError`] as soon as the bytes so far cannot be a valid response.
    pub fn push(&mut self, bytes: &[u8]) -> Result<Progress, WireError> {
        self.buf.extend_from_slice(bytes);
        loop {
            match self.state {
                State::Head => {
                    let Some(end) = find(&self.buf, b"\r\n\r\n") else {
                        if self.buf.len() > MAX_HEAD_BYTES {
                            return Err(WireError::HeadTooLarge {
                                limit: MAX_HEAD_BYTES,
                            });
                        }
                        return Ok(Progress::NeedMore);
                    };
                    if end > MAX_HEAD_BYTES {
                        return Err(WireError::HeadTooLarge {
                            limit: MAX_HEAD_BYTES,
                        });
                    }
                    let head = parse_head(&self.buf[..end])?;
                    self.buf.drain(..end + 4);
                    if (100..200).contains(&head.status) {
                        // An interim response; the real one follows.
                        continue;
                    }
                    self.status = head.status;
                    if matches!(head.status, 204 | 304) {
                        return Ok(self.done());
                    }
                    self.state = match head.framing {
                        Framing::Chunked => State::Chunked(Chunk::Size),
                        Framing::Length(n) if n > MAX_BODY_BYTES => {
                            return Err(WireError::BodyTooLarge {
                                limit: MAX_BODY_BYTES,
                            })
                        }
                        Framing::Length(n) => State::Length(n),
                        Framing::Close => State::UntilClose,
                    };
                }
                State::Length(remaining) => {
                    let take = remaining.min(self.buf.len());
                    self.body.extend(self.buf.drain(..take));
                    if remaining == take {
                        return Ok(self.done());
                    }
                    self.state = State::Length(remaining - take);
                    return Ok(Progress::NeedMore);
                }
                State::UntilClose => {
                    if self.body.len() + self.buf.len() > MAX_BODY_BYTES {
                        return Err(WireError::BodyTooLarge {
                            limit: MAX_BODY_BYTES,
                        });
                    }
                    self.body.append(&mut self.buf);
                    return Ok(Progress::NeedMore);
                }
                State::Chunked(chunk) => match self.step_chunked(chunk)? {
                    ChunkStep::Next(next) => self.state = State::Chunked(next),
                    ChunkStep::NeedMore(stay) => {
                        self.state = State::Chunked(stay);
                        return Ok(Progress::NeedMore);
                    }
                    ChunkStep::Complete => return Ok(self.done()),
                },
            }
        }
    }

    /// The connection reached EOF.
    ///
    /// # Errors
    /// [`WireError::Truncated`] unless the response is EOF-delimited, in which case
    /// EOF is its end.
    pub fn finish(mut self) -> Result<Response, WireError> {
        match self.state {
            State::UntilClose => match self.done() {
                Progress::Done(response) => Ok(response),
                Progress::NeedMore => Err(WireError::Truncated),
            },
            State::Head | State::Length(_) | State::Chunked(_) => Err(WireError::Truncated),
        }
    }

    fn done(&mut self) -> Progress {
        Progress::Done(Response {
            status: self.status,
            body: std::mem::take(&mut self.body),
        })
    }

    /// Advance a chunked body by one step.
    fn step_chunked(&mut self, chunk: Chunk) -> Result<ChunkStep, WireError> {
        match chunk {
            Chunk::Size => {
                let Some(line) = self.take_line()? else {
                    return Ok(ChunkStep::NeedMore(Chunk::Size));
                };
                // `chunk-size [; ext]` — extensions are legal and meaningless here.
                let digits = match line.iter().position(|&b| b == b';') {
                    Some(i) => &line[..i],
                    None => &line[..],
                }
                .trim_ascii();
                if digits.is_empty()
                    || digits.len() > 16
                    || !digits.iter().all(u8::is_ascii_hexdigit)
                {
                    return Err(WireError::Chunk);
                }
                let size = std::str::from_utf8(digits)
                    .ok()
                    .and_then(|s| usize::from_str_radix(s, 16).ok())
                    .ok_or(WireError::Chunk)?;
                if size == 0 {
                    return Ok(ChunkStep::Next(Chunk::Trailer));
                }
                if self.body.len().saturating_add(size) > MAX_BODY_BYTES {
                    return Err(WireError::BodyTooLarge {
                        limit: MAX_BODY_BYTES,
                    });
                }
                Ok(ChunkStep::Next(Chunk::Data(size)))
            }
            Chunk::Data(remaining) => {
                let take = remaining.min(self.buf.len());
                self.body.extend(self.buf.drain(..take));
                if take == remaining {
                    Ok(ChunkStep::Next(Chunk::DataEnd))
                } else {
                    Ok(ChunkStep::NeedMore(Chunk::Data(remaining - take)))
                }
            }
            Chunk::DataEnd => match self.buf.get(..2) {
                None => Ok(ChunkStep::NeedMore(Chunk::DataEnd)),
                Some(b"\r\n") => {
                    self.buf.drain(..2);
                    Ok(ChunkStep::Next(Chunk::Size))
                }
                Some(_) => Err(WireError::Chunk),
            },
            Chunk::Trailer => match self.take_line()? {
                None => Ok(ChunkStep::NeedMore(Chunk::Trailer)),
                Some(line) if line.is_empty() => Ok(ChunkStep::Complete),
                // Trailer fields carry nothing NVHTTP uses; skip them.
                Some(_) => Ok(ChunkStep::Next(Chunk::Trailer)),
            },
        }
    }

    /// Take one CRLF-terminated line off the front of the buffer, without its CRLF.
    fn take_line(&mut self) -> Result<Option<Vec<u8>>, WireError> {
        match find(&self.buf, b"\r\n") {
            Some(i) if i > MAX_CHUNK_LINE_BYTES => Err(WireError::Chunk),
            Some(i) => {
                let line = self.buf[..i].to_vec();
                self.buf.drain(..i + 2);
                Ok(Some(line))
            }
            None if self.buf.len() > MAX_CHUNK_LINE_BYTES => Err(WireError::Chunk),
            None => Ok(None),
        }
    }
}

/// The outcome of one chunked-body step.
enum ChunkStep {
    /// Progress was made; continue from this state.
    Next(Chunk),
    /// Out of bytes; resume from this state when more arrive.
    NeedMore(Chunk),
    /// The terminating chunk and trailer have been read.
    Complete,
}

/// A parsed response head.
struct Head {
    status: u16,
    framing: Framing,
}

/// How the body after a head is delimited.
enum Framing {
    Length(usize),
    Chunked,
    Close,
}

/// Parse a response head (without its terminating blank line).
fn parse_head(head: &[u8]) -> Result<Head, WireError> {
    let mut lines = head
        .split(|&b| b == b'\n')
        .map(|l| l.strip_suffix(b"\r").unwrap_or(l));
    let status_line = lines.next().ok_or(WireError::StatusLine)?;
    let status_line = std::str::from_utf8(status_line).map_err(|_| WireError::StatusLine)?;
    let mut parts = status_line.splitn(3, ' ');
    if !matches!(parts.next(), Some("HTTP/1.1" | "HTTP/1.0")) {
        return Err(WireError::StatusLine);
    }
    let status = parts
        .next()
        .filter(|code| code.len() == 3 && code.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|code| code.parse::<u16>().ok())
        .filter(|code| (100..600).contains(code))
        .ok_or(WireError::StatusLine)?;

    let mut length: Option<usize> = None;
    let mut chunked = false;
    for line in lines {
        let colon = line
            .iter()
            .position(|&b| b == b':')
            .ok_or(WireError::Header)?;
        let (name, value) = (&line[..colon], line[colon + 1..].trim_ascii());
        if name.is_empty() || !name.iter().all(|&b| b.is_ascii_graphic()) {
            return Err(WireError::Header);
        }
        if name.eq_ignore_ascii_case(b"content-length") {
            let n = std::str::from_utf8(value)
                .ok()
                .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|v| v.parse::<usize>().ok())
                .ok_or(WireError::ContentLength)?;
            if length.is_some_and(|prev| prev != n) {
                return Err(WireError::ContentLength);
            }
            length = Some(n);
        } else if name.eq_ignore_ascii_case(b"transfer-encoding") {
            if value.eq_ignore_ascii_case(b"chunked") {
                chunked = true;
            } else {
                return Err(WireError::TransferEncoding(
                    String::from_utf8_lossy(value).into_owned(),
                ));
            }
        }
    }
    // Transfer-Encoding wins over Content-Length (RFC 9112 §6.3).
    let framing = match (chunked, length) {
        (true, _) => Framing::Chunked,
        (false, Some(n)) => Framing::Length(n),
        (false, None) => Framing::Close,
    };
    Ok(Head { status, framing })
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// A client bound to one host.
pub struct NvHttpClient {
    host: String,
    http_port: u16,
    https_port: u16,
    tls: Option<Arc<ClientConfig>>,
}

impl NvHttpClient {
    /// A client that can only speak plain HTTP — enough for `/serverinfo` and the
    /// first four pairing phases, which is all an unpaired host will answer anyway.
    #[must_use]
    pub fn unpaired(host: impl Into<String>, http_port: u16) -> Self {
        Self {
            host: host.into(),
            http_port,
            https_port: crate::nvhttp::DEFAULT_HTTPS_PORT,
            tls: None,
        }
    }

    /// Add the TLS half: our identity as the client certificate, the host's
    /// certificate as the sole trust anchor.
    ///
    /// # Errors
    /// [`GameStreamError::Http`] if the identity or pinned certificate is unusable.
    pub fn with_tls(
        mut self,
        identity: &ClientIdentity,
        server_cert_der: Vec<u8>,
        https_port: u16,
    ) -> Result<Self, GameStreamError> {
        let key_der = crate::pairing::pem_to_der(identity.key_pem())
            .ok_or_else(|| GameStreamError::Http("client key PEM did not parse".into()))?;
        // Name the provider rather than letting rustls pick one from its crate features:
        // that path *panics* when the features are ambiguous, and since `castaway-update`
        // brought `aws-lc-rs` into the tree beside our `ring` pin (D59), they are.
        let config =
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .map_err(|e| GameStreamError::Http(e.to_string()))?
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(PinnedServerCert {
                    expected: server_cert_der,
                }))
                .with_client_auth_cert(
                    vec![CertificateDer::from(identity.cert_der().to_vec())],
                    PrivateKeyDer::try_from(key_der)
                        .map_err(|e| GameStreamError::Http(format!("client key: {e}")))?,
                )
                .map_err(|e| GameStreamError::Http(e.to_string()))?;
        self.https_port = https_port;
        self.tls = Some(Arc::new(config));
        Ok(self)
    }

    /// Issue a request, returning the XML body whatever the status — a `401` carries
    /// the XML that says *why*, and the caller's parser turns it into `NotPaired`.
    /// Blocking — call from `spawn_blocking`.
    ///
    /// # Errors
    /// [`GameStreamError::Transport`] when the socket or TLS fails,
    /// [`GameStreamError::Wire`] when the answer is not an acceptable HTTP response,
    /// [`GameStreamError::Http`] for a TLS request made by a client that was never
    /// given an identity.
    pub fn send(&self, request: &Request) -> Result<String, GameStreamError> {
        let port = match request.transport {
            Transport::Plain => self.http_port,
            Transport::Tls => self.https_port,
        };
        let host = unbracketed(&self.host);
        let bytes = encode_request(
            &format!("{}:{port}", bracketed(host)),
            &request.path_and_query,
        )?;
        let timeout = match request.responder {
            Responder::Host => Some(HOST_TIMEOUT),
            Responder::Person => None,
        };

        let response = match request.transport {
            Transport::Plain => exchange(&mut connect(host, port, timeout)?, &bytes)?,
            Transport::Tls => {
                let config = self
                    .tls
                    .clone()
                    .ok_or_else(|| GameStreamError::Http("no TLS identity; pair first".into()))?;
                // The verifier ignores the name — the pin is the whole check — but rustls
                // needs one, and an IP literal becomes an IP name with no SNI sent.
                let name = ServerName::try_from(host.to_string()).map_err(|e| {
                    GameStreamError::Http(format!("{host} is not a TLS server name: {e}"))
                })?;
                let conn = ClientConnection::new(config, name)
                    .map_err(|e| GameStreamError::Http(format!("TLS setup: {e}")))?;
                let mut stream = StreamOwned::new(conn, connect(host, port, timeout)?);
                while stream.conn.is_handshaking() {
                    stream
                        .conn
                        .complete_io(&mut stream.sock)
                        .map_err(|source| GameStreamError::Transport {
                            stage: Stage::Handshake,
                            source,
                        })?;
                }
                exchange(&mut stream, &bytes)?
            }
        };
        if response.status != 200 {
            debug!(host = %self.host, status = response.status, path = %request.path_and_query,
                "NVHTTP answered with a non-200 status; the XML body carries the verdict");
        }
        String::from_utf8(response.body).map_err(|_| WireError::NotUtf8.into())
    }
}

/// Open the TCP connection, trying each resolved address in turn.
fn connect(host: &str, port: u16, timeout: Option<Duration>) -> Result<TcpStream, GameStreamError> {
    let transport = |stage| move |source| GameStreamError::Transport { stage, source };
    let addrs = (host, port)
        .to_socket_addrs()
        .map_err(transport(Stage::Resolve))?;
    let mut last = io::Error::new(io::ErrorKind::NotFound, "the host name resolved to nothing");
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(stream) => {
                stream
                    .set_read_timeout(timeout)
                    .map_err(transport(Stage::Connect))?;
                // A request is a few hundred bytes, so a write only stalls on a dead
                // peer — bounded even when the *answer* waits on a person.
                stream
                    .set_write_timeout(Some(HOST_TIMEOUT))
                    .map_err(transport(Stage::Connect))?;
                return Ok(stream);
            }
            Err(e) => last = e,
        }
    }
    Err(transport(Stage::Connect)(last))
}

/// Write the request and read until the parser says the response is complete.
fn exchange<S: Read + Write>(stream: &mut S, request: &[u8]) -> Result<Response, GameStreamError> {
    let transport = |stage| move |source| GameStreamError::Transport { stage, source };
    stream.write_all(request).map_err(transport(Stage::Send))?;
    stream.flush().map_err(transport(Stage::Send))?;
    let mut parser = ResponseParser::new();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        let n = match stream.read(&mut chunk) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            // rustls reports a peer that closed without `close_notify` this way. Treat it
            // as EOF and let the framing decide: a length-framed or chunked body that
            // stopped short is still refused as truncated.
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => 0,
            Err(e) => return Err(transport(Stage::Receive)(e)),
        };
        if n == 0 {
            return Ok(parser.finish()?);
        }
        if let Progress::Done(response) = parser.push(&chunk[..n])? {
            return Ok(response);
        }
    }
}

fn unbracketed(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host)
}

fn bracketed(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

/// Accepts exactly one certificate: the one pairing pinned.
#[derive(Debug)]
struct PinnedServerCert {
    expected: Vec<u8>,
}

impl ServerCertVerifier for PinnedServerCert {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        // Byte equality is the whole check, deliberately. The certificate is
        // self-signed with no name that matches how we dial (an IP), and its validity
        // window is irrelevant to whether it is the host we paired with — Sunshine
        // accepts expired *client* certs for the same reason.
        if end_entity.as_ref() == self.expected {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(
                "host certificate does not match the one pairing pinned".into(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// The pinned verifier's *negative* branch, which nothing else exercises (#191).
    ///
    /// `checks.gamestream-vm` proves the positive case against real Sunshine, and only
    /// ever presents the certificate we paired with — so a refactor that inverted this
    /// comparison, or short-circuited it to `Ok`, would pass every check in the tree while
    /// removing the entire security boundary of a paired session. Byte equality is the
    /// whole check by design, which makes it exactly the kind of thing that looks
    /// redundant to a later reader.
    fn verifier(expected: &[u8]) -> PinnedServerCert {
        PinnedServerCert {
            expected: expected.to_vec(),
        }
    }

    fn verify(v: &PinnedServerCert, presented: &[u8]) -> Result<ServerCertVerified, rustls::Error> {
        v.verify_server_cert(
            &CertificateDer::from(presented.to_vec()),
            &[],
            &ServerName::try_from("192.0.2.1").unwrap(),
            &[],
            UnixTime::now(),
        )
    }

    #[test]
    fn the_certificate_pairing_pinned_is_accepted() {
        let pinned = b"the host certificate we stored at pairing";
        assert!(verify(&verifier(pinned), pinned).is_ok());
    }

    #[test]
    fn any_other_certificate_is_refused() {
        let pinned = b"the host certificate we stored at pairing";
        let err = verify(&verifier(pinned), b"somebody else's certificate")
            .expect_err("a substituted certificate must not verify");
        assert!(
            format!("{err}").contains("does not match the one pairing pinned"),
            "the error should name why: {err}"
        );
    }

    #[test]
    fn a_prefix_of_the_pinned_certificate_is_not_close_enough() {
        // Guards against a comparison that ever becomes `starts_with` or a length-limited
        // memcmp: a truncated presentation is a different certificate, not a partial match.
        let pinned = b"the host certificate we stored at pairing";
        assert!(verify(&verifier(pinned), &pinned[..pinned.len() - 1]).is_err());
        assert!(verify(&verifier(pinned), b"").is_err());
    }

    // --- the wire: request bytes out, response bytes in --------------------------------

    /// Feed `bytes` in pieces of `step`, then EOF if the parser still wants more —
    /// every fixture is run at several split points, since a TCP read can end anywhere.
    fn parse_in_steps(bytes: &[u8], step: usize) -> Result<Response, WireError> {
        let mut parser = ResponseParser::new();
        for piece in bytes.chunks(step) {
            if let Progress::Done(response) = parser.push(piece)? {
                return Ok(response);
            }
        }
        parser.finish()
    }

    fn parse(bytes: &[u8]) -> Result<Response, WireError> {
        let whole = parse_in_steps(bytes, bytes.len().max(1));
        for step in [1, 2, 3, 7, 64] {
            assert_eq!(
                parse_in_steps(bytes, step),
                whole,
                "split every {step} bytes"
            );
        }
        whole
    }

    #[test]
    fn the_request_is_a_bare_get_that_asks_the_host_to_close() {
        assert_eq!(
            encode_request("192.0.2.1:47989", "/serverinfo?uniqueid=ab&uuid=cd").unwrap(),
            b"GET /serverinfo?uniqueid=ab&uuid=cd HTTP/1.1\r\n\
              Host: 192.0.2.1:47989\r\n\
              Connection: close\r\n\r\n"
        );
        assert_eq!(
            encode_request("[fe80::1]:47984", "/applist").unwrap(),
            b"GET /applist HTTP/1.1\r\nHost: [fe80::1]:47984\r\nConnection: close\r\n\r\n"
        );
    }

    #[test]
    fn a_target_that_would_break_the_request_line_is_refused() {
        for target in ["/a b", "/a\r\nX-Injected: 1", "", "applist", "/tab\t"] {
            assert_eq!(
                encode_request("h:1", target),
                Err(WireError::RequestTarget),
                "{target:?}"
            );
        }
        assert_eq!(
            encode_request("h\r\n:1", "/"),
            Err(WireError::RequestTarget)
        );
    }

    /// Sunshine's shape: Simple-Web-Server, `Content-Length`, and a keep-alive
    /// connection it does not close — so the parser must stop on the length, not EOF.
    #[test]
    fn a_content_length_body_ends_at_its_length() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?><root status_code="200"><hostname>h</hostname></root>"#;
        let wire = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\n\r\n{xml}",
            xml.len()
        );
        let mut parser = ResponseParser::new();
        let Progress::Done(response) = parser.push(wire.as_bytes()).unwrap() else {
            panic!("a complete length-framed response must not wait for EOF");
        };
        assert_eq!(response.status, 200);
        assert_eq!(response.body, xml.as_bytes());
        assert_eq!(parse(wire.as_bytes()).unwrap().body, xml.as_bytes());
    }

    /// The case the transport exists to preserve: a host that has forgotten our
    /// certificate answers 401 *with* the XML saying so, and that body must reach the
    /// caller rather than becoming a bare status error.
    #[test]
    fn a_401_keeps_its_xml_body() {
        let xml = r#"<root status_code="401" status_message="The client is not authorized. Certificate verification failed."/>"#;
        let wire = format!(
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\n\r\n{xml}",
            xml.len()
        );
        let response = parse(wire.as_bytes()).unwrap();
        assert_eq!(response.status, 401);
        assert_eq!(response.body, xml.as_bytes());
    }

    #[test]
    fn a_chunked_body_is_reassembled_and_its_framing_dropped() {
        let wire = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
                     5\r\n<root\r\n\
                     A;ext=1\r\n status=\"1\r\n\
                     3\r\n\"/>\r\n\
                     0\r\nX-Trailer: ignored\r\n\r\n";
        let response = parse(wire).unwrap();
        assert_eq!(response.body, b"<root status=\"1\"/>");
    }

    #[test]
    fn transfer_encoding_wins_over_a_content_length() {
        let wire = b"HTTP/1.1 200 OK\r\nContent-Length: 999\r\nTransfer-Encoding: Chunked\r\n\r\n\
                     2\r\nok\r\n0\r\n\r\n";
        assert_eq!(parse(wire).unwrap().body, b"ok");
    }

    #[test]
    fn an_unframed_body_runs_to_eof() {
        let wire = b"HTTP/1.0 200 OK\r\nConnection: close\r\n\r\n<root/>";
        let response = parse(wire).unwrap();
        assert_eq!(response.body, b"<root/>");
    }

    #[test]
    fn an_interim_response_is_skipped_and_bodiless_statuses_have_no_body() {
        let wire = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
        assert_eq!(
            parse(wire).unwrap(),
            Response {
                status: 200,
                body: b"ok".to_vec()
            }
        );
        let wire = b"HTTP/1.1 204 No Content\r\n\r\n";
        assert_eq!(
            parse(wire).unwrap(),
            Response {
                status: 204,
                body: vec![]
            }
        );
    }

    #[test]
    fn a_response_cut_short_is_truncated_not_accepted() {
        for wire in [
            &b""[..],
            b"HTTP/1.1 200 OK\r\nContent-Len",
            b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nshort",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nabc",
            // Every chunk read, but not the terminating zero-size chunk.
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nok\r\n",
        ] {
            assert_eq!(
                parse(wire),
                Err(WireError::Truncated),
                "{:?}",
                String::from_utf8_lossy(wire)
            );
        }
    }

    #[test]
    fn malformed_heads_are_refused_by_kind() {
        let cases: &[(&[u8], WireError)] = &[
            (b"HTTP/2 200 OK\r\n\r\n", WireError::StatusLine),
            (b"ICY 200 OK\r\n\r\n", WireError::StatusLine),
            (b"HTTP/1.1 20 OK\r\n\r\n", WireError::StatusLine),
            (b"HTTP/1.1 999 Nope\r\n\r\n", WireError::StatusLine),
            (
                b"HTTP/1.1 200 OK\r\nno colon here\r\n\r\n",
                WireError::Header,
            ),
            (
                b"HTTP/1.1 200 OK\r\n: empty name\r\n\r\n",
                WireError::Header,
            ),
            (
                b"HTTP/1.1 200 OK\r\nContent-Length: +5\r\n\r\n",
                WireError::ContentLength,
            ),
            (
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Length: 3\r\n\r\n",
                WireError::ContentLength,
            ),
            (
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n",
                WireError::TransferEncoding("gzip, chunked".into()),
            ),
        ];
        for (wire, want) in cases {
            assert_eq!(
                parse(wire).as_ref(),
                Err(want),
                "{:?}",
                String::from_utf8_lossy(wire)
            );
        }
    }

    #[test]
    fn malformed_chunk_framing_is_refused() {
        for wire in [
            &b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n"[..],
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nokXX",
        ] {
            assert_eq!(
                parse(wire),
                Err(WireError::Chunk),
                "{:?}",
                String::from_utf8_lossy(wire)
            );
        }
    }

    #[test]
    fn oversized_heads_and_bodies_are_refused_before_they_are_buffered() {
        // A declared length over the cap is refused on the head alone.
        let wire = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY_BYTES + 1
        );
        assert_eq!(
            ResponseParser::new().push(wire.as_bytes()),
            Err(WireError::BodyTooLarge {
                limit: MAX_BODY_BYTES
            })
        );
        // So is a chunk that would carry the body past it.
        let wire = format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n",
            MAX_BODY_BYTES + 1
        );
        assert_eq!(
            ResponseParser::new().push(wire.as_bytes()),
            Err(WireError::BodyTooLarge {
                limit: MAX_BODY_BYTES
            })
        );
        // An unframed body is cut off as it crosses the cap, not at EOF.
        let mut parser = ResponseParser::new();
        parser.push(b"HTTP/1.1 200 OK\r\n\r\n").unwrap();
        assert_eq!(
            parser.push(&vec![b'x'; MAX_BODY_BYTES]).unwrap(),
            Progress::NeedMore
        );
        assert_eq!(
            parser.push(b"x"),
            Err(WireError::BodyTooLarge {
                limit: MAX_BODY_BYTES
            })
        );
        // A head that never ends.
        let mut parser = ResponseParser::new();
        parser.push(b"HTTP/1.1 200 OK\r\n").unwrap();
        assert_eq!(
            parser.push(&vec![b'a'; MAX_HEAD_BYTES]),
            Err(WireError::HeadTooLarge {
                limit: MAX_HEAD_BYTES
            })
        );
    }

    #[test]
    fn ipv6_hosts_are_bracketed_once_for_the_host_header_and_bare_for_the_socket() {
        assert_eq!(bracketed("fe80::1"), "[fe80::1]");
        assert_eq!(bracketed("[fe80::1]"), "[fe80::1]");
        assert_eq!(bracketed("192.0.2.1"), "192.0.2.1");
        assert_eq!(unbracketed("[fe80::1]"), "fe80::1");
        assert_eq!(unbracketed("host.local"), "host.local");
    }

    // --- the socket: one TLS exchange against a loopback host --------------------------

    /// Serve one TLS connection presenting `host`'s certificate: read the request head,
    /// answer `401` with a chunked XML body, and close without `close_notify` (as a host
    /// that just drops the socket would).
    fn one_shot_tls_host(host: &ClientIdentity) -> (u16, std::thread::JoinHandle<Option<String>>) {
        let key = crate::pairing::pem_to_der(host.key_pem()).unwrap();
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(host.cert_der().to_vec())],
            PrivateKeyDer::try_from(key).unwrap(),
        )
        .unwrap();
        #[allow(clippy::disallowed_methods)] // ephemeral loopback, never faces the LAN
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (tcp, _) = listener.accept().ok()?;
            let conn = rustls::ServerConnection::new(Arc::new(config)).ok()?;
            let mut stream = StreamOwned::new(conn, tcp);
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).ok()?;
                head.push(byte[0]);
            }
            stream
                .write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nTransfer-Encoding: chunked\r\n\r\n\
                      7\r\n<root/>\r\n0\r\n\r\n",
                )
                .ok()?;
            stream.flush().ok()?;
            String::from_utf8(head).ok()
        });
        (port, server)
    }

    #[test]
    fn a_pinned_tls_exchange_returns_the_401_body_and_a_substitute_cert_never_gets_that_far() {
        let host = ClientIdentity::generate().unwrap();
        // A pin one bit away from what the host presents: a different certificate as far
        // as pairing is concerned, however close.
        let mut other_pin = host.cert_der().to_vec();
        if let Some(last) = other_pin.last_mut() {
            *last ^= 1;
        }
        let request = Request {
            transport: Transport::Tls,
            path_and_query: "/applist?uniqueid=ab".into(),
            responder: Responder::Host,
        };

        let (port, server) = one_shot_tls_host(&host);
        let client = NvHttpClient::unpaired("127.0.0.1", 1)
            .with_tls(&host, host.cert_der().to_vec(), port)
            .unwrap();
        assert_eq!(client.send(&request).unwrap(), "<root/>");
        let head = server.join().unwrap().unwrap();
        assert!(
            head.starts_with(&format!(
                "GET /applist?uniqueid=ab HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n"
            )),
            "{head}"
        );

        let (port, server) = one_shot_tls_host(&host);
        let client = NvHttpClient::unpaired("127.0.0.1", 1)
            .with_tls(&host, other_pin, port)
            .unwrap();
        let err = client.send(&request).unwrap_err();
        assert!(
            matches!(
                err,
                GameStreamError::Transport {
                    stage: Stage::Handshake,
                    ..
                }
            ),
            "{err:?}"
        );
        assert_eq!(
            server.join().unwrap(),
            None,
            "no request may cross a failed pin"
        );
    }
}
