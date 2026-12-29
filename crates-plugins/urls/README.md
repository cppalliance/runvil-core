# runvil-plugin-urls

[![CI](https://github.com/cppalliance/runvil-plugin-urls/actions/workflows/ci.yml/badge.svg)](https://github.com/cppalliance/runvil-plugin-urls/actions/workflows/ci.yml)
[![License: BSL-1.0](https://img.shields.io/badge/license-BSL--1.0-blue.svg)](LICENSE)

The `urls` Plugin for [runvil](https://github.com/cppalliance/runvil), built as a dynamic library that a Host loads from its Plugin directory. It speaks the C contract in [runvil-plugin-api](https://github.com/cppalliance/runvil-plugin-api) through `runvil-plugin-sdk`, and depends on nothing else from runvil.

The Plugin inserts one Pack, `runvil/urls`, which installs a native Lua prelude providing the `urls` global table. A prompt declares it with `uses: [urls]`.

## Lua API

Wrong argument types raise a Lua error. Invalid URL syntax or policy failure in `parse`, `validate`, `is_public_web`, `normalize`, `canonical`, `dedup`, and `resolve` returns a Lua error value (`nil, err` or `false, err`) so scripts can inspect untrusted URLs without `pcall`. `extract` ignores malformed URLs embedded in prose and leaves them verbatim in the rewritten string.

| Function | Returns | Description |
|---|---|---|
| `urls.parse(input)` | `table` or `nil, err` | Parses an RFC 3986 URI or relative reference into a plain Lua data table using Boost.URL's 1:1 `segments` + `path_absolute` and `params` mapping |
| `urls.serialize(tbl)` | `string` | Serializes a plain URL table back into a valid RFC 3986 URI or relative reference with uppercase percent-encoding and automatic path shielding |
| `urls.validate(input)` | `true` or `false, err` | Validates an RFC 3986 URI or relative reference |
| `urls.is_public_web(input)` | `true` or `false, err` | Checks that `input` is an absolute `http` or `https` URL (at most 2048 characters, default or `80`/`443` port, and a multi-label public DNS host) and rejects userinfo, IP literals, and reserved or internal domains |
| `urls.normalize(input)` | `string` or `nil, err` | Applies RFC 3986 section 6.2.2 syntax-based normalization (preserving explicit ports) |
| `urls.canonical(input)` | `string` or `nil, err` | Canonicalizes an RFC 3986 URI or relative reference (syntax normalization, `#fragment` and `http`:80/`https`:443 default-port removal, `/` root path on `http`/`https`, and tracking query parameter stripping) |
| `urls.dedup(list [, opts])` | `string[]` or `nil, err` | Deduplicates a sequence of URL strings in first-seen order (`opts`: boolean `canonicalize`, or `{ canonicalize = true, drop_invalid = false, public_only = false }`) |
| `urls.resolve(base, ref)` | `string` or `nil, err` | Resolves an RFC 3986 relative reference against an absolute base URI (RFC 3986 section 5.2) |
| `urls.extract(text [, opts])` | `string[], string` | Extracts, validates, canonicalizes, deduplicates, and optionally rewrites `http://` and `https://` URLs in prose and Markdown (`opts`: `{ canonicalize = true, dedup = true, public_only = false, placeholder = "", strip_markdown_links = false }`; supports `{n}` and `{host}` in `placeholder`; rejects `strip_markdown_links = true` with a non-empty `placeholder`) |

### Table Shape

- `scheme` (`string`, optional): lowercased ASCII scheme.
- `username` (`string`, optional): percent-decoded userinfo before the first `:`.
- `password` (`string`, optional): percent-decoded userinfo after the first `:`.
- `host` (`string`, optional): percent-decoded reg-name, IPv4, or bracketed IPv6/IPvFuture literal (e.g. `"[::1]"`).
- `host_is_reg_name` (optional boolean) keeps a leading escaped bracket in a registered name distinct from the start of an IP literal.
- `port` (`integer`, optional): `0..=65535`.
- `path_absolute` (`boolean`): `true` when the encoded path starts with `/`.
- `segments` (list of `string`): percent-decoded path segments after stripping any leading `./` or `/./` syntax shield.
- `params` (list of `{ key = string, value = string? }`, optional): percent-decoded query parameters (`+` and space handled symmetrically); omitted when `?` is absent, and `{ { key = "" } }` for bare `?`.
- `fragment` (`string`, optional): percent-decoded fragment.

## Building

```text
cargo build -p plugin-urls --release
```

This writes `plugin_urls.dll` (Windows), `libplugin_urls.so` (Linux), or `libplugin_urls.dylib` (macOS) to `target/release`. That one file goes in the Host's Plugin directory. The Plugin and the Host must speak the same contract version. See the `runvil-plugin-sdk` pin in `Cargo.toml`.

A Host can also link the crate in with `default-features = false` (turning the `dll` feature off so `runvil_plugin` is not exported) and pass `runvil_plugin_sdk::entry::<plugin_urls::Urls>` to the Harness.

## Working on this repository

| Task | Command |
|---|---|
| Format | `cargo fmt --all --check` |
| Lint (`CARGO_BUILD_WARNINGS=deny`) | `cargo clippy --locked --workspace --all-targets --all-features` |
| Tests | `cargo test --locked --workspace --all-features` |
| Docs (`RUSTDOCFLAGS="-D warnings"`) | `cargo doc --locked --workspace --no-deps --all-features --document-private-items` |
| Release library | `cargo build --locked -p plugin-urls --release` |

## Platform notes

- Windows: `.cargo/config.toml` links with the static CRT (`+crt-static`) and `rust-lld`, so the library Plugin has no external MSVC runtime DLL dependency.
- Keep Cargo's default `panic = "unwind"` so panics stay inside the Plugin instead of aborting the Host process.

## License

Boost Software License 1.0; see `LICENSE`.
