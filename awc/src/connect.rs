use std::{
    future::Future,
    net,
    pin::Pin,
    rc::Rc,
    task::{Context, Poll},
};

use actix_codec::Framed;
use actix_http::{
    error::HttpError, h1::ClientCodec, header::TryIntoHeaderPair, Payload, RequestHead,
    RequestHeadType, ResponseHead,
};
use actix_service::Service;
use futures_core::{future::LocalBoxFuture, ready};
use pin_project_lite::pin_project;

use crate::{
    any_body::AnyBody,
    client::{Connect as ClientConnect, ConnectError, Connection, ConnectionIo, SendRequestError},
    ClientResponse,
};

pub type BoxConnectorService = Rc<
    dyn Service<
        ConnectRequest,
        Response = ConnectResponse,
        Error = SendRequestError,
        Future = LocalBoxFuture<'static, Result<ConnectResponse, SendRequestError>>,
    >,
>;

pub type BoxedSocket = Box<dyn ConnectionIo>;

/// Combined HTTP and WebSocket request type received by connection service.
pub enum ConnectRequest {
    /// Standard HTTP request.
    ///
    /// Contains the request head, body type, and optional pre-resolved socket address.
    Client(RequestHeadType, AnyBody, Option<net::SocketAddr>),

    /// Tunnel used by WebSocket connection requests.
    ///
    /// Contains the request head and optional pre-resolved socket address.
    Tunnel(RequestHead, Option<net::SocketAddr>),
}

impl ConnectRequest {
    /// Appends a header and keeps all existing values with the same name.
    ///
    /// For a frozen request, this affects only the current send. If extra headers override the
    /// original values, this appends to the extra headers and keeps the original values hidden.
    ///
    /// Returns an error without changing the request if the header name or value is invalid.
    pub fn append_header(&mut self, header: impl TryIntoHeaderPair) -> Result<(), HttpError> {
        let (name, value) = header.try_into_pair().map_err(Into::into)?;

        let headers = match self {
            Self::Client(RequestHeadType::Owned(head), ..) | Self::Tunnel(head, _) => {
                head.headers_mut()
            }
            Self::Client(RequestHeadType::Rc(head, extra), ..) => {
                let extra = extra.get_or_insert_default();

                // Extra headers replace all values of the same name when the request is sent.
                if !extra.contains_key(&name) {
                    for existing in head.headers.get_all(&name) {
                        extra.append(name.clone(), existing.clone());
                    }
                }

                extra
            }
        };

        headers.append(name, value);

        Ok(())
    }
}

/// Combined HTTP response & WebSocket tunnel type returned from connection service.
pub enum ConnectResponse {
    /// Standard HTTP response.
    Client(ClientResponse),

    /// Tunnel used for WebSocket communication.
    ///
    /// Contains response head and framed HTTP/1.1 codec.
    Tunnel(ResponseHead, Framed<BoxedSocket, ClientCodec>),
}

impl ConnectResponse {
    /// Unwraps type into HTTP response.
    ///
    /// # Panics
    /// Panics if enum variant is not `Client`.
    pub fn into_client_response(self) -> ClientResponse {
        match self {
            ConnectResponse::Client(res) => res,
            _ => {
                panic!("ClientResponse only reachable with ConnectResponse::ClientResponse variant")
            }
        }
    }

    /// Unwraps type into WebSocket tunnel response.
    ///
    /// # Panics
    /// Panics if enum variant is not `Tunnel`.
    pub fn into_tunnel_response(self) -> (ResponseHead, Framed<BoxedSocket, ClientCodec>) {
        match self {
            ConnectResponse::Tunnel(head, framed) => (head, framed),
            _ => {
                panic!("TunnelResponse only reachable with ConnectResponse::TunnelResponse variant")
            }
        }
    }
}

pub struct DefaultConnector<S> {
    connector: S,
}

impl<S> DefaultConnector<S> {
    pub(crate) fn new(connector: S) -> Self {
        Self { connector }
    }
}

impl<S, Io> Service<ConnectRequest> for DefaultConnector<S>
where
    S: Service<ClientConnect, Error = ConnectError, Response = Connection<Io>>,
    Io: ConnectionIo,
{
    type Response = ConnectResponse;
    type Error = SendRequestError;
    type Future = ConnectRequestFuture<S::Future, Io>;

    actix_service::forward_ready!(connector);

    fn call(&self, req: ConnectRequest) -> Self::Future {
        // connect to the host
        let fut = match req {
            ConnectRequest::Client(ref head, .., addr) => self.connector.call(ClientConnect {
                uri: head.as_ref().uri.clone(),
                addr,
            }),
            ConnectRequest::Tunnel(ref head, addr) => self.connector.call(ClientConnect {
                uri: head.uri.clone(),
                addr,
            }),
        };

        ConnectRequestFuture::Connection {
            fut,
            req: Some(req),
        }
    }
}

