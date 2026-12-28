//! Deserializes a field from plain text.

use std::{borrow::Cow, str, sync::Arc};

use actix_web::{http::StatusCode, web, Error, HttpRequest, ResponseError};
use derive_more::{Deref, DerefMut, Display, Error};
use encoding_rs::{Encoding, UTF_8};
use futures_core::future::LocalBoxFuture;
use serde::de::DeserializeOwned;

use super::FieldErrorHandler;
use crate::{
    form::{bytes::Bytes, FieldReader, Limits},
    Field, MultipartError,
};

/// Deserialize from plain text.
///
/// Uses the charset in the field's `Content-Type` header, or UTF-8 if the charset is absent.
///
/// Internally this uses [`serde_plain`] for deserialization, which supports primitive types
/// including strings, numbers, and simple enums.
#[derive(Debug, Deref, DerefMut)]
pub struct Text<T: DeserializeOwned>(pub T);

impl<T: DeserializeOwned> Text<T> {
    /// Unwraps into inner value.
    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<'t, T> FieldReader<'t> for Text<T>
where
    T: DeserializeOwned + 'static,
{
    type Future = LocalBoxFuture<'t, Result<Self, MultipartError>>;

    fn read_field(req: &'t HttpRequest, field: Field, limits: &'t mut Limits) -> Self::Future {
        Box::pin(async move {
            let config = TextConfig::from_req(req);

            if config.validate_content_type {
                let valid = if let Some(mime) = field.content_type() {
                    mime.subtype() == mime::PLAIN || mime.suffix() == Some(mime::PLAIN)
                } else {
                    // https://www.rfc-editor.org/info/rfc7578/#section-4.4
                    // content type defaults to text/plain, so None should be considered valid
                    true
                };

                if !valid {
                    return Err(MultipartError::Field {
                        name: field.form_field_name,
                        source: config.map_error(req, TextError::ContentType),
                    });
                }
            }

            let form_field_name = field.form_field_name.clone();

            let bytes = Bytes::read_field(req, field, limits).await?;

            let text = decode(&bytes).map_err(|err| MultipartError::Field {
                name: form_field_name.clone(),
                source: config.map_error(req, err),
            })?;

            Ok(Text(serde_plain::from_str(&text).map_err(|err| {
                MultipartError::Field {
                    name: form_field_name,
                    source: config.map_error(req, TextError::Deserialize(err)),
                }
            })?))
        })
    }
}

fn decode(bytes: &Bytes) -> Result<Cow<'_, str>, TextError> {
    let encoding = match bytes
        .content_type
        .as_ref()
        .and_then(|mime| mime.get_param(mime::CHARSET))
    {
        Some(charset) => Encoding::for_label_no_replacement(charset.as_str().as_bytes())
            .ok_or(TextError::UnsupportedCharset)?,
        None => UTF_8,
    };

    if encoding == UTF_8 {
        str::from_utf8(&bytes.data)
            .map(Cow::Borrowed)
            .map_err(TextError::Utf8Error)
    } else {
        encoding
            .decode_without_bom_handling_and_without_replacement(&bytes.data)
            .ok_or(TextError::Decode)
    }
}

#[derive(Debug, Display, Error)]
#[non_exhaustive]
pub enum TextError {
    /// UTF-8 decoding error.
    #[display("UTF-8 decoding error: {}", _0)]
    Utf8Error(str::Utf8Error),

    /// The field declares an unsupported charset.
    #[display("Unsupported field charset")]
    UnsupportedCharset,

    /// The field contains invalid data for the declared non-UTF-8 charset.
    #[display("Cannot decode field using the declared charset")]
    Decode,

    /// Deserialize error.
    #[display("Plain text deserialize error: {}", _0)]
    Deserialize(serde_plain::Error),

    /// Content type error.
    #[display("Field Content-Type is not text/plain")]
    ContentType,
}

impl ResponseError for TextError {
    fn status_code(&self) -> StatusCode {
        match self {
            Self::ContentType | Self::UnsupportedCharset => StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Self::Deserialize(_) | Self::Utf8Error(_) | Self::Decode => StatusCode::BAD_REQUEST,
        }
    }
}

/// Configuration for the [`Text`] field reader.
#[derive(Clone)]
pub struct TextConfig {
    err_handler: FieldErrorHandler<TextError>,
    validate_content_type: bool,
}

impl TextConfig {
    /// Sets custom error handler.
    pub fn error_handler<F>(mut self, f: F) -> Self
    where
        F: Fn(TextError, &HttpRequest) -> Error + Send + Sync + 'static,
    {
        self.err_handler = Some(Arc::new(f));
        self
    }

