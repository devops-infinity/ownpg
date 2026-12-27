use std::convert::Infallible;
use std::fmt;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, ready};

use bytes::BytesMut;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, ReadBuf};
use tokio_postgres::tls::{ChannelBinding, MakeTlsConnect, TlsConnect, TlsStream};
use tokio_postgres_rustls::MakeRustlsConnect;

use crate::config::{SslMode, SslNegotiation};

type BoxedError = Box<dyn std::error::Error + Send + Sync>;
type RustlsConnect<S> = <MakeRustlsConnect as MakeTlsConnect<S>>::TlsConnect;
type RustlsStream<S> = <MakeRustlsConnect as MakeTlsConnect<S>>::Stream;

const TLS_ACCEPTED: u8 = b'S';
const AUTHENTICATION: u8 = b'R';
const ERROR: u8 = b'E';
const READY: u8 = b'Z';
const SIGNED_IN: u32 = 0;
const CLEAR_TEXT_PASSWORD: u32 = 3;
const LENGTH_FIELD: usize = 4;
const LENGTH_AND_CODE: usize = 8;

pub(crate) const CLEAR_TEXT_REFUSED: &str = "the server asked for the password in clear text over a connection that is not encrypted, so the password was not sent; turn TLS on at the server and set sslmode=require or verify-full, or let the server ask for it with scram-sha-256; only sslmode=disable sends it as it is";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TlsRequest {
    Never,
    IfOffered,
    Needed,
    AtOnce,
}

impl TlsRequest {
    const fn of(mode: SslMode, negotiation: SslNegotiation) -> Self {
        match (mode, negotiation) {
            (SslMode::Disable, _) => Self::Never,
            (SslMode::Allow | SslMode::Prefer, _) => Self::IfOffered,
            (_, SslNegotiation::Postgres) => Self::Needed,
            (_, SslNegotiation::Direct) => Self::AtOnce,
        }
    }
}

#[derive(Clone)]
pub struct Negotiator {
    tls: MakeRustlsConnect,
    request: TlsRequest,
    is_clear_text_refused: bool,
    is_encrypted: Arc<AtomicBool>,
}

impl fmt::Debug for Negotiator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Negotiator")
            .field("request", &self.request)
            .field("is_clear_text_refused", &self.is_clear_text_refused)
            .field("is_encrypted", &self.is_encrypted)
            .finish_non_exhaustive()
    }
}

impl Negotiator {
    pub(super) fn new(
        tls: MakeRustlsConnect,
        mode: SslMode,
        negotiation: SslNegotiation,
        is_clear_text_refused: bool,
    ) -> Self {
        Self {
            tls,
            request: TlsRequest::of(mode, negotiation),
            is_clear_text_refused,
            is_encrypted: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(super) fn is_encrypted(&self) -> bool {
        self.is_encrypted.load(Ordering::Acquire)
    }
}

impl<S> MakeTlsConnect<S> for Negotiator
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Stream = Wire<S, RustlsStream<S>>;
    type TlsConnect = Negotiation<S>;
    type Error = Infallible;

    fn make_tls_connect(&mut self, domain: &str) -> Result<Self::TlsConnect, Infallible> {
        let tls = match MakeTlsConnect::<S>::make_tls_connect(&mut self.tls, domain) {
            Ok(tls) => tls,
            Err(never) => match never {},
        };
        Ok(Negotiation {
            tls,
            request: self.request,
            is_clear_text_refused: self.is_clear_text_refused,
            is_encrypted: Arc::clone(&self.is_encrypted),
        })
    }
}

pub struct Negotiation<S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    tls: RustlsConnect<S>,
    request: TlsRequest,
    is_clear_text_refused: bool,
    is_encrypted: Arc<AtomicBool>,
}

impl<S> fmt::Debug for Negotiation<S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Negotiation")
            .field("request", &self.request)
            .finish_non_exhaustive()
    }
}

async fn server_takes_tls<S>(stream: &mut S) -> io::Result<bool>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut request = BytesMut::new();
    postgres_protocol::message::frontend::ssl_request(&mut request);
    stream.write_all(&request).await?;
    stream.flush().await?;
    Ok(stream.read_u8().await? == TLS_ACCEPTED)
}

