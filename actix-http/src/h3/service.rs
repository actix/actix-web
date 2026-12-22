use std::{
    error::Error as StdError,
    future::{poll_fn, Future},
    io,
    marker::PhantomData,
    net,
    pin::pin,
    rc::Rc,
    task::{Context, Poll},
    time::Duration,
};

use ::h3::{
    error::{Code, StreamError},
    server::{RequestResolver, RequestStream},
};
use actix_service::{IntoServiceFactory, Service, ServiceFactory};
use bytes::Bytes;
use futures_core::future::LocalBoxFuture;
use tokio::{
    task::JoinSet,
    time::{sleep, timeout},
};
use tracing::{error, trace, warn};

use super::Payload as H3Payload;
use crate::{
    body::{BoxBody, MessageBody},
    config::ServiceConfig,
    error::DispatchError,
    h2::prepare_response,
    header::{HeaderMap, HeaderName, HeaderValue, CONTENT_LENGTH},
    ConnectCallback, Extensions, Method, OnConnectData, Payload, Request, Response, Version,
};

/// Maximum size of a request's header section, matching the HTTP/1 request head limit.
///
/// Each field counts as the uncompressed length of its name and value plus 32 bytes of overhead.
/// See <https://www.rfc-editor.org/info/rfc9114/#section-4.2.2>.
const MAX_FIELD_SECTION_SIZE: u64 = 131_072;

/// `ServiceFactory` implementation for HTTP/3 transport.
///
/// The resulting service handles one incoming QUIC connection per call. Connections can be accepted
/// from a [`quinn::Endpoint`] that uses the config returned by [`server_config()`].
///
/// [`server_config()`]: super::server_config()
pub struct H3Service<S, B> {
    srv: S,
    cfg: ServiceConfig,
    on_connect_ext: Option<Rc<ConnectCallback<quinn::Connection>>>,
    _phantom: PhantomData<B>,
}

impl<S, B> H3Service<S, B>
where
    S: ServiceFactory<Request, Config = ()>,
    S::Error: Into<Response<BoxBody>> + 'static,
    S::Response: Into<Response<B>> + 'static,
    <S::Service as Service<Request>>::Future: 'static,

    B: MessageBody + 'static,
{
    pub(crate) fn with_config<F: IntoServiceFactory<S, Request>>(
        cfg: ServiceConfig,
        service: F,
        on_connect_ext: Option<Rc<ConnectCallback<quinn::Connection>>>,
    ) -> Self {
        H3Service {
            srv: service.into_factory(),
            cfg,
            on_connect_ext,
            _phantom: PhantomData,
        }
    }
}

impl<S, B> ServiceFactory<quinn::Incoming> for H3Service<S, B>
where
    S: ServiceFactory<Request, Config = ()>,
    S::Future: 'static,
    S::Service: 'static,
    S::Error: Into<Response<BoxBody>> + 'static,
    S::Response: Into<Response<B>> + 'static,
    <S::Service as Service<Request>>::Future: 'static,

    B: MessageBody + 'static,
{
    type Response = ();
    type Error = DispatchError;
    type Config = ();
    type Service = H3ServiceHandler<S::Service, B>;
    type InitError = S::InitError;
    type Future = LocalBoxFuture<'static, Result<Self::Service, Self::InitError>>;

    fn new_service(&self, _: ()) -> Self::Future {
        let service = self.srv.new_service(());
        let cfg = self.cfg.clone();
        let on_connect_ext = self.on_connect_ext.clone();

        Box::pin(async move {
            Ok(H3ServiceHandler {
                service: Rc::new(service.await?),
                cfg,
                on_connect_ext,
                _phantom: PhantomData,
            })
        })
    }
}

/// `Service` implementation for HTTP/3 transport.
pub struct H3ServiceHandler<S, B> {
    service: Rc<S>,
    cfg: ServiceConfig,
    on_connect_ext: Option<Rc<ConnectCallback<quinn::Connection>>>,
    _phantom: PhantomData<B>,
}

impl<S, B> Service<quinn::Incoming> for H3ServiceHandler<S, B>
where
    S: Service<Request> + 'static,
    S::Error: Into<Response<BoxBody>> + 'static,
    S::Future: 'static,
    S::Response: Into<Response<B>> + 'static,

    B: MessageBody + 'static,
{
    type Response = ();
    type Error = DispatchError;
    type Future = LocalBoxFuture<'static, Result<(), DispatchError>>;

    fn poll_ready(&self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.service.poll_ready(cx).map_err(|err| {
            let err = err.into();
            error!("Service readiness error: {:?}", err);
            DispatchError::Service(err)
        })
    }

    fn call(&self, incoming: quinn::Incoming) -> Self::Future {
        Box::pin(serve_connection(
            Rc::clone(&self.service),
            self.cfg.clone(),
            self.on_connect_ext.clone(),
            incoming,
        ))
    }
}

