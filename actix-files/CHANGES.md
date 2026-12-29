# Changes

## Unreleased

- The `NamedFile` service implementation now preserves builder settings, rejects methods other than `GET` and `HEAD` with `405 Method Not Allowed` and `Allow: GET, HEAD`, and registers normalized exact routes.
- The `Files` service now handles permission errors like missing paths. It calls the default handler or returns an empty `404` without redirecting or showing a directory listing.
- The `Files` service now returns an empty `500` for other unexpected file access errors.
- The `Files` service now calls the default handler for directories when it cannot serve an index or a listing.
- The `NamedFile::open()` constructor and `Files` service now reject FIFOs and other non-regular files before opening them so requests do not block worker threads.
- The `NamedFile::from_file()` and `NamedFile::open()` constructors now reject directories and other non-regular files instead of failing mid-response. The `Files::index_file()` method now treats a directory index path as unavailable instead of serving it or returning an internal server error.
- Default directory listings now keep entry links on the same origin when the request path starts with multiple slashes or a leading backslash.
- Use strict RFC 9110 `Range` parsing via `http-range` 0.1.7, clamping overflowing byte positions and rejecting empty range-sets.
- The `Files::try_compressed()` method now includes `Vary: accept-encoding` on uncompressed fallbacks and returns `406 Not Acceptable` when `Accept-Encoding` rejects `identity` and no acceptable compressed file exists.
- Omit `Content-Type`, `Content-Disposition`, `Content-Encoding`, and `Accept-Ranges` from `304`, `400`, `412`, and `416` responses when serving a `NamedFile`, while retaining validators on `412`/`416` and `ETag` (or `Last-Modified` without `ETag`) on `304`.
- Add `Directory::entries()` method and `DirectoryEntry` struct for custom directory listing renderers.

## 0.7.11

- The `Files::redirect_to_slash_directory()` method now keeps redirects on the same origin even with multiple leading slashes.
- The `Files::path_filter()` method now filters index files served for directory requests.
- The `Files::path_filter()` method now filters default directory listings.
- The `NamedFile` responder now avoids HTTP 500 errors for filenames with control characters. In `Content-Disposition`, `filename` replaces non-ASCII and control characters except horizontal tabs with `_`, and `filename*` preserves the original.
- The `ChunkedReadFile` stream no longer panics when polled after a read error.
- Directory listing links now preserve percent-encoded paths.
- Directory listing titles and headings now show decoded paths.

## 0.7.10

