use thiserror::Error;

// Resolve `h3` to the same crate the HTTP/3 path uses (mirrors the imports in `proxy/proxy_h3.rs`).
// For s2n-quic, the h3 errors come from the h3 version that `s2n-quic-h3` depends on, which can
// differ from rpxy-lib's own `h3` dependency used for quinn. Using its re-export keeps the `From`
// conversions below in sync with it.
#[cfg(all(feature = "http3-s2n", not(feature = "http3-quinn")))]
use s2n_quic_h3::h3;

pub type RpxyResult<T> = std::result::Result<T, RpxyError>;

/// Describes things that can go wrong in the Rpxy
#[derive(Debug, Error)]
pub enum RpxyError {
  // general errors
  #[error("IO error: {0}")]
  Io(#[from] std::io::Error),

  // TLS errors
  #[error("Failed to build TLS acceptor: {0}")]
  FailedToTlsHandshake(String),
  #[error("TLS handshake failed after ClientHello: {0}")]
  TlsHandshakeFailed(String),
  #[error("No server name in ClientHello")]
  NoServerNameInClientHello,
  #[error("No TLS serving app: {0}")]
  NoTlsServingApp(String),
  #[error("No default crypto provider")]
  NoDefaultCryptoProvider,
  #[error("Failed to build server config: {0}")]
  FailedToBuildServerConfig(String),
  #[error("Failed to update server crypto: {0}")]
  FailedToUpdateServerCrypto(String),
  #[error("No server crypto: {0}")]
  NoServerCrypto(String),

  // hyper errors
  #[error("hyper body manipulation error: {0}")]
  HyperBodyManipulationError(String),
  #[error("New closed in incoming-like")]
  HyperIncomingLikeNewClosed,
  #[error("New body write aborted")]
  HyperNewBodyWriteAborted,
  #[error("Hyper error in serving request or response body type: {0}")]
  HyperBodyError(#[from] hyper::Error),

  // http/3 errors
  #[cfg(any(feature = "http3-quinn", feature = "http3-s2n"))]
  #[error("h3 connection error: {0}")]
  H3ConnectionError(#[from] h3::error::ConnectionError),
  #[cfg(any(feature = "http3-quinn", feature = "http3-s2n"))]
  #[error("h3 connection error: {0}")]
  H3StreamError(#[from] h3::error::StreamError),
  // #[cfg(feature = "http3-s2n")]
  // #[error("H3 error: {0}")]
  // H3Error(#[from] s2n_quic_h3::h3::Error),
  #[cfg(any(feature = "http3-quinn", feature = "http3-s2n"))]
  #[error("Exceeds max request body size for HTTP/3")]
  H3TooLargeBody,
  #[cfg(any(feature = "http3-quinn", feature = "http3-s2n"))]
  #[error("HTTP/3 request body does not match its Content-Length")]
  H3ContentLengthMismatch,
  #[error("Request body exceeded limit: received {received} bytes, maximum allowed {limit}")]
  RequestBodyTooLarge { received: usize, limit: usize },

  #[cfg(feature = "http3-quinn")]
  #[error("Invalid rustls TLS version: {0}")]
  QuinnInvalidTlsProtocolVersion(String),
  #[cfg(feature = "http3-quinn")]
  #[error("Quinn connection error: {0}")]
  QuinnConnectionFailed(#[from] quinn::ConnectionError),

  #[cfg(all(feature = "http3-s2n", not(feature = "http3-quinn")))]
  #[error("s2n-quic validation error: {0}")]
  S2nQuicValidationError(#[from] s2n_quic_core::transport::parameters::ValidationError),
  #[cfg(all(feature = "http3-s2n", not(feature = "http3-quinn")))]
  #[error("s2n-quic connection error: {0}")]
  S2nQuicConnectionError(#[from] s2n_quic_core::connection::Error),
  #[cfg(all(feature = "http3-s2n", not(feature = "http3-quinn")))]
  #[error("s2n-quic start error: {0}")]
  S2nQuicStartError(#[from] s2n_quic::provider::StartError),

  // certificate reloader errors
  #[error("No certificate reloader when building a proxy for TLS")]
  NoCertificateReloader,
  #[error("Certificate reload error: {0}")]
  CertificateReloadError(#[from] hot_reload::ReloaderError<rpxy_certs::ServerCryptoBase>),

  // proxy main errors
  #[error("Failed to build proxy listener spec: {0}")]
  FailedToBuildListenerSpec(#[from] crate::proxy::ListenerSpecBuilderError),
  #[error("Failed to build proxy: {0}")]
  FailedToBuildProxy(#[from] crate::proxy::ProxyBuilderError),

  // backend errors
  #[error("Invalid reverse proxy setting")]
  InvalidReverseProxyConfig,
  #[error("Invalid upstream option setting")]
  InvalidUpstreamOptionSetting,
  #[error("Failed to build backend app: {0}")]
  FailedToBuildBackendApp(#[from] crate::backend::BackendAppBuilderError),
  #[cfg(feature = "sticky-cookie")]
  #[error("Invalid sticky cookie secret: {0}")]
  InvalidStickyCookieSecret(String),
  #[cfg(feature = "sticky-cookie")]
  #[error("Invalid sticky cookie AAD: {0}")]
  InvalidStickyCookieAad(String),
  #[cfg(feature = "sticky-cookie")]
  #[error("Invalid sticky cookie configuration: {0}")]
  InvalidStickyCookieConfig(String),
  #[cfg(feature = "sticky-cookie")]
  #[error("Failed to seal sticky cookie value")]
  FailedToSealStickyCookie,

  // Handler errors
  #[error("Failed to build message handler: {0}")]
  FailedToBuildMessageHandler(#[from] crate::message_handler::HttpMessageHandlerBuilderError),
  #[error("Failed to upgrade request: {0}")]
  FailedToUpgradeRequest(String),
  #[error("Failed to upgrade response: {0}")]
  FailedToUpgradeResponse(String),
  #[error("Failed to copy bidirectional for upgraded connections: {0}")]
  FailedToCopyBidirectional(String),

  // Forwarder errors
  #[error("Failed to build forwarder: {0}")]
  FailedToBuildForwarder(String),
  #[error("Failed to build health check client: {0}")]
  FailedToBuildHealthCheckClient(String),
  #[error("Failed to fetch from upstream: {0}")]
  FailedToFetchFromUpstream(String),

  // Upstream connection setting errors
  #[error("Unsupported upstream option")]
  UnsupportedUpstreamOption,

  // Cache error map
  #[cfg(feature = "cache")]
  #[error("Cache error: {0}")]
  CacheError(#[from] crate::forwarder::CacheError),

  // Task errors
  #[error("Task join error (panic or cancellation): {0}")]
  TaskJoinError(#[from] tokio::task::JoinError),

  // Others
  /// No Acme server config for Acme challenge
  #[cfg(feature = "acme")]
  #[error("No Acme server config")]
  NoAcmeServerConfig,
}

/// `!` (and its alias `std::convert::Infallible`) has no values, so this conversion never runs.
/// It lets generic bounds such as `B::Error: Into<RpxyError>` accept infallible error types
/// (e.g. `Full<Bytes>` bodies) without an uninhabited variant in `RpxyError`.
impl From<!> for RpxyError {
  fn from(never: !) -> Self {
    never
  }
}
