# Agents

Whenever a public API or visible behavior change is made, add an entry to CHANGELOG.md file(s) in its conventional style. Internal tweaks and refactors do not require a changelog entry.

## Code Style

- Prefer turbofish (`::<T>()`) over binding type declarations.
- Prefer async `.timeout(dur)` extension method.
- Capitalize panic messages (including in `.expect()` calls).
- Capitalize error strings (in `Display` impls) and do not append inner/source error.

## Rustdoc

- Paragraphs should fill the 100 character line limit before wrapping.
- When referencing methods with intra-doc links, the parentheses should be displayed.
- Base URL for all IETF RFC links is: https://www.rfc-editor.org/info/...