    /// Extracts payload config from app data. Check both `T` and `Data<T>`, in that order, and fall
    /// back to the default payload config.
    fn from_req(req: &HttpRequest) -> &Self {
        req.app_data::<Self>()
            .or_else(|| req.app_data::<web::Data<Self>>().map(|d| d.as_ref()))
            .unwrap_or(&DEFAULT_CONFIG)
    }

    fn map_error(&self, req: &HttpRequest, err: TextError) -> Error {
        if let Some(ref err_handler) = self.err_handler {
            (err_handler)(err, req)
        } else {
            err.into()
        }
    }

    /// Sets whether or not the field must have a valid `Content-Type` header to be parsed.
    ///
    /// Note that an empty `Content-Type` is also accepted, as the multipart specification defines
    /// `text/plain` as the default for text fields.
    pub fn validate_content_type(mut self, validate_content_type: bool) -> Self {
        self.validate_content_type = validate_content_type;
        self
    }
}

const DEFAULT_CONFIG: TextConfig = TextConfig {
    err_handler: None,
    validate_content_type: true,
};

impl Default for TextConfig {
    fn default() -> Self {
        DEFAULT_CONFIG
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use actix_multipart_rfc7578::client::multipart;
    use actix_web::{
        http::StatusCode, test::TestRequest, web, App, FromRequest, HttpResponse, Responder,
    };

    use crate::form::{
        tests::send_form,
        text::{Text, TextConfig, TextError},
        MultipartForm,
    };

    #[derive(MultipartForm)]
    struct TextForm {
        number: Text<i32>,
    }

    async fn test_text_route(form: MultipartForm<TextForm>) -> impl Responder {
        assert_eq!(*form.number, 1025);
        HttpResponse::Ok().finish()
    }

    #[tokio::test(flavor = "local")]
    async fn test_content_type_validation() {
        let srv = actix_test::start(|| {
            App::new()
                .route("/", web::post().to(test_text_route))
                .app_data(TextConfig::default().validate_content_type(true))
        });

        // Deny because wrong content type
        let bytes = Cursor::new("1025");
        let mut form = multipart::Form::default();
        form.add_reader_file_with_mime("number", bytes, "", mime::APPLICATION_OCTET_STREAM);
        let response = send_form(&srv, form, "/").await;
        assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

        // Allow because correct content type
        let bytes = Cursor::new("1025");
        let mut form = multipart::Form::default();
        form.add_reader_file_with_mime("number", bytes, "", mime::TEXT_PLAIN);
        let response = send_form(&srv, form, "/").await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    async fn extract_text(
        content_type: mime::Mime,
        data: &'static [u8],
    ) -> actix_web::Result<String> {
        #[derive(MultipartForm)]
        struct Form {
            value: Text<String>,
        }

        let (body, headers) = crate::test::create_form_data_payload_and_headers(
            "value",
            None,
            Some(content_type),
            web::Bytes::from_static(data),
        );
        let (req, mut payload) = headers
            .into_iter()
            .fold(TestRequest::post(), |req, header| req.insert_header(header))
            .set_payload(body)
            .to_http_parts();

        let form = MultipartForm::<Form>::from_request(&req, &mut payload).await?;
        Ok(form.into_inner().value.into_inner())
    }

    #[tokio::test(flavor = "local")]
    async fn text_uses_part_charset() {
        let latin1 = "text/plain; charset=iso-8859-1"
            .parse::<mime::Mime>()
            .unwrap();
        let utf8 = b"caf\xc3\xa9";

        assert_eq!(
            extract_text(mime::TEXT_PLAIN_UTF_8, utf8).await.unwrap(),
            "café"
        );
        assert_eq!(extract_text(mime::TEXT_PLAIN, utf8).await.unwrap(), "café");
        assert_eq!(extract_text(latin1.clone(), utf8).await.unwrap(), "cafÃ©");
        assert_eq!(extract_text(latin1, b"caf\xe9").await.unwrap(), "café");
    }

    #[tokio::test(flavor = "local")]
    async fn text_rejects_unsupported_charset_and_invalid_data() {
        let unknown = "text/plain; charset=unknown".parse().unwrap();
        let err = extract_text(unknown, b"abc").await.unwrap_err();
        assert_eq!(
            err.as_response_error().status_code(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );

        let utf16 = "text/plain; charset=utf-16le".parse().unwrap();
        let err = extract_text(utf16, b"a").await.unwrap_err();
        assert_eq!(
            err.as_response_error().status_code(),
            StatusCode::BAD_REQUEST
        );

        let err = extract_text(mime::TEXT_PLAIN, b"\xe9").await.unwrap_err();
        assert_eq!(
            err.as_response_error().status_code(),
            StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn test_text_error_display() {
        assert_eq!(
            TextError::ContentType.to_string(),
            "Field Content-Type is not text/plain"
        );
    }
}