- Panic when `Files::new()` is given an empty serving path to prevent leaking files from the current working directory. [GHSA-xj67-r5px-3mrg](https://github.com/actix/actix-web/security/advisories/GHSA-xj67-r5px-3mrg)

## 0.7.9

- Include `Allow: GET, HEAD` header on the `Files` service default 405 Method Not Allowed.
- Include the original query string in the `Files` service trailing-slash redirects.
- Respond with 404 when the `Files` service receives extremely long paths and paths that try to traverse through a file path like a directory.
- Prevent overflow for impossibly old files when generating an `ETag`.

## 0.7.8

- Always respond with 200 OK when serving zero-length files, ignoring `Range` headers.

## 0.7.7

- Add `HiddenFilesPolicy` enum.
- Add `Files::hidden_files_policy()` method.
- Add `PathBufWrap::{parse_path_with_policy, parse_req_path_with_policy, parse_unprocessed_req_with_policy}()` methods.
- Change default `Files` hidden-file policy to `HiddenFilesPolicy::AllowWellKnown`, allowing only a top-level, hidden `.well-known` directory (RFC 8615).
- Deprecate `Files::use_hidden_files()` in favor of `Files::hidden_files_policy(HiddenFilesPolicy::AllowAll)`.
- Deprecate `PathBufWrap::parse_path()` in favor of `PathBufWrap::parse_path_with_policy()`.

## 0.7.6

- Add `Files::follow_symlinks(bool)` method to disable serving files through symbolic links.
- Return 404 on all platforms when symlinks resolve to hidden files unless set up with `Files::use_hidden_files()`.

## 0.7.5

- Reject malformed byte positions in `Range` headers.

## 0.7.4

- Fix hidden-file protection bypass through Windows short filename aliases. [GHSA-8hcm-m7r7-frwc](https://github.com/actix/actix-web/security/advisories/GHSA-8hcm-m7r7-frwc)

## 0.7.3

- Fix stored XSS vulnerability when `Files::show_files_listing()` is explicitly enabled. [GHSA-5rrw-whjq-pmhh](https://github.com/actix/actix-web/security/advisories/GHSA-5rrw-whjq-pmhh)

## 0.7.2

- Evaluate request preconditions before processing `Range` headers when serving a `NamedFile`.
- Ignore `Range` headers for methods other than GET when serving a `NamedFile`.
- Ignore `If-Unmodified-Since` when `If-Match` is present when serving a `NamedFile`.
- Respond with 412 Precondition Failed for matching `If-None-Match` on methods other than GET and HEAD when serving a `NamedFile`.
- Ignore `If-Modified-Since` on methods other than GET and HEAD when serving a `NamedFile`.
- Accept case-insensitive byte range units and ignore unknown range units when serving a `NamedFile`.

## 0.7.1

- Honor `If-Range` headers when serving a `NamedFile`.
- Use the Windows file index in `NamedFile` ETags to distinguish different files with the same size and modification time.
- Minimum supported Rust version (MSRV) is now 1.89.

## 0.7.0

- Remove the experimental `experimental-io-uring` crate feature and its implementation, including the `NamedFile::open_async()` method.
- Add support for passing multiple root directories to `Files::new`.
- Add `Files::try_compressed()` to support serving pre-compressed static files.
- Fix handling of `Range: bytes=0-`.
- Fix panic in `Files` when `use_hidden_files()` is enabled and request paths contain `.` segments.
- Fix `NamedFile` panic when serving files with pre-UNIX epoch modification times.
- Fix invalid `Content-Encoding: identity` header in `NamedFile` range responses.

## 0.6.10

### Security Notice

We addressed 2 vulnerabilities in this release:

- Do not panic with empty Range header.
- Avoid serving CWD on invalid `Files::new` inputs.

We encourage updating your `actix-files` version as soon as possible.

### Other changes

- Minimum supported Rust version (MSRV) is now 1.88.
- `PathBufWrap` & `UriSegmentError` made public. [#3694]

[#3694]: https://github.com/actix/actix-web/pull/3694

## 0.6.9

- Correct `derive_more` dependency feature requirements.

## 0.6.8

- Add `Files::with_permanent_redirect()` method.
- Change default redirect status code to 307 Temporary Redirect.

## 0.6.7

- Add `{Files, NamedFile}::read_mode_threshold()` methods to allow faster synchronous reads of small files.
- Minimum supported Rust version (MSRV) is now 1.75.

## 0.6.6

- Update `tokio-uring` dependency to `0.4`.
- Minimum supported Rust version (MSRV) is now 1.72.

## 0.6.5

- Fix handling of special characters in filenames.

## 0.6.4

- Fix handling of newlines in filenames.
- Minimum supported Rust version (MSRV) is now 1.68 due to transitive `time` dependency.

## 0.6.3

- XHTML files now use `Content-Disposition: inline` instead of `attachment`. [#2903]
- Minimum supported Rust version (MSRV) is now 1.59 due to transitive `time` dependency.
- Update `tokio-uring` dependency to `0.4`.

[#2903]: https://github.com/actix/actix-web/pull/2903

## 0.6.2

- Allow partial range responses for video content to start streaming sooner. [#2817]
- Minimum supported Rust version (MSRV) is now 1.57 due to transitive `time` dependency.

[#2817]: https://github.com/actix/actix-web/pull/2817

## 0.6.1

- Add `NamedFile::{modified, metadata, content_type, content_disposition, encoding}()` getters. [#2021]
- Update `tokio-uring` dependency to `0.3`.
- Audio files now use `Content-Disposition: inline` instead of `attachment`. [#2645]
- Minimum supported Rust version (MSRV) is now 1.56 due to transitive `hashbrown` dependency.

[#2021]: https://github.com/actix/actix-web/pull/2021
[#2645]: https://github.com/actix/actix-web/pull/2645

## 0.6.0

- No significant changes since `0.6.0-beta.16`.

## 0.6.0-beta.16

- No significant changes since `0.6.0-beta.15`.

## 0.6.0-beta.15

- No significant changes since `0.6.0-beta.14`.

## 0.6.0-beta.14

- The `prefer_utf8` option introduced in `0.4.0` is now true by default. [#2583]

[#2583]: https://github.com/actix/actix-web/pull/2583

## 0.6.0-beta.13

- The `Files` service now rejects requests with URL paths that include `%2F` (decoded: `/`). [#2398]
- The `Files` service now correctly decodes `%25` in the URL path to `%` for the file path. [#2398]
- Minimum supported Rust version (MSRV) is now 1.54.

[#2398]: https://github.com/actix/actix-web/pull/2398

## 0.6.0-beta.12

- No significant changes since `0.6.0-beta.11`.

## 0.6.0-beta.11

- No significant changes since `0.6.0-beta.10`.

## 0.6.0-beta.10

- No significant changes since `0.6.0-beta.9`.

## 0.6.0-beta.9

- Add crate feature `experimental-io-uring`, enabling async file I/O to be utilized. This feature is only available on Linux OSes with recent kernel versions. This feature is semver-exempt. [#2408]
- Add `NamedFile::open_async`. [#2408]
- Fix 304 Not Modified responses to omit the Content-Length header, as per the spec. [#2453]
- The `Responder` impl for `NamedFile` now has a boxed future associated type. [#2408]
- The `Service` impl for `NamedFileService` now has a boxed future associated type. [#2408]
- Add `impl Clone` for `FilesService`. [#2408]

[#2408]: https://github.com/actix/actix-web/pull/2408
[#2453]: https://github.com/actix/actix-web/pull/2453

## 0.6.0-beta.8

- Minimum supported Rust version (MSRV) is now 1.52.

## 0.6.0-beta.7

- Minimum supported Rust version (MSRV) is now 1.51.

## 0.6.0-beta.6

- Added `Files::path_filter()`. [#2274]
- `Files::show_files_listing()` can now be used with `Files::index_file()` to show files listing as a fallback when the index file is not found. [#2228]

[#2274]: https://github.com/actix/actix-web/pull/2274
[#2228]: https://github.com/actix/actix-web/pull/2228

## 0.6.0-beta.5

- `NamedFile` now implements `ServiceFactory` and `HttpServiceFactory` making it much more useful in routing. For example, it can be used directly as a default service. [#2135]
- For symbolic links, `Content-Disposition` header no longer shows the filename of the original file. [#2156]
- `Files::redirect_to_slash_directory()` now works as expected when used with `Files::show_files_listing()`. [#2225]
- `application/{javascript, json, wasm}` mime type now have `inline` disposition by default. [#2257]

[#2135]: https://github.com/actix/actix-web/pull/2135
[#2156]: https://github.com/actix/actix-web/pull/2156
[#2225]: https://github.com/actix/actix-web/pull/2225
[#2257]: https://github.com/actix/actix-web/pull/2257

## 0.6.0-beta.4

- Add support for `.guard` in `Files` to selectively filter `Files` services. [#2046]

[#2046]: https://github.com/actix/actix-web/pull/2046

## 0.6.0-beta.3

- No notable changes.

## 0.6.0-beta.2

- Fix If-Modified-Since and If-Unmodified-Since to not compare using sub-second timestamps. [#1887]
- Replace `v_htmlescape` with `askama_escape`. [#1953]

[#1887]: https://github.com/actix/actix-web/pull/1887
[#1953]: https://github.com/actix/actix-web/pull/1953

## 0.6.0-beta.1

- `HttpRange::parse` now has its own error type.
- Update `bytes` to `1.0`. [#1813]

[#1813]: https://github.com/actix/actix-web/pull/1813

## 0.5.0

- Optionally support hidden files/directories. [#1811]

[#1811]: https://github.com/actix/actix-web/pull/1811

## 0.4.1

- Clarify order of parameters in `Files::new` and improve docs.

## 0.4.0

- Add `Files::prefer_utf8` option that adds UTF-8 charset on certain response types. [#1714]

[#1714]: https://github.com/actix/actix-web/pull/1714

## 0.3.0

- No significant changes from 0.3.0-beta.1.

## 0.3.0-beta.1

- Update `v_htmlescape` to 0.10
- Update `actix-web` and `actix-http` dependencies to beta.1

## 0.3.0-alpha.1

- Update `actix-web` and `actix-http` dependencies to alpha
- Fix some typos in the docs
- Bump minimum supported Rust version to 1.40
- Support sending Content-Length when Content-Range is specified [#1384]

[#1384]: https://github.com/actix/actix-web/pull/1384

## 0.2.1

- Use the same format for file URLs regardless of platforms

## 0.2.0

- Fix BodyEncoding trait import #1220

## 0.2.0-alpha.1

- Migrate to `std::future`

## 0.1.7

- Add an additional `filename*` param in the `Content-Disposition` header of `actix_files::NamedFile` to be more compatible. (#1151)

## 0.1.6

- Add option to redirect to a slash-ended path `Files` #1132

## 0.1.5

- Bump up `mime_guess` crate version to 2.0.1
- Bump up `percent-encoding` crate version to 2.1
- Allow user defined request guards for `Files` #1113

## 0.1.4

- Allow to disable `Content-Disposition` header #686

## 0.1.3

- Do not set `Content-Length` header, let actix-http set it #930

## 0.1.2

- Content-Length is 0 for NamedFile HEAD request #914
- Fix ring dependency from actix-web default features for #741

## 0.1.1

- Static files are incorrectly served as both chunked and with length #812

## 0.1.0

- NamedFile last-modified check always fails due to nano-seconds in file modified date #820

## 0.1.0-beta.4

- Update actix-web to beta.4

## 0.1.0-beta.1

- Update actix-web to beta.1

## 0.1.0-alpha.6

- Update actix-web to alpha6

## 0.1.0-alpha.4

- Update actix-web to alpha4

## 0.1.0-alpha.2

- Add default handler support

## 0.1.0-alpha.1

- Initial impl
