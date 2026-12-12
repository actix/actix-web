//! HTTP cookie types and processing.

use std::sync::LazyLock;

/// A cookie to send in a response.
pub use biscotti::ResponseCookie as Cookie;
pub use biscotti::*;

pub(crate) static PROCESSOR: LazyLock<Processor> =
    LazyLock::new(|| ProcessorConfig::default().into());

pub(crate) static RAW_PROCESSOR: LazyLock<Processor> = LazyLock::new(|| {
    let mut config = ProcessorConfig::default();
    config.percent_encode = false;
    config.into()
});

pub(crate) fn encode(cookie: Cookie<'_>) -> String {
    PROCESSOR.process_outgoing(cookie).to_string()
}