/// Runs an HTTP/3 connection until it is closed by either side.
async fn serve_connection<S, B>(
    service: Rc<S>,
    cfg: ServiceConfig,
    on_connect_ext: Option<Rc<ConnectCallback<quinn::Connection>>>,
    incoming: quinn::Incoming,
) -> Result<(), DispatchError>
where
    S: Service<Request> + 'static,
    S::Error: Into<Response<BoxBody>> + 'static,
    S::Future: 'static,
    S::Response: Into<Response<B>> + 'static,

    B: MessageBody + 'static,
{
    let mut shutdown = cfg.graceful_shutdown();

    let (quic, mut conn) = with_timeout(cfg.request_head_timeout(), async {
        let quic = incoming.await.map_err(io::Error::other)?;

        let conn = ::h3::server::builder()
            .max_field_section_size(MAX_FIELD_SECTION_SIZE)
            .build::<_, Bytes>(h3_quinn::Connection::new(quic.clone()))
            .await
            .map_err(io::Error::other)?;

        Ok::<_, io::Error>((quic, conn))
    })
    .await
    .ok_or(DispatchError::SlowRequestTimeout)??;

    let conn_data = OnConnectData::from_io(&quic, on_connect_ext.as_deref())
        .0
        .map(Rc::new);

    let mut requests = JoinSet::new();
    let mut draining = false;

    let res = loop {
        // Only applies while no requests are in flight. It restarts on every loop iteration, which
        // happens when a request arrives or finishes.
        let idle_timeout = if draining {
            Some(cfg.disconnect_timeout())
        } else {
            cfg.keep_alive().duration()
        };

        tokio::select! {
            accepted = conn.accept() => match accepted {
                Ok(Some(resolver)) => {
                    requests.spawn_local(handle_request(
                        Rc::clone(&service),
                        cfg.clone(),
                        conn_data.clone(),
                        // The address can change during a connection because of QUIC migration.
                        quic.remote_address(),
                        resolver,
                    ));
                }

                Ok(None) => break Ok(()),
                Err(err) if err.is_h3_no_error() => break Ok(()),
                Err(err) => break Err(io::Error::other(err)),
            },

            Some(_) = requests.join_next() => {}

            () = async { shutdown.as_mut().unwrap().await }, if shutdown.is_some() && !draining => {
                draining = true;
            }

            () = sleep(idle_timeout.unwrap_or_default()),
                if idle_timeout.is_some() && requests.is_empty() =>
            {
                if draining {
                    // The client had time to receive the last response and close the connection.
                    break Ok(());
                }

                draining = true;
            }
        }

        // The argument is the number of requests to allow after the last accepted one. It cannot be
        // zero because the ID in the GOAWAY frame would then be that of the last accepted request,
        // which tells the client that it was not processed and can be retried. Repeated calls do
        // nothing because the ID can only decrease.
        // See https://www.rfc-editor.org/info/rfc9114/#section-5.2
        if draining {
            if let Err(err) = conn.shutdown(1).await {
                break Err(io::Error::other(err));
            }
        }
    };

    // Let handlers run to completion when the client disconnects, like they do with HTTP/2.
    requests.detach_all();

    res.map_err(DispatchError::Io)
}

async fn handle_request<S, B>(
    service: Rc<S>,
    cfg: ServiceConfig,
    conn_data: Option<Rc<Extensions>>,
    peer_addr: net::SocketAddr,
    resolver: RequestResolver<h3_quinn::Connection, Bytes>,
) where
    S: Service<Request>,
    S::Error: Into<Response<BoxBody>>,
    S::Response: Into<Response<B>>,

    B: MessageBody,
{
    let (req, stream) =
        match with_timeout(cfg.request_head_timeout(), resolver.resolve_request()).await {
            Some(Ok(req)) => req,
            Some(Err(err)) => return trace!("Error reading request head: {err:?}"),
            None => return trace!("Timed out reading request head"),
        };

    let (tx, rx) = stream.split();
    let tx = ResponseStream {
        stream: tx,
        finished: false,
    };

    let head_req = req.method() == http_1::Method::HEAD;

    let res = match convert_request(req, rx) {
        Ok(mut req) => {
            req.head_mut().peer_addr = Some(peer_addr);
            req.conn_data = conn_data;

            match service.call(req).await {
                Ok(res) => tx.send(res.into(), cfg, head_req).await,
                Err(err) => tx.send(err.into(), cfg, head_req).await,
            }
        }

        Err(err) => {
            trace!("Malformed request: {err}");
            tx.send(Response::bad_request(), cfg, head_req).await
        }
    };

    match res {
        Ok(()) => {}
        Err(SendError::Stream(err)) => trace!("Error sending response: {err:?}"),
        Err(SendError::Header(err)) => warn!("Response head cannot be sent: {err}"),
        Err(SendError::Body(err)) => error!("Response payload stream error: {err:?}"),
    }
}

