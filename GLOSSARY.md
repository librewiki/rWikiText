# Wiki document conversion

rWikiText's document-conversion domain includes MediaWiki wikitext, NamuMark, GitHub Flavored Markdown (GFM), and HTML.

## Language

**MediaWiki wikitext**

The wiki markup language interpreted by MediaWiki. In this project, the unqualified term "wikitext" refers to MediaWiki wikitext.

**NamuMark (나무마크)**

The wiki markup language used by NamuWiki, distinct from MediaWiki wikitext.

**Document meaning**

The rendered content and structure of a document, together with its page metadata.

**Page metadata**

Information that affects a wiki page beyond its rendered body, such as category membership, the redirect target, or the display title.

**Wiki context**

The current page and site settings that determine how wikitext is interpreted, including the page title, site language, and reference time.

**Transclusion**

Inclusion of content from another wiki page, often a template evaluated with arguments supplied at the point of inclusion.

**Canonical template title**

The normalized page title the converter uses to look up a transcluded template. A leading `:` addresses the main namespace and is removed (`:Main_Page` → `Main_Page`); only an otherwise-unqualified title falls under `Template:`. A recognized English namespace is kept with canonical casing. Whitespace and underscores are normalized, the first character is uppercased, any `#fragment` is dropped, and the result may not end with `:`.

**Browser template**

A template entered in the CLI web preview UI, stored only in the browser's `localStorage`, and sent with individual conversion and preview requests. It overrides a `--wiki-data` template with the same **Canonical template title**. Supplying any browser template activates wiki-data lookups, so without `--wiki-data` internal `[[...]]` links render as red links; `#ifexist` stays false unless `--wiki-data` supplies `pages` data.

**Conversion loss**

A part of the document meaning that the converted document cannot carry in its output format.

**Raw output**

The converted markup text returned directly for a requested target format, before any HTML rendering for visual inspection.

**Conversion preview**

An on-demand HTML rendering of **Raw output** used for visual inspection in the CLI web interface, separate from the primary document conversion.
