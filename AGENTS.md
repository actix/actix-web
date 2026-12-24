# Agents

Whenever a public API or visible behavior change is made, add an entry to CHANGELOG.md file(s) in its conventional style. Internal tweaks and refactors do not require a changelog entry.

## Rustdoc

- Paragraphs should fill the 100 char line limit before wrapping.
- When referencing methods with intra-doc links, the parentheses should be displayed.
- Base URL for all IETF RFC links is: https://www.rfc-editor.org/info/...

## Testing

- Use `#[test_case]` with descriptive case names instead of repeated test functions or loops that only run the same assertions with different inputs. Keep loops when iterations share state or depend on execution order.