pin_project! {
    #[project = ConnectRequestProj]
    pub enum ConnectRequestFuture<Fut, Io>
    where
        Io: ConnectionIo
    {
        Connection {
            #[pin]
            fut: Fut,
            req: Option<ConnectRequest>
        },
        Client {
            fut: LocalBoxFuture<'static, Result<(ResponseHead, Payload), SendRequestError>>
        },
        Tunnel {
            fut: LocalBoxFuture<
                'static,
                Result<(ResponseHead, Framed<Connection<Io>, ClientCodec>), SendRequestError>,
            >,
        }
    }
}

impl<Fut, Io> Future for ConnectRequestFuture<Fut, Io>
where
    Fut: Future<Output = Result<Connection<Io>, ConnectError>>,
    Io: ConnectionIo,
{
    type Output = Result<ConnectResponse, SendRequestError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.as_mut().project() {
            ConnectRequestProj::Connection { fut, req } => {
                let connection = ready!(fut.poll(cx))?;
                let req = req.take().unwrap();

                match req {
                    ConnectRequest::Client(head, body, ..) => {
                        // send request
                        let fut = ConnectRequestFuture::Client {
                            fut: connection.send_request(head, body),
                        };

                        self.set(fut);
                    }

                    ConnectRequest::Tunnel(head, ..) => {
                        // send request
                        let fut = ConnectRequestFuture::Tunnel {
                            fut: connection.open_tunnel(RequestHeadType::from(head)),
                        };

                        self.set(fut);
                    }
                }

                self.poll(cx)
            }

            ConnectRequestProj::Client { fut } => {
                let (head, payload) = ready!(fut.as_mut().poll(cx))?;
                Poll::Ready(Ok(ConnectResponse::Client(ClientResponse::new(
                    head, payload,
                ))))
            }

            ConnectRequestProj::Tunnel { fut } => {
                let (head, framed) = ready!(fut.as_mut().poll(cx))?;
                let framed = framed.into_map_io(|io| Box::new(io) as _);
                Poll::Ready(Ok(ConnectResponse::Tunnel(head, framed)))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use actix_http::header::{HeaderMap, HeaderName, HeaderValue};

    use super::*;

    #[test]
    fn append_header_to_owned_and_tunnel_requests() {
        let head = RequestHead::default();
        let client = ConnectRequest::Client(head.clone().into(), AnyBody::none(), None);
        let tunnel = ConnectRequest::Tunnel(head, None);

        for mut req in [client, tunnel] {
            req.append_header(("x-test", "a")).unwrap();
            req.append_header(("x-test", "b")).unwrap();

            let head = match &req {
                ConnectRequest::Client(head, ..) => head.as_ref(),
                ConnectRequest::Tunnel(head, _) => head,
            };

            assert!(head.headers.get_all("x-test").eq(["a", "b"]));
        }
    }

    #[test]
    fn append_header_preserves_frozen_values() {
        let name = HeaderName::from_static("x-test");
        let mut head = RequestHead::default();
        head.headers
            .append(name.clone(), HeaderValue::from_static("a"));
        head.headers
            .append(name.clone(), HeaderValue::from_static("b"));

        let head = Rc::new(head);
        let mut req = ConnectRequest::Client(
            RequestHeadType::Rc(Rc::clone(&head), None),
            AnyBody::none(),
            None,
        );

        req.append_header(("X-Test", "c")).unwrap();
        req.append_header(("x-test", "d")).unwrap();

        let ConnectRequest::Client(sent, ..) = req else {
            unreachable!()
        };

        let extra = sent.extra_headers().unwrap();
        assert!(extra.get_all(&name).eq(["a", "b", "c", "d"]));
        assert!(head.headers.get_all(&name).eq(["a", "b"]));
    }

    #[test]
    fn append_header_respects_frozen_override() {
        let name = HeaderName::from_static("x-test");
        let mut head = RequestHead::default();
        head.headers
            .insert(name.clone(), HeaderValue::from_static("original"));

        let mut extra = HeaderMap::new();
        extra.insert(name.clone(), HeaderValue::from_static("override"));

        let head = RequestHeadType::Rc(Rc::new(head), Some(extra));
        let mut req = ConnectRequest::Client(head, AnyBody::none(), None);
        req.append_header(("x-test", "new")).unwrap();

        let ConnectRequest::Client(head, ..) = req else {
            unreachable!()
        };

        let extra = head.extra_headers().unwrap();
        assert!(extra.get_all(&name).eq(["override", "new"]));
    }

    #[test]
    fn append_header_rejects_invalid_input_without_changing_request() {
        let head = RequestHeadType::Rc(Rc::default(), None);
        let mut req = ConnectRequest::Client(head, AnyBody::none(), None);

        assert!(req.append_header(("bad name", "value")).is_err());
        assert!(req.append_header(("x-test", "bad\nvalue")).is_err());

        let ConnectRequest::Client(head, ..) = req else {
            unreachable!()
        };

        assert!(head.extra_headers().is_none());
    }
}
