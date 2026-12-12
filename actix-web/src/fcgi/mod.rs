//! FastCGI protocol and service implementation.

mod codec;
mod service;

pub(crate) use self::service::FcgiService;
