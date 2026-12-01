use crate::LocalWiki;
use rwikitext::{
    convert_with_options, ConversionMode, ConversionOptions, ConversionRequest, Diagnostic,
    DiagnosticKind, FileInfo, Format, LookupError, WikiContext, WikiData,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{self, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const INDEX_HTML: &str = include_str!("serve_ui.html");
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const SOCKET_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_TEMPLATES: usize = 128;
const MAX_TEMPLATE_BODY_BYTES: usize = 256 * 1024;
const MAX_TEMPLATE_TOTAL_BYTES: usize = 2 * 1024 * 1024;
const MAX_TEMPLATE_TITLE_BYTES: usize = 255;

pub struct ServeConfig {
    pub bind: String,
    pub port: u16,
    pub mode: ConversionMode,
    pub page_title: String,
    pub site_language: String,
    pub reference_time: String,
    pub wiki_data: Option<LocalWiki>,
}

#[derive(Deserialize)]
struct TemplateInput {
    title: String,
    body: String,
}

#[derive(Deserialize)]
struct ConvertApiRequest {
    source: String,
    target: String,
    input: String,
    strict: Option<bool>,
    #[serde(default)]
    templates: Option<Vec<TemplateInput>>,
}

#[derive(Serialize)]
struct DiagnosticJson {
    kind: &'static str,
    start: usize,
    end: usize,
    message: String,
    display: String,
}

#[derive(Serialize)]
struct MetadataJson {
    categories: Vec<String>,
    redirect_target: Option<String>,
    display_title: Option<String>,
}

#[derive(Serialize)]
struct ConvertApiResponse {
    content: String,
    elapsed_us: u128,
    diagnostics: Vec<DiagnosticJson>,
    metadata: MetadataJson,
}

#[derive(Serialize)]
struct ErrorApiResponse {
    error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    elapsed_us: Option<u128>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    diagnostics: Vec<DiagnosticJson>,
}

#[derive(Deserialize)]
struct PreviewApiRequest {
    format: String,
    content: String,
    #[serde(default)]
    templates: Option<Vec<TemplateInput>>,
}

#[derive(Serialize)]
struct PreviewApiResponse {
    html: String,
    elapsed_us: u128,
}

#[derive(Deserialize)]
struct ResolveApiRequest {
    names: Vec<String>,
}

#[derive(Serialize)]
struct ResolvedTemplateName {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Serialize)]
struct ResolveApiResponse {
    resolved: Vec<ResolvedTemplateName>,
}

struct HttpRequest {
    method: String,
    path: String,
    body: Vec<u8>,
}

struct HttpResponse {
    status: u16,
    reason: &'static str,
    content_type: &'static str,
    body: Vec<u8>,
}

impl HttpResponse {
    fn html(body: &'static str) -> Self {
        Self {
            status: 200,
            reason: "OK",
            content_type: "text/html; charset=utf-8",
            body: body.as_bytes().to_vec(),
        }
    }

    fn json<T: Serialize>(status: u16, reason: &'static str, value: &T) -> Self {
        let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
        Self {
            status,
            reason,
            content_type: "application/json; charset=utf-8",
            body,
        }
    }

    fn text(status: u16, reason: &'static str, message: &str) -> Self {
        Self {
            status,
            reason,
            content_type: "text/plain; charset=utf-8",
            body: message.as_bytes().to_vec(),
        }
    }
}

pub fn run(config: ServeConfig) -> Result<(), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind((config.bind.as_str(), config.port))?;
    let local_addr = listener.local_addr()?;
    let url = if local_addr.is_ipv6() {
        format!("http://[{}]:{}", local_addr.ip(), local_addr.port())
    } else {
        format!("http://{}:{}", local_addr.ip(), local_addr.port())
    };
    println!("Listening on {url}");
    io::stdout().flush()?;

    let config = Arc::new(config);
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let config = Arc::clone(&config);
                thread::spawn(move || {
                    let _ = handle_connection(stream, &config);
                });
            }
            Err(error) => {
                eprintln!("rwikitext serve: accept error: {error}");
            }
        }
    }
    Ok(())
}

fn handle_connection(mut stream: TcpStream, config: &ServeConfig) -> io::Result<()> {
    let _ = stream.set_read_timeout(Some(SOCKET_TIMEOUT));
    let _ = stream.set_write_timeout(Some(SOCKET_TIMEOUT));

    let response = match read_request(&mut stream) {
        Ok(Some(request)) => route_request(request, config),
        Ok(None) => return Ok(()),
        Err(response) => response,
    };

    write_response(&mut stream, &response)
}