impl<S> TlsConnect<S> for Negotiation<S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Stream = Wire<S, RustlsStream<S>>;
    type Error = BoxedError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Stream, BoxedError>> + Send>>;

    fn connect(self, mut stream: S) -> Self::Future {
        Box::pin(async move {
            let takes_tls = match self.request {
                TlsRequest::Never => false,
                TlsRequest::AtOnce => true,
                TlsRequest::IfOffered | TlsRequest::Needed => server_takes_tls(&mut stream).await?,
            };
            if takes_tls {
                let inner = self.tls.connect(stream).await?;
                self.is_encrypted.store(true, Ordering::Release);
                return Ok(Wire::Encrypted { inner });
            }
            if self.request == TlsRequest::Needed {
                return Err("server does not support TLS".into());
            }
            self.is_encrypted.store(false, Ordering::Release);
            Ok(Wire::Plain {
                inner: stream,
                sign_in: self.is_clear_text_refused.then(SignInWatch::default),
            })
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Seen {
    Nothing,
    SignInEnded,
    ClearTextAsked,
}

#[derive(Debug, Default)]
pub struct SignInWatch {
    header: Vec<u8>,
    bytes_to_skip: usize,
}

impl SignInWatch {
    fn skip_the_rest(&mut self, length: [u8; 4], already_read: usize) {
        let length = usize::try_from(u32::from_be_bytes(length)).unwrap_or(usize::MAX);
        self.bytes_to_skip = length.saturating_sub(already_read);
        self.header.clear();
    }

    fn look(&mut self, bytes: &[u8]) -> Seen {
        for byte in bytes {
            if self.bytes_to_skip > 0 {
                self.bytes_to_skip = self.bytes_to_skip.saturating_sub(1);
                continue;
            }
            self.header.push(*byte);
            match *self.header.as_slice() {
                [ERROR | READY, ..] => return Seen::SignInEnded,
                [AUTHENTICATION, a, b, c, d, e, f, g, h] => {
                    match u32::from_be_bytes([e, f, g, h]) {
                        SIGNED_IN => return Seen::SignInEnded,
                        CLEAR_TEXT_PASSWORD => return Seen::ClearTextAsked,
                        _ => self.skip_the_rest([a, b, c, d], LENGTH_AND_CODE),
                    }
                }
                [tag, a, b, c, d] if tag != AUTHENTICATION => {
                    self.skip_the_rest([a, b, c, d], LENGTH_FIELD);
                }
                _ => {}
            }
        }
        Seen::Nothing
    }
}

pin_project_lite::pin_project! {
    #[project = WireParts]
    pub enum Wire<S, E> {
        Plain { #[pin] inner: S, sign_in: Option<SignInWatch> },
        Encrypted { #[pin] inner: E },
    }
}

impl<S, E> fmt::Debug for Wire<S, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Plain { .. } => "Wire::Plain",
            Self::Encrypted { .. } => "Wire::Encrypted",
        })
    }
}

impl<S, E> TlsStream for Wire<S, E>
where
    S: AsyncRead + AsyncWrite + Unpin,
    E: TlsStream + Unpin,
{
    fn channel_binding(&self) -> ChannelBinding {
        match self {
            Self::Plain { .. } => ChannelBinding::none(),
            Self::Encrypted { inner } => inner.channel_binding(),
        }
    }
}

impl<S: AsyncRead, E: AsyncRead> AsyncRead for Wire<S, E> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let (inner, sign_in) = match self.project() {
            WireParts::Encrypted { inner } => return inner.poll_read(cx, buffer),
            WireParts::Plain { inner, sign_in } => (inner, sign_in),
        };
        let filled_before = buffer.filled().len();
        ready!(inner.poll_read(cx, buffer))?;
        let Some(watch) = sign_in else {
            return Poll::Ready(Ok(()));
        };
        let arrived = buffer.filled().get(filled_before..).unwrap_or_default();
        match watch.look(arrived) {
            Seen::Nothing => {}
            Seen::SignInEnded => *sign_in = None,
            Seen::ClearTextAsked => {
                buffer.set_filled(filled_before);
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    CLEAR_TEXT_REFUSED,
                )));
            }
        }
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncWrite, E: AsyncWrite> AsyncWrite for Wire<S, E> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.project() {
            WireParts::Plain { inner, .. } => inner.poll_write(cx, bytes),
            WireParts::Encrypted { inner } => inner.poll_write(cx, bytes),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.project() {
            WireParts::Plain { inner, .. } => inner.poll_flush(cx),
            WireParts::Encrypted { inner } => inner.poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.project() {
            WireParts::Plain { inner, .. } => inner.poll_shutdown(cx),
            WireParts::Encrypted { inner } => inner.poll_shutdown(cx),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SASL: [u8; 13] = [b'R', 0, 0, 0, 12, 0, 0, 0, 10, b'S', b'C', b'R', b'M'];
    const CLEAR_TEXT: [u8; 9] = [b'R', 0, 0, 0, 8, 0, 0, 0, 3];
    const NOTICE: [u8; 7] = [b'N', 0, 0, 0, 6, b'R', b'R'];
    const OK: [u8; 9] = [b'R', 0, 0, 0, 8, 0, 0, 0, 0];

    #[test]
    fn a_clear_text_request_is_seen_wherever_the_bytes_are_cut() {
        let stream = [&NOTICE[..], &SASL[..], &CLEAR_TEXT[..]].concat();
        for cut in 0..stream.len() {
            let (first, second) = stream.split_at(cut);
            let mut watch = SignInWatch::default();
            assert_eq!(watch.look(first), Seen::Nothing, "{cut}");
            assert_eq!(watch.look(second), Seen::ClearTextAsked, "{cut}");
        }
    }

    #[test]
    fn a_finished_sign_in_ends_the_watch_and_other_methods_go_on() {
        let mut watch = SignInWatch::default();
        assert_eq!(
            watch.look(&[&NOTICE[..], &SASL[..]].concat()),
            Seen::Nothing
        );
        assert_eq!(watch.look(&OK), Seen::SignInEnded);
        assert_eq!(SignInWatch::default().look(b"E"), Seen::SignInEnded);
    }

    #[test]
    fn each_sslmode_asks_for_tls_in_one_way() {
        use SslNegotiation::{Direct, Postgres};
        for (mode, negotiation, expected) in [
            (SslMode::Disable, Postgres, TlsRequest::Never),
            (SslMode::Allow, Postgres, TlsRequest::IfOffered),
            (SslMode::Prefer, Postgres, TlsRequest::IfOffered),
            (SslMode::Require, Postgres, TlsRequest::Needed),
            (SslMode::VerifyCa, Postgres, TlsRequest::Needed),
            (SslMode::VerifyFull, Postgres, TlsRequest::Needed),
            (SslMode::Require, Direct, TlsRequest::AtOnce),
            (SslMode::VerifyFull, Direct, TlsRequest::AtOnce),
        ] {
            assert_eq!(TlsRequest::of(mode, negotiation), expected, "{mode:?}");
        }
    }
}
