# `actix-files`

<!-- prettier-ignore-start -->

[![crates.io](https://img.shields.io/crates/v/actix-files?label=latest)](https://crates.io/crates/actix-files)
[![Documentation](https://docs.rs/actix-files/badge.svg?version=0.7.11)](https://docs.rs/actix-files/0.7.11)
![Version](https://img.shields.io/badge/rustc-1.89+-ab6000.svg)
![License](https://img.shields.io/crates/l/actix-files.svg)
<br />
[![dependency status](https://deps.rs/crate/actix-files/0.7.11/status.svg)](https://deps.rs/crate/actix-files/0.7.11)
[![Download](https://img.shields.io/crates/d/actix-files.svg)](https://crates.io/crates/actix-files)
[![Chat on Discord](https://img.shields.io/discord/771444961383153695?label=chat&logo=discord)](https://discord.gg/NWpN5mmg3x)

<!-- prettier-ignore-end -->

<!-- cargo-rdme start -->

Static file serving for Actix Web.

Provides a service for serving static files from disk.

Path resolution, metadata checks, file opens, and directory listings run synchronously on the
worker thread, while response body sizes at or above [`Files::read_mode_threshold()`] use the
Tokio blocking thread-pool.

## Examples

```rust
use actix_web::App;
use actix_files::Files;

let app = App::new()
    .service(Files::new("/static", ".").prefer_utf8(true));
```

<!-- cargo-rdme end -->

## Sponsors

<a href="https://www.blacksmith.sh/">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/actix/actix-web/main/.github/sponsors/blacksmith-logo-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="https://raw.githubusercontent.com/actix/actix-web/main/.github/sponsors/blacksmith-logo-light.svg" />
    <img alt="CI powered by Blacksmith" src="https://raw.githubusercontent.com/actix/actix-web/main/.github/sponsors/blacksmith-logo-light.svg" width="280" />
  </picture>
</a>
<a href="https://codspeed.io/?utm_source=oss-sponsorship&utm_medium=actix">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/actix/actix-web/main/.github/sponsors/codspeed-logo-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="https://raw.githubusercontent.com/actix/actix-web/main/.github/sponsors/codspeed-logo-light.svg" />
    <img alt="CodSpeed logo" src="https://raw.githubusercontent.com/actix/actix-web/main/.github/sponsors/codspeed-logo-light.svg" width="280" />
  </picture>
</a>