fn read_request(stream: &mut TcpStream) -> Result<Option<HttpRequest>, HttpResponse> {
    let mut reader = BufReader::new(stream.try_clone().map_err(|_| {
        HttpResponse::text(500, "Internal Server Error", "failed to clone stream")
    })?);

    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_header_end(&buffer) {
            break pos;
        }
        if buffer.len() > MAX_HEADER_BYTES {
            return Err(HttpResponse::text(
                431,
                "Request Header Fields Too Large",
                "request headers too large",
            ));
        }
        let n = reader
            .read(&mut chunk)
            .map_err(|_| HttpResponse::text(400, "Bad Request", "failed to read request"))?;
        if n == 0 {
            if buffer.is_empty() {
                return Ok(None);
            }
            return Err(HttpResponse::text(
                400,
                "Bad Request",
                "incomplete HTTP request",
            ));
        }
        buffer.extend_from_slice(&chunk[..n]);
    };

    let header_bytes = &buffer[..header_end];
    let header_str = std::str::from_utf8(header_bytes)
        .map_err(|_| HttpResponse::text(400, "Bad Request", "invalid UTF-8 in headers"))?;
    let mut lines = header_str.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| HttpResponse::text(400, "Bad Request", "missing request line"))?;
    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| HttpResponse::text(400, "Bad Request", "missing HTTP method"))?
        .to_string();
    let raw_target = parts
        .next()
        .ok_or_else(|| HttpResponse::text(400, "Bad Request", "missing request target"))?;
    let path = raw_target
        .split('?')
        .next()
        .unwrap_or(raw_target)
        .to_string();

    let mut content_length: usize = 0;
    let mut expect_continue = false;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim();
            let value = value.trim();
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.parse::<usize>().map_err(|_| {
                    HttpResponse::text(400, "Bad Request", "invalid Content-Length")
                })?;
            } else if name.eq_ignore_ascii_case("expect")
                && value.eq_ignore_ascii_case("100-continue")
            {
                expect_continue = true;
            }
        }
    }

    if content_length > MAX_BODY_BYTES {
        return Err(HttpResponse::text(
            413,
            "Payload Too Large",
            "request body exceeds 16 MiB limit",
        ));
    }

    if expect_continue {
        let _ = stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
        let _ = stream.flush();
    }

    let body_start = header_end + 4;
    let mut body = Vec::with_capacity(content_length);
    if buffer.len() > body_start {
        let available = &buffer[body_start..];
        let take = available.len().min(content_length);
        body.extend_from_slice(&available[..take]);
    }
    while body.len() < content_length {
        let remaining = content_length - body.len();
        let to_read = remaining.min(chunk.len());
        let n = reader
            .read(&mut chunk[..to_read])
            .map_err(|_| HttpResponse::text(400, "Bad Request", "failed to read request body"))?;
        if n == 0 {
            return Err(HttpResponse::text(
                400,
                "Bad Request",
                "unexpected EOF while reading body",
            ));
        }
        body.extend_from_slice(&chunk[..n]);
    }

    Ok(Some(HttpRequest { method, path, body }))
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|window| window == b"\r\n\r\n")
}

fn route_request(request: HttpRequest, config: &ServeConfig) -> HttpResponse {
    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/") | ("GET", "/index.html") => HttpResponse::html(INDEX_HTML),
        ("POST", "/api/convert") => handle_convert(&request.body, config),
        ("POST", "/api/preview") => handle_preview(&request.body, config),
        ("POST", "/api/templates/resolve") => handle_resolve(&request.body),
        (_, "/" | "/index.html" | "/api/convert" | "/api/preview" | "/api/templates/resolve") => {
            HttpResponse::text(405, "Method Not Allowed", "method not allowed")
        }
        _ => HttpResponse::text(404, "Not Found", "not found"),
    }
}

