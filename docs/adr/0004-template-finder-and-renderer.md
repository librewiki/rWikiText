---
status: accepted
---

# Replace static `wiki_data` template lists with `TemplateFinder`, `TemplateFinderTask`, and `TemplateRenderer`

rWikiText previously relied on a caller-supplied `wiki_data` template list (via `WikiData::template_text` and CLI `--wiki-data` JSON `templates`) to fetch raw wikitext and expand templates inside the converter, while excluding NamuMark `[include(...)]` from callbacks altogether. We remove the static `wiki_data` template list model and instead require the parser/renderer to unconditionally request templates whenever it encounters MediaWiki `{{...}}` or NamuMark `[include(...)]`, using an internal `TemplateFinder` and `TemplateRenderer` pipeline backed by a caller-supplied `TemplateFinderTask` callback.

## Sequence overview

```mermaid
sequenceDiagram
    participant Renderer as Renderer (rWikiText)
    participant TemplateFinder as TemplateFinder (rWikiText)
    participant TemplateFinderTask as TemplateFinderTask (Caller-supplied)
    participant TemplateRenderer as TemplateRenderer (rWikiText)

    Renderer->>+TemplateFinder: "namespace:template_name", json_data
    TemplateFinder->>+TemplateFinderTask: "namespace", "template_name"
    TemplateFinderTask-->>-TemplateFinder: template source
    TemplateFinder->>+TemplateRenderer: "namespace:template_name", template source, json_data
    TemplateRenderer-->>-TemplateFinder: rendered_html
    TemplateFinder-->>-Renderer: rendered_html, "namespace:template_name"
```

## Decision

1. **Unconditional transclusion lookup**: Whenever the parser encounters MediaWiki `{{...}}` (excluding built-in parser functions and magic words) or NamuMark `[include(...)]`, it unconditionally triggers template resolution through `TemplateFinder`.
2. **Remove `wiki_data` template lists**: The static `wiki_data` template list / `WikiData::template_text` lookup model is removed.
3. **Component responsibilities (provisional names)**:
   - **`Renderer` (rWikiText)**: Normalizes the requested template identifier under MediaWiki title and namespace rules for both MediaWiki `{{...}}` and NamuMark `[include(...)]` (`{{템플릿}}` → `Template:템플릿` when unqualified; `{{:문서}}` → main namespace `0` with omitted namespace prefix; canonical namespace casing, spaces replaced with `_`, and first-character capitalization), and calls `TemplateFinder` with `"namespace:template_name"` and `json_data` (the template arguments/parameters as JSON).
   - **`TemplateFinder` (rWikiText)**: Splits the qualified identifier into `("namespace", "template_name")` and invokes the caller-supplied `TemplateFinderTask` to obtain the `template source`. It then passes `"namespace:template_name"`, `template source`, and `json_data` to `TemplateRenderer`, and returns `rendered_html` together with `"namespace:template_name"` to `Renderer`.
   - **`TemplateFinderTask` (Caller-supplied)**: The callback registered by the external caller/developer. It accepts `("namespace", "template_name")` and returns the corresponding `template source` (or reports missing / lookup error).
   - **`TemplateRenderer` (rWikiText)**: Renders `template source` with `json_data` into `rendered_html`, embedding transclusion boundary metadata for `"namespace:template_name"` and per-parameter `data-rwikitext-key` / `data-rwikitext-value` metadata tags.
4. **Embedded HTML metadata for reverse conversion (`data-rwikitext-key`, `data-rwikitext-value`)**:
   - Template parameter names and values are stored separately as `data-rwikitext-key` and `data-rwikitext-value` metadata tags associated with the transclusion's rendered HTML boundary and `"namespace:template_name"`.
   - When converting HTML to another markup format (MediaWiki wikitext, NamuMark, GFM, etc.), the converter reads the transclusion target and `data-rwikitext-key` / `data-rwikitext-value` tags to replace the rendered HTML range with the recovered template invocation signature.
5. **Unified named-parameter model**:
   - Named parameters are supported identically in MediaWiki wikitext and NamuMark.
   - Positional parameters are represented with 1-based sequential integer keys (`"1"`, `"2"`, `"3"`, …). For example, `{{T|a|b|c}}` is equivalent to `{"1": "a", "2": "b", "3": "c"}`.
   - All template parameters are therefore implicitly treated as named parameters across `json_data`, HTML metadata tags, and reverse conversion.