/// Converts a request head from the `http` v1 types used by the `h3` crate.
fn convert_request(
    req: http_1::Request<()>,
    stream: RequestStream<h3_quinn::RecvStream, Bytes>,
) -> Result<Request, Box<dyn StdError>> {
    let (parts, ()) = req.into_parts();

    let mut headers = HeaderMap::with_capacity(parts.headers.len());
    for (name, value) in &parts.headers {
        headers.append(
            HeaderName::from_bytes(name.as_str().as_bytes())?,
            HeaderValue::from_bytes(value.as_bytes())?,
        );
    }

    let method = Method::from_bytes(parts.method.as_str().as_bytes())?;
    let uri = parts.uri.to_string().parse()?;
    let content_length = content_length(&headers)?;

    let mut req = Request::with_payload(Payload::Stream {
        payload: Box::pin(H3Payload::new(stream, content_length)) as _,
    });

    let head = req.head_mut();
    head.uri = uri;
    head.method = method;
    head.version = Version::HTTP_3;
    head.headers = headers;

    Ok(req)
}

/// Returns the value of the `Content-Length` header, rejecting invalid and conflicting values.
fn content_length(headers: &HeaderMap) -> Result<Option<u64>, &'static str> {
    let mut length = None;

    for value in headers.get_all(CONTENT_LENGTH) {
        let value = value
            .to_str()
            .ok()
            // `u64::from_str` also accepts a leading plus sign
            .filter(|value| value.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|value| value.parse::<u64>().ok())
            .ok_or("invalid Content-Length")?;

        if length.is_some_and(|length| length != value) {
            return Err("conflicting Content-Length values");
        }

        length = Some(value);
    }

    Ok(length)
}

enum SendError {
    Stream(StreamError),
    Header(http_1::Error),
    Body(Box<dyn StdError>),
}

/// Response half of a request stream.
///
/// Dropping a Quinn stream finishes it cleanly, so a response that fails part way through would look
/// complete to the client. This resets the stream instead, unless the whole response was sent.
struct ResponseStream {
    stream: RequestStream<h3_quinn::SendStream<Bytes>, Bytes>,
    finished: bool,
}

impl ResponseStream {
    async fn send<B: MessageBody>(
        mut self,
        res: Response<B>,
        cfg: ServiceConfig,
        head_req: bool,
    ) -> Result<(), SendError> {
        let (res, body) = res.replace_body(());

        let mut size = body.size();
        let head = convert_response(prepare_response(cfg, res.head(), &mut size))
            .map_err(SendError::Header)?;

        self.stream
            .send_response(head)
            .await
            .map_err(SendError::Stream)?;

        if !size.is_eof() && !head_req {
            let mut body = pin!(body);

            while let Some(chunk) = poll_fn(|cx| body.as_mut().poll_next(cx)).await {
                let chunk = chunk.map_err(|err| SendError::Body(err.into()))?;

                if !chunk.is_empty() {
                    self.stream
                        .send_data(chunk)
                        .await
                        .map_err(SendError::Stream)?;
                }
            }
        }

        self.stream.finish().await.map_err(SendError::Stream)?;
        self.finished = true;

        Ok(())
    }
}

impl Drop for ResponseStream {
    fn drop(&mut self) {
        if !self.finished {
            self.stream.stop_stream(Code::H3_INTERNAL_ERROR);
        }
    }
}

/// Converts a response head to the `http` v1 types used by the `h3` crate.
fn convert_response(res: http::Response<()>) -> Result<http_1::Response<()>, http_1::Error> {
    let (parts, ()) = res.into_parts();

    let mut res = http_1::Response::builder().status(parts.status.as_u16());
    for (name, value) in &parts.headers {
        res = res.header(name.as_str(), value.as_bytes());
    }

    res.body(())
}

/// Runs `fut` with a time limit, returning `None` if it is exceeded. Zero disables the limit.
async fn with_timeout<F: Future>(limit: Duration, fut: F) -> Option<F::Output> {
    if limit.is_zero() {
        Some(fut.await)
    } else {
        timeout(limit, fut).await.ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_length_validation() {
        let parse = |values: &[&'static str]| {
            let mut headers = HeaderMap::new();
            for value in values {
                headers.append(CONTENT_LENGTH, HeaderValue::from_static(value));
            }
            content_length(&headers)
        };

        assert_eq!(parse(&[]), Ok(None));
        assert_eq!(parse(&["0"]), Ok(Some(0)));
        assert_eq!(parse(&["42", "42"]), Ok(Some(42)));

        for invalid in [&["1", "2"][..], &["+1"], &["-1"], &["1, 1"], &[""], &["a"]] {
            assert!(parse(invalid).is_err(), "{invalid:?} should be rejected");
        }
    }
}