// Keep in sync with src/expansion.rs::canonical_template_target and
// src/inline.rs::normalize_title.
fn canonical_template_title(name: &str) -> Option<String> {
    fn uppercase_first(value: &str) -> String {
        let mut chars = value.chars();
        chars.next().map_or_else(String::new, |first| {
            first.to_uppercase().chain(chars).collect()
        })
    }

    fn namespace(prefix: &str) -> Option<&'static str> {
        Some(
            match prefix.replace(' ', "_").to_ascii_lowercase().as_str() {
                "media" => "Media",
                "special" => "Special",
                "talk" => "Talk",
                "user" => "User",
                "user_talk" => "User_talk",
                "project" => "Project",
                "project_talk" => "Project_talk",
                "mediawiki" => "MediaWiki",
                "mediawiki_talk" => "MediaWiki_talk",
                "template" => "Template",
                "template_talk" => "Template_talk",
                "help" => "Help",
                "help_talk" => "Help_talk",
                "file" | "image" => "File",
                "file_talk" | "image_talk" => "File_talk",
                "category" => "Category",
                "category_talk" => "Category_talk",
                _ => return None,
            },
        )
    }

    // Mirrors `strip_comments` for closed comments. `<nowiki>` handling is
    // deliberately not reproduced here.
    fn strip_comments(input: &str) -> String {
        let mut output = String::with_capacity(input.len());
        let mut rest = input;
        while let Some(start) = rest.find("<!--") {
            output.push_str(&rest[..start]);
            match rest[start..].find("-->") {
                Some(end) => rest = &rest[start + end + 3..],
                None => rest = "",
            }
        }
        output.push_str(rest);
        output
    }

    fn normalize_page(title: &str) -> String {
        let title = title
            .replace('_', " ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join("_");
        if let Some((prefix, name)) = title.split_once(':') {
            if let Some(namespace) = namespace(prefix) {
                return format!(
                    "{namespace}:{}",
                    uppercase_first(name.trim_start_matches('_'))
                );
            }
        }
        uppercase_first(&title)
    }

    let name = strip_comments(name);
    let name = html_escape::decode_html_entities(&name);
    let name = name.trim();
    if name.is_empty()
        || name
            .chars()
            .any(|c| c.is_control() || "[]{}<>|".contains(c))
    {
        return None;
    }
    let qualified = if let Some(name) = name.strip_prefix(':') {
        if name.trim().is_empty() {
            return None;
        }
        name.trim().to_owned()
    } else {
        let recognized = name
            .split_once(':')
            .is_some_and(|(prefix, _)| namespace(prefix).is_some());
        if recognized {
            name.to_owned()
        } else {
            format!("Template:{name}")
        }
    };
    if qualified.ends_with(':') {
        return None;
    }
    let page = qualified.split('#').next().unwrap_or("");
    if page.is_empty() || page.ends_with(':') {
        return None;
    }
    let result = normalize_page(page);
    if result.is_empty() || result.ends_with(':') || result.len() > MAX_TEMPLATE_TITLE_BYTES {
        return None;
    }
    Some(result)
}

fn is_canonical_template_key(title: &str) -> bool {
    canonical_template_title(title) == Some(title.to_owned())
        || canonical_template_title(&format!(":{title}")) == Some(title.to_owned())
}

fn validate_templates(templates: &[TemplateInput]) -> Result<HashMap<String, String>, String> {
    if templates.len() > MAX_TEMPLATES {
        return Err(format!(
            "too many templates: {} entries (maximum {MAX_TEMPLATES})",
            templates.len()
        ));
    }
    let mut entries = HashMap::with_capacity(templates.len());
    let mut total_bytes = 0usize;
    for (index, template) in templates.iter().enumerate() {
        if template.title.len() > MAX_TEMPLATE_TITLE_BYTES {
            return Err(format!(
                "templates[{index}]: canonical title is {} bytes (maximum {MAX_TEMPLATE_TITLE_BYTES})",
                template.title.len()
            ));
        }
        if !is_canonical_template_key(&template.title) {
            return Err(format!(
                "templates[{index}]: title {:?} is not canonical; resolve it with POST /api/templates/resolve",
                template.title
            ));
        }
        if template.body.len() > MAX_TEMPLATE_BODY_BYTES {
            return Err(format!(
                "templates[{index}]: body is {} bytes (maximum {MAX_TEMPLATE_BODY_BYTES})",
                template.body.len()
            ));
        }
        total_bytes += template.body.len();
        if total_bytes > MAX_TEMPLATE_TOTAL_BYTES {
            return Err(format!(
                "templates[{index}]: total template body size exceeds {MAX_TEMPLATE_TOTAL_BYTES} bytes"
            ));
        }
        if entries
            .insert(template.title.clone(), template.body.clone())
            .is_some()
        {
            return Err(format!(
                "templates[{index}]: duplicate template title {:?}",
                template.title
            ));
        }
    }
    Ok(entries)
}

struct TemplateOverlay<'a> {
    entries: HashMap<String, String>,
    fallback: Option<&'a LocalWiki>,
}