6. **MediaWiki wikitext as the compatibility baseline for NamuMark**:
   - For template resolution, namespace handling, and reverse conversion, NamuMark adopts MediaWiki wikitext title/namespace rules (`{{템플릿}}` resolves to `Template:템플릿`; `{{:문서}}` resolves to main namespace `0`).
   - Wherever NamuMark's implementation or contract conflicts with MediaWiki wikitext, MediaWiki wikitext is the compatibility baseline and the NamuMark definition is updated to match.
7. **Nested templates, recursion, and depth limit**:
   - Both forward expansion and reverse conversion handle nested templates up to the point where recursion (a cycle in the active transclusion stack) occurs or the nesting stack depth exceeds the configured limit (**default: `3`**).
8. **Fallback and error handling**: If no `TemplateFinderTask` is registered or it reports that the template is missing, conversion does not abort; it retains fallback output and records a located `ConversionLoss` diagnostic (which strict mode rejects). If `TemplateFinderTask` reports a lookup error, conversion aborts so the caller can decide whether to retry.

## Deferred items (Future work)

The following edge cases are intentionally deferred from this decision and will be addressed in follow-up work:

- **Delimiter collisions**: Escaping and validation rules when recovered parameter values contain target-syntax delimiters (e.g., `|`, `}}` in MediaWiki wikitext or `,`, `)` in NamuMark).
- **Parser function coexistence**: How built-in parser functions (currently excluded from `TemplateFinder`) coexist with `data-rwikitext-key` / `data-rwikitext-value` metadata during HTML → Wikitext reverse conversion.

## Reusing the existing renderer in `TemplateRenderer`

`TemplateRenderer` reuses rWikiText's existing markup-to-HTML conversion core (`src/pipeline.rs`, `src/render.rs`, `src/html_policy.rs`) and HTML transclusion-annotation pattern (`src/transclusion.rs`) rather than introducing a separate rendering engine. Because the existing renderer targets standalone full-document conversion, `TemplateRenderer` wraps it with five template-specific responsibilities:

1. **Parameter substitution and inclusion-tag preprocessing**: Apply MediaWiki `<onlyinclude>` / `<noinclude>` / `<includeonly>` filtering and `{{{...}}}` substitution, or NamuMark `@param@` / `@param=default@` substitution from `json_data`, before invoking the core parser/renderer.
2. **Template source format selection**: Determine whether `template source` is parsed as MediaWiki wikitext or NamuMark (e.g., matching the enclosing document format or explicit format metadata).
3. **Inline vs. block fragment rendering**: Support rendering inline template invocations without wrapping single-paragraph output in an outer `<p>...</p>`.
4. **Shared expansion limits across nested transclusions**: Propagate `ExpansionLimits` (`max_depth` defaulting to `3`, `max_expansions`, `max_output_bytes`) and active-stack recursion detection across nested `TemplateRenderer` → `TemplateFinder` re-entry (and matching depth/cycle guards during reverse conversion) to prevent unbounded recursion.
5. **Parent-document state coordination**: Define how heading-ID deduplication and template-emitted `PageMetadata` (such as categories) are isolated from or merged into the enclosing document.

## Consequences

- **Supersedes parts of [ADR 0002](0002-versioned-c-abi-and-wiki-data-callbacks.md)**: Replaces the `WikiData::template_text` / static `wiki_data` template-list model and supersedes the rule that NamuMark input invokes no wiki-data callbacks for `[include(...)]`.
- **Updates [ADR 0001](0001-parsoid-and-document-fidelity.md) template round-tripping**: Template recovery from HTML relies on the embedded `"namespace:template_name"` and `data-rwikitext-key` / `data-rwikitext-value` metadata tags produced by rWikiText's `TemplateRenderer`.
- **Aligns NamuMark with MediaWiki wikitext**: Where NamuMark's template or conversion behavior conflicts with MediaWiki wikitext, MediaWiki wikitext is the compatibility baseline.
- **Clear boundary between library and caller**: `Renderer`, `TemplateFinder`, and `TemplateRenderer` all live inside rWikiText. Callers only implement `TemplateFinderTask("namespace", "template_name") -> template source` without handling template arguments or HTML metadata.
- **ABI and bindings**: Replacing `template_text(title)` with `TemplateFinderTask(namespace, template_name)` is an incompatible change to ABI v1 and must be versioned accordingly when implemented.
- **Implementation status**: This ADR records the accepted target architecture. The shipped `v1.0.x` codebase still implements the previous `WikiData::template_text` / `--wiki-data` model and excludes NamuMark `[include(...)]` until the migration is implemented.
