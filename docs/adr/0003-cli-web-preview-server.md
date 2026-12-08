# Serve the CLI web preview from a zero-dependency local HTTP server

The `rwikitext serve` subcommand exposes interactive document conversion and visual preview in a local web UI (`--bind`, `--port`). It runs directly inside the CLI binary using `std::net::TcpListener` with an embedded HTML/JS page instead of adding an HTTP framework or async runtime to `Cargo.toml`.

## Separation of conversion and lazy preview

The server splits conversion (`POST /api/convert`) from preview rendering (`POST /api/preview`). Measuring conversion time in microseconds covers only `convert_with_options`, without mixing in secondary rendering cost. The web UI requests preview HTML lazily only when the user opens or edits inside the Preview tab, and renders the fragment inside a sandboxed `<iframe>` (`sandbox=""`) so converted markup cannot execute scripts or alter host styles.

## Conversion-contract boundary

For non-HTML targets, `POST /api/preview` renders `wikitext` and `namumark` through `rwikitext` to HTML in best-effort mode, and renders `gfm` through `comrak` with unsafe HTML disabled. This preview path exists solely for visual inspection in the CLI web UI and does not add direct GFM ↔ HTML to the library conversion contract defined in [ADR 0001](0001-parsoid-and-document-fidelity.md).

## Consequences

- The library crate and C ABI (`src/lib.rs`, `src/ffi.rs`) remain unaffected by web server code or extra dependencies.
- The server targets local interactive use (one OS thread per connection, bounded header/body sizes, and socket timeouts) rather than internet-facing production hosting.

## Request-scoped template overlay

`POST /api/convert` and `POST /api/preview` accept an optional `templates` array of `{ "title": String, "body": String }` entries. For each request the server validates the entries and builds a `TemplateOverlay` that implements `WikiData`. `template_text` returns a request entry first and otherwise delegates to the `--wiki-data` provider; `page_exists` and `file_info` delegate only to `--wiki-data`. The overlay exists for a single request, so the server keeps no template state across requests.

`canonical_template_title` produces both `Template:` keys and main-namespace keys: a leading `:` (`:Main_Page`) stores `Main_Page`, which the converter uses for `{{:Page}}`. Validation therefore accepts a title when either the title itself or `:title` canonicalizes to it. A canonical title may not end with `:`.

`POST /api/templates/resolve` is the stateless normalization authority used by the web UI. It accepts `{ "names": [String] }` and returns a canonical title or a per-name error for each input. The browser stores entries only in `localStorage` under `rwikitext.templates.v1`; the server re-validates every submitted title before conversion. A request entry takes precedence over a `--wiki-data` template with the same canonical title.

Limits are 128 entries per request, 255 bytes per canonical title, 256 KiB per template body, and 2 MiB of total template body bytes.

When any wiki data provider is present, an unmatched `{{...}}` renders as a red link instead of being omitted with a `ConversionLoss` diagnostic. This matches existing `--wiki-data` behavior, but it is a deliberate change for requests that supply templates without `--wiki-data`. A request template also changes strict-mode behavior for unmatched transclusions from conversion-loss/HTTP 400 to red-link/HTTP 200.

Supplying request templates also activates wiki-data lookups, so without `--wiki-data` internal `[[...]]` links render as red links. `#ifexist` stays false unless `--wiki-data` supplies `pages` data; saving a template alone does not change it. The underlying `WikiData::page_exists` `Ok(None)` semantics remain follow-up work in #109 and are not part of this ADR.

This is interim over the v1 `WikiData::template_text` model. The ADR 0004 / #103 template recovery migration remains future work, and the library crate, C ABI, and stateless server design are unchanged.