impl WikiData for TemplateOverlay<'_> {
    fn template_text(&self, title: &str) -> Result<Option<String>, LookupError> {
        if let Some(body) = self.entries.get(title) {
            return Ok(Some(body.clone()));
        }
        match self.fallback {
            Some(fallback) => fallback.template_text(title),
            None => Ok(None),
        }
    }

    fn page_exists(&self, title: &str) -> Result<Option<bool>, LookupError> {
        match self.fallback {
            Some(fallback) => fallback.page_exists(title),
            None => Ok(None),
        }
    }

    fn file_info(&self, title: &str) -> Result<Option<FileInfo>, LookupError> {
        match self.fallback {
            Some(fallback) => fallback.file_info(title),
            None => Ok(None),
        }
    }
}

/// Builds the per-request wiki data provider.
///
/// Returns `None` only when the request has no templates and `--wiki-data` was
/// not supplied, preserving the no-provider behavior (unmatched `{{...}}` is
/// omitted with a `ConversionLoss` diagnostic). With any provider present,
/// unmatched `{{...}}` renders as a red link, the same behavior as
/// `--wiki-data` mode today.
fn build_overlay<'a>(
    templates: Option<&[TemplateInput]>,
    fallback: Option<&'a LocalWiki>,
) -> Result<Option<TemplateOverlay<'a>>, String> {
    let templates = templates.unwrap_or(&[]);
    if templates.is_empty() && fallback.is_none() {
        return Ok(None);
    }
    let entries = validate_templates(templates)?;
    Ok(Some(TemplateOverlay { entries, fallback }))
}

fn handle_resolve(body: &[u8]) -> HttpResponse {
    let payload: ResolveApiRequest = match serde_json::from_slice(body) {
        Ok(payload) => payload,
        Err(error) => {
            return HttpResponse::json(
                400,
                "Bad Request",
                &ErrorApiResponse {
                    error: format!("invalid JSON request: {error}"),
                    elapsed_us: None,
                    diagnostics: Vec::new(),
                },
            );
        }
    };
    if payload.names.len() > MAX_TEMPLATES {
        return HttpResponse::json(
            400,
            "Bad Request",
            &ErrorApiResponse {
                error: format!(
                    "too many template names: {} (maximum {MAX_TEMPLATES})",
                    payload.names.len()
                ),
                elapsed_us: None,
                diagnostics: Vec::new(),
            },
        );
    }
    let resolved = payload
        .names
        .into_iter()
        .map(|name| match canonical_template_title(&name) {
            Some(title) => ResolvedTemplateName {
                name,
                title: Some(title),
                error: None,
            },
            None => ResolvedTemplateName {
                name,
                title: None,
                error: Some("invalid template name".to_owned()),
            },
        })
        .collect();
    HttpResponse::json(200, "OK", &ResolveApiResponse { resolved })
}

fn handle_convert(body: &[u8], config: &ServeConfig) -> HttpResponse {
    let payload: ConvertApiRequest = match serde_json::from_slice(body) {
        Ok(payload) => payload,
        Err(error) => {
            return HttpResponse::json(
                400,
                "Bad Request",
                &ErrorApiResponse {
                    error: format!("invalid JSON request: {error}"),
                    elapsed_us: None,
                    diagnostics: Vec::new(),
                },
            );
        }
    };

    let overlay = match build_overlay(payload.templates.as_deref(), config.wiki_data.as_ref()) {
        Ok(overlay) => overlay,
        Err(error) => {
            return HttpResponse::json(
                400,
                "Bad Request",
                &ErrorApiResponse {
                    error,
                    elapsed_us: None,
                    diagnostics: Vec::new(),
                },
            );
        }
    };

    let source: Format = match payload.source.parse() {
        Ok(format) => format,
        Err(error) => {
            return HttpResponse::json(
                400,
                "Bad Request",
                &ErrorApiResponse {
                    error: error.to_string(),
                    elapsed_us: None,
                    diagnostics: Vec::new(),
                },
            );
        }
    };
    let target: Format = match payload.target.parse() {
        Ok(format) => format,
        Err(error) => {
            return HttpResponse::json(
                400,
                "Bad Request",
                &ErrorApiResponse {
                    error: error.to_string(),
                    elapsed_us: None,
                    diagnostics: Vec::new(),
                },
            );
        }
    };

    let context = WikiContext {
        page_title: &config.page_title,
        site_language: &config.site_language,
        reference_time: &config.reference_time,
    };
    let mode = match payload.strict {
        Some(true) => ConversionMode::Strict,
        Some(false) => ConversionMode::BestEffort,
        None => config.mode,
    };
    let options = ConversionOptions {
        mode,
        wiki_data: overlay.as_ref().map(|data| data as &dyn WikiData),
        ..ConversionOptions::default()
    };

    let started = Instant::now();
    let result = convert_with_options(
        ConversionRequest {
            source,
            target,
            input: &payload.input,
            context: &context,
        },
        options,
    );
    let elapsed_us = started.elapsed().as_micros();

    match result {
        Ok(result) => HttpResponse::json(
            200,
            "OK",
            &ConvertApiResponse {
                content: result.content,
                elapsed_us,
                diagnostics: result
                    .diagnostics
                    .iter()
                    .map(diagnostic_to_json)
                    .collect(),
                metadata: MetadataJson {
                    categories: result.metadata.categories,
                    redirect_target: result.metadata.redirect_target,
                    display_title: result.metadata.display_title,
                },
            },
        ),
        Err(error) => HttpResponse::json(
            400,
            "Bad Request",
            &ErrorApiResponse {
                error: error.to_string(),
                elapsed_us: Some(elapsed_us),
                diagnostics: error
                    .diagnostics()
                    .iter()
                    .map(diagnostic_to_json)
                    .collect(),
            },
        ),
    }
}

