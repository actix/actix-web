use actix_web::{http::StatusCode, ResponseError};
use derive_more::{Display, Error};

/// Errors which can occur when serving static files.
#[derive(Debug, PartialEq, Eq, Display)]
pub enum FilesError {
    /// Cannot render directory.
    #[display("Unable to render directory without index file")]
    IsDirectory,
}

impl ResponseError for FilesError {
    /// Returns `404 Not Found`.
    fn status_code(&self) -> StatusCode {
        StatusCode::NOT_FOUND
    }
}

/// Error which can occur with parsing/validating a request-uri path
#[derive(Debug, PartialEq, Eq, Display, Error)]
#[non_exhaustive]
pub enum UriSegmentError {
    /// Segment started with the wrapped invalid character.
    #[display("Segment started with invalid character: ('{_0}')")]
    BadStart(#[error(not(source))] char),

    /// Segment contained the wrapped invalid character.
    #[display("Segment contained invalid character ('{_0}')")]
    BadChar(#[error(not(source))] char),

    /// Segment ended with the wrapped invalid character.
    #[display("Segment ended with invalid character: ('{_0}')")]
    BadEnd(#[error(not(source))] char),

    /// Path is not a valid UTF-8 string after percent-decoding.
    #[display("Path is not a valid UTF-8 string after percent-decoding")]
    NotValidUtf8,
}

impl ResponseError for UriSegmentError {
    /// Returns `400 Bad Request`.
    fn status_code(&self) -> StatusCode {
        StatusCode::BAD_REQUEST
    }
}
