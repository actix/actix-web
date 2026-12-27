# Changes

## Unreleased

## 0.8.3

- The `MultipartForm` derive macro now checks field size limits against the target's `usize` range without panicking on 32-bit build hosts.

## 0.8.2

- Add the struct attribute `#[multipart(max_parts = 10)]` to limit the number of parts in a form.
- Minimum supported Rust version (MSRV) is now 1.89.

## 0.8.1

- Update `syn` dependency to `0.3`.
- Update `darling` dependency to `0.24`.

## 0.8.0

- Minimum supported Rust version (MSRV) is now 1.88.
- Update `darling` dependency to `0.23`.

## 0.7.0

- Minimum supported Rust version (MSRV) is now 1.72.

## 0.6.1

- Update `syn` dependency to `2`.
- Minimum supported Rust version (MSRV) is now 1.68 due to transitive `time` dependency.

## 0.6.0

- Add `MultipartForm` derive macro.