fn handle_preview(body: &[u8], config: &ServeConfig) -> HttpResponse {
    let payload: PreviewApiRequest = match serde_json::from_slice(body) {
        Ok(payload) => payload,
        Err(error) => {
            return HttpResponse::json(
                400,
                "Bad Request",
                &ErrorApiResponse {
                    error: format!("invalid JSON request: {error}"),
                    elapsed_us: None,
                    diagnostics: Vec::new(),
                },
            );
        }
    };

    let overlay = match build_overlay(payload.templates.as_deref(), config.wiki_data.as_ref()) {
        Ok(overlay) => overlay,
        Err(error) => {
            return HttpResponse::json(
                400,
                "Bad Request",
                &ErrorApiResponse {
                    error,
                    elapsed_us: None,
                    diagnostics: Vec::new(),
                },
            );
        }
    };

    let format: Format = match payload.format.parse() {
        Ok(format) => format,
        Err(error) => {
            return HttpResponse::json(
                400,
                "Bad Request",
                &ErrorApiResponse {
                    error: error.to_string(),
                    elapsed_us: None,
                    diagnostics: Vec::new(),
                },
            );
        }
    };

    let context = WikiContext {
        page_title: &config.page_title,
        site_language: &config.site_language,
        reference_time: &config.reference_time,
    };
    let options = ConversionOptions {
        mode: ConversionMode::BestEffort,
        wiki_data: overlay.as_ref().map(|data| data as &dyn WikiData),
        ..ConversionOptions::default()
    };

    let started = Instant::now();
    let html_result = match format {
        Format::Html => Ok(payload.content),
        Format::Wikitext | Format::NamuMark => convert_with_options(
            ConversionRequest {
                source: format,
                target: Format::Html,
                input: &payload.content,
                context: &context,
            },
            options,
        )
        .map(|res| res.content)
        .map_err(|error| error.to_string()),
        Format::Gfm => render_gfm_preview(&payload.content),
    };
    let elapsed_us = started.elapsed().as_micros();

    match html_result {
        Ok(html) => HttpResponse::json(200, "OK", &PreviewApiResponse { html, elapsed_us }),
        Err(error) => HttpResponse::json(
            400,
            "Bad Request",
            &ErrorApiResponse {
                error,
                elapsed_us: Some(elapsed_us),
                diagnostics: Vec::new(),
            },
        ),
    }
}

fn render_gfm_preview(markdown: &str) -> Result<String, String> {
    let mut options = comrak::Options::default();
    options.extension.autolink = true;
    options.extension.table = true;
    options.extension.strikethrough = true;
    options.extension.tasklist = true;
    options.render.unsafe_ = false;
    let arena = comrak::Arena::new();
    let root = comrak::parse_document(&arena, markdown, &options);
    let mut output = Vec::new();
    comrak::format_html(root, &options, &mut output)
        .map_err(|error| format!("failed to render GFM preview: {error}"))?;
    String::from_utf8(output).map_err(|error| format!("invalid UTF-8 in GFM preview: {error}"))
}

fn diagnostic_to_json(diagnostic: &Diagnostic) -> DiagnosticJson {
    let kind = match diagnostic.kind {
        DiagnosticKind::ConversionLoss => "conversion_loss",
        DiagnosticKind::HtmlRemoval => "html_removal",
        DiagnosticKind::WikiLookup => "wiki_lookup",
        DiagnosticKind::ExpansionLimit => "expansion_limit",
    };
    DiagnosticJson {
        kind,
        start: diagnostic.span.start,
        end: diagnostic.span.end,
        message: diagnostic.message.clone(),
        display: diagnostic.to_string(),
    }
}

