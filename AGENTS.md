# Agents

## Code Style

- Prefer turbofish (`::<T>()`) over binding type declarations.
- Prefer async `.timeout(dur)` extension method.
- Capitalize panic messages (including in `.expect()` calls).
- Capitalize error strings (in `Display` impls) and do not append inner/source error.

## Rustdoc

- Paragraphs should fill the 100 character line limit before wrapping.
- When referencing methods with intra-doc links, the parentheses should be displayed.
- Base URL for all IETF RFC links is: https://www.rfc-editor.org/info/...

## Changelogs

For public API or user-visible behavior changes, add a bullet under `## Unreleased` in each affected crate's `CHANGES.md`. Omit internal changes and refactors that have no user-visible effect.

- Omit subsection headings and issue or pull request references.
- Place related entries near each other in a flat list
- Place highest-impact changes first.
- For API changes, start with an imperative verb such as `Add`, `Deprecate`, `Rename`, `Implement`, or `Remove`. Name the replacement when applicable.
  - Immediately follow code spans with "function", "method", or "constructor", as appropriate. For other API items, usually follow the name with the item kind, such as "struct", "enum", or "trait".
  - Examples:
    - Add `ContentDisposition::inline()` constructor.
    - Deprecate `ClientBuilder::no_default_headers()` method.
    - Implement `Clone` for `DefaultHeaders` middleware.
- For behavior changes and bug fixes, lead with the affected API item and describe the result in the present tense.
  - Prefer "now" to highlight what changed.
  - Use "no longer" when a behavior stops.
  - Avoid "Fix X so that Y".
  - Examples:
    - The `Header()` guard now matches any value of a repeated header.
    - The `BoxBody` struct no longer panics when a streaming body returns more than one error.
- For changed defaults and limits, give only the new value.
  - State compatibility requirements directly.
  - Examples:
    - The default incoming WebSocket frame payload limit in the `ws::Codec` struct is now 1 MiB.
    - The minimum supported Rust version (MSRV) is now 1.89. (Also, keep MSRV entries at the end of the section.)
- Keep entries concise.
- Include conditions, exceptions, and status codes that matter when upgrading.