fn write_response(stream: &mut TcpStream, response: &HttpResponse) -> io::Result<()> {
    let header = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nX-Content-Type-Options: nosniff\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        response.status,
        response.reason,
        response.content_type,
        response.body.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(&response.body)?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_wiki() -> LocalWiki {
        LocalWiki::load(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/wiki-data.json"
        ))
        .expect("load wiki fixture")
    }

    fn template(title: &str, body: &str) -> TemplateInput {
        TemplateInput {
            title: title.to_owned(),
            body: body.to_owned(),
        }
    }

    fn title_vectors() -> serde_json::Value {
        serde_json::from_str(include_str!(
            "../tests/fixtures/template-title-vectors.json"
        ))
        .expect("parse template title vectors")
    }

    #[test]
    fn canonical_template_title_matches_shared_vectors() {
        let fixture = title_vectors();
        for vector in fixture["target"].as_array().expect("target vectors") {
            let input = vector["input"].as_str().expect("target input");
            let expected = vector["title"]
                .as_str()
                .expect("target title")
                .split('#')
                .next()
                .unwrap_or("");
            assert_eq!(
                canonical_template_title(input).as_deref(),
                Some(expected),
                "input {input:?}"
            );
        }
        for vector in fixture["lookup"].as_array().expect("lookup vectors") {
            let input = vector["input"].as_str().expect("lookup input");
            assert_eq!(
                canonical_template_title(input).as_deref(),
                Some(vector["title"].as_str().expect("lookup title")),
                "input {input:?}"
            );
        }
    }

    #[test]
    fn canonical_template_title_rejects_invalid_shared_vectors() {
        let fixture = title_vectors();
        for input in fixture["invalid"].as_array().expect("invalid vectors") {
            let input = input.as_str().expect("invalid input");
            assert_eq!(canonical_template_title(input), None, "input {input:?}");
        }
    }

    #[test]
    fn canonical_template_title_rejects_empty_page_parts() {
        for name in ["Template:_", "Main_Page:", ":"] {
            assert_eq!(canonical_template_title(name), None, "name {name:?}");
        }
    }

    #[test]
    fn canonical_template_title_normalizes_expected_vectors() {
        for (name, expected) in [
            ("안내", "Template:안내"),
            ("Template:안내", "Template:안내"),
            ("template:안내", "Template:안내"),
            ("틀:안내", "Template:틀:안내"),
            (":문서", "문서"),
            (":Main_Page", "Main_Page"),
            ("안내 안내", "Template:안내_안내"),
            ("안내#s", "Template:안내"),
            ("<!--c-->안내", "Template:안내"),
        ] {
            assert_eq!(
                canonical_template_title(name).as_deref(),
                Some(expected),
                "name {name:?}"
            );
        }
    }

    #[test]
    fn canonical_template_title_rejects_invalid_names() {
        for name in ["", "  ", "안내|", "안내:", ":", "a\nb"] {
            assert_eq!(canonical_template_title(name), None, "name {name:?}");
        }
    }

    #[test]
    fn canonical_template_title_rejects_overlong_titles() {
        let boundary_ascii = format!("Template:{}", "A".repeat(246));
        assert_eq!(boundary_ascii.len(), MAX_TEMPLATE_TITLE_BYTES);
        assert_eq!(
            canonical_template_title(&boundary_ascii).as_deref(),
            Some(boundary_ascii.as_str())
        );

        let overlong_ascii = format!("Template:{}", "A".repeat(247));
        assert_eq!(overlong_ascii.len(), MAX_TEMPLATE_TITLE_BYTES + 1);
        assert_eq!(canonical_template_title(&overlong_ascii), None);

        let boundary_multibyte = format!("Template:{}", "안".repeat(82));
        assert_eq!(boundary_multibyte.len(), MAX_TEMPLATE_TITLE_BYTES);
        assert!(boundary_multibyte.len() > boundary_multibyte.chars().count());
        assert_eq!(
            canonical_template_title(&boundary_multibyte).as_deref(),
            Some(boundary_multibyte.as_str())
        );

        let overlong_multibyte = format!("Template:{}A", "안".repeat(82));
        assert_eq!(overlong_multibyte.len(), MAX_TEMPLATE_TITLE_BYTES + 1);
        assert_eq!(canonical_template_title(&overlong_multibyte), None);
    }

    #[test]
    fn template_overlay_prefers_request_entries_over_fallback() {
        let wiki = fixture_wiki();
        let templates = [
            template("Template:Message", "request"),
            template("Template:OnlyRequest", "value"),
        ];
        let overlay = build_overlay(Some(&templates), Some(&wiki))
            .expect("overlay")
            .expect("provider");

        assert_eq!(
            overlay
                .template_text("Template:Message")
                .unwrap()
                .as_deref(),
            Some("request")
        );
        assert_eq!(
            overlay
                .template_text("Template:OnlyRequest")
                .unwrap()
                .as_deref(),
            Some("value")
        );
        assert_eq!(
            overlay.template_text("Template:Inner").unwrap().as_deref(),
            Some("<noinclude>Documentation</noinclude><includeonly>'''{{{1}}}'''</includeonly>")
        );
        assert_eq!(overlay.template_text("Template:Missing").unwrap(), None);
    }

    #[test]
    fn template_overlay_delegates_page_exists_and_file_info() {
        let wiki = fixture_wiki();
        let overlay = build_overlay(Some(&[]), Some(&wiki))
            .expect("overlay")
            .expect("provider");

        assert_eq!(overlay.page_exists("Main_Page").unwrap(), Some(true));
        assert_eq!(overlay.page_exists("Missing").unwrap(), Some(false));
        assert_eq!(overlay.page_exists("Unknown").unwrap(), None);
        let file = overlay
            .file_info("File:Example.png")
            .unwrap()
            .expect("file");
        assert_eq!(file.url, "https://example.org/example.png");
        assert_eq!(file.width, Some(400));
        assert_eq!(file.height, Some(200));

        let no_fallback = TemplateOverlay {
            entries: HashMap::new(),
            fallback: None,
        };
        assert_eq!(no_fallback.page_exists("Main_Page").unwrap(), None);
        assert_eq!(no_fallback.file_info("File:Example.png").unwrap(), None);
    }

    #[test]
    fn validate_templates_accepts_canonical_entries() {
        let templates = [
            template("Template:안내", "{{{1}}}"),
            template("Template:안내_안내", "body"),
        ];
        let entries = validate_templates(&templates).expect("valid templates");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries["Template:안내"], "{{{1}}}");
        assert_eq!(entries["Template:안내_안내"], "body");
    }

    #[test]
    fn validate_templates_rejects_duplicates_and_invalid_titles() {
        let duplicate = [
            template("Template:Same", "one"),
            template("Template:Same", "two"),
        ];
        let error = validate_templates(&duplicate).expect_err("duplicate");
        assert!(error.contains("templates[1]"), "{error}");
        assert!(error.contains("duplicate"), "{error}");

        for title in ["template:안내", "안내|", "Template:"] {
            let invalid = [template(title, "body")];
            let error = validate_templates(&invalid).expect_err("invalid title");
            assert!(error.contains("templates[0]"), "{error}");
            assert!(error.contains("not canonical"), "{error}");
        }
    }

    #[test]
    fn validate_templates_accepts_main_namespace_keys() {
        let templates = [
            template("Main_Page", "MAIN"),
            template("Template:Main_Page", "TPL"),
        ];
        let entries = validate_templates(&templates).expect("main namespace keys");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries["Main_Page"], "MAIN");
        assert_eq!(entries["Template:Main_Page"], "TPL");
    }

    #[test]
    fn validate_templates_enforces_entry_count_and_size_limits() {
        let too_many: Vec<_> = (0..=MAX_TEMPLATES)
            .map(|index| template(&format!("Template:T{index}"), ""))
            .collect();
        let error = validate_templates(&too_many).expect_err("entry count");
        assert!(error.contains("too many templates"), "{error}");

        let oversized_body = [template(
            "Template:Big",
            &"x".repeat(MAX_TEMPLATE_BODY_BYTES + 1),
        )];
        let error = validate_templates(&oversized_body).expect_err("body size");
        assert!(error.contains("templates[0]"), "{error}");
        assert!(error.contains("body is"), "{error}");

        let oversized_total: Vec<_> = (0..9)
            .map(|index| {
                template(
                    &format!("Template:Total{index}"),
                    &"x".repeat(MAX_TEMPLATE_BODY_BYTES),
                )
            })
            .collect();
        let error = validate_templates(&oversized_total).expect_err("total size");
        assert!(error.contains("templates[8]"), "{error}");
        assert!(error.contains("total template body size"), "{error}");

        let long_title = format!("Template:{}", "A".repeat(247));
        assert_eq!(long_title.len(), 256);
        let oversized_title = [template(&long_title, "")];
        let error = validate_templates(&oversized_title).expect_err("title size");
        assert!(error.contains("canonical title is 256 bytes"), "{error}");
    }

    #[test]
    fn resolve_api_reports_title_and_error_per_name() {
        let response = handle_resolve(
            br#"{"names":["Template:\uc548\ub0b4","\uc548\ub0b4","\ud2c0:\uc548\ub0b4","\uc548\ub0b4|"]}"#,
        );
        assert_eq!(response.status, 200);
        let body: serde_json::Value =
            serde_json::from_slice(&response.body).expect("resolve response json");
        let resolved = body["resolved"].as_array().expect("resolved array");
        assert_eq!(resolved.len(), 4);
        assert_eq!(resolved[0]["name"], "Template:안내");
        assert_eq!(resolved[0]["title"], "Template:안내");
        assert_eq!(resolved[1]["title"], "Template:안내");
        assert_eq!(resolved[2]["title"], "Template:틀:안내");
        assert_eq!(resolved[3]["name"], "안내|");
        assert!(resolved[3]["title"].is_null());
        assert!(resolved[3]["error"].is_string());

        let empty = br#"{"names":[""]}"#;
        assert_eq!(
            handle_resolve(empty).status,
            200,
            "empty name is reported per name"
        );
        let malformed = br#"{"names":["invalid}"#;
        assert_eq!(handle_resolve(malformed).status, 400);
        assert_eq!(handle_resolve(br#"{}"#).status, 400);
    }

    #[test]
    fn resolve_titles_are_always_storable() {
        let boundary_ascii = format!("Template:{}", "A".repeat(246));
        let boundary_multibyte = format!("Template:{}", "안".repeat(82));
        let overlong_ascii = format!("Template:{}", "A".repeat(247));
        let overlong_multibyte = format!("Template:{}A", "안".repeat(82));
        let corpus: Vec<String> = [
            "",
            " ",
            ":",
            "::",
            "::foo",
            ":foo",
            ":Main_Page",
            "Main_Page",
            "Template:_",
            "Template:",
            "template:_",
            "Template:안내",
            "틀:_",
            "a:b",
            "a b",
            "a#b",
            "<!--x-->",
            "&amp;",
            "안내|",
            "안내#s",
            "Template:Main_Page",
            "Main_Page:",
            ":Template:_",
            ":Main_Page#s",
        ]
        .into_iter()
        .map(str::to_owned)
        .chain([
            boundary_ascii,
            boundary_multibyte,
            overlong_ascii,
            overlong_multibyte,
        ])
        .collect();
        let body = serde_json::json!({ "names": corpus }).to_string();
        let response = handle_resolve(body.as_bytes());
        assert_eq!(response.status, 200);
        let json: serde_json::Value =
            serde_json::from_slice(&response.body).expect("resolve response json");
        let resolved = json["resolved"].as_array().expect("resolved array");
        assert_eq!(resolved.len(), corpus.len());
        for (index, entry) in resolved.iter().enumerate() {
            assert_eq!(entry["name"].as_str(), Some(corpus[index].as_str()));
            match entry.get("title").and_then(|title| title.as_str()) {
                Some(title) => {
                    assert!(
                        is_canonical_template_key(title),
                        "resolved title {title:?} from {:?} is not storable",
                        corpus[index]
                    );
                    assert!(!title.is_empty(), "empty title from {:?}", corpus[index]);
                    assert!(
                        !title.ends_with(':'),
                        "trailing colon title {title:?} from {:?}",
                        corpus[index]
                    );
                    assert!(
                        title.len() <= MAX_TEMPLATE_TITLE_BYTES,
                        "resolved title is {} bytes from {:?} (maximum {MAX_TEMPLATE_TITLE_BYTES})",
                        title.len(),
                        corpus[index]
                    );
                }
                None => assert!(
                    entry
                        .get("error")
                        .and_then(|error| error.as_str())
                        .is_some(),
                    "entry without title or error: {entry}"
                ),
            }
        }
        for index in corpus.len() - 2..corpus.len() {
            let entry = &resolved[index];
            assert!(
                entry["title"].is_null() && entry["error"].is_string(),
                "overlong name {:?} should be rejected: {entry}",
                corpus[index]
            );
        }
    }

    #[test]
    fn build_overlay_returns_none_when_no_templates_and_no_fallback() {
        assert!(build_overlay(None, None).expect("build").is_none());
        assert!(build_overlay(Some(&[]), None).expect("build").is_none());
        assert!(build_overlay(Some(&[template("Template:A", "body")]), None)
            .expect("build")
            .is_some());

        let wiki = fixture_wiki();
        assert!(build_overlay(Some(&[]), Some(&wiki))
            .expect("build")
            .is_some());
    }
}
