use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

struct ServerGuard {
    child: Child,
    addr: String,
}

impl ServerGuard {
    fn spawn(extra_args: &[&str]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_rwikitext"))
            .arg("serve")
            .args(extra_args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rwikitext serve");

        let stdout = child.stdout.take().expect("capture stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .expect("read listening line from serve");
        let url = line
            .trim()
            .strip_prefix("Listening on http://")
            .unwrap_or_else(|| panic!("unexpected startup line: {line:?}"));

        Self {
            child,
            addr: url.to_owned(),
        }
    }

    fn request(&self, method: &str, path: &str, body: Option<&str>) -> (u16, String, String) {
        let mut stream = TcpStream::connect(&self.addr).expect("connect to server");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set read timeout");
        let payload = body.unwrap_or("");
        let request = if body.is_some() {
            format!(
                "{method} {path} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                self.addr,
                payload.len()
            )
        } else {
            format!(
                "{method} {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
                self.addr
            )
        };
        stream.write_all(request.as_bytes()).expect("write request");
        stream.flush().expect("flush request");

        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).expect("read response");
        let text = String::from_utf8(raw).expect("valid utf-8 response");
        let (headers, resp_body) = text
            .split_once("\r\n\r\n")
            .expect("HTTP response header/body separator");
        let status_line = headers.lines().next().expect("status line");
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .expect("status code")
            .parse()
            .expect("numeric status code");
        (status, headers.to_owned(), resp_body.to_owned())
    }
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn serve_serves_ui_convert_and_lazy_preview_endpoints() {
    let server = ServerGuard::spawn(&["--bind", "127.0.0.1", "--port", "0"]);

    let (status, headers, html) = server.request("GET", "/", None);
    assert_eq!(status, 200);
    assert!(headers.contains("text/html"));
    assert!(html.contains("id=\"source-format\""));
    assert!(html.contains("id=\"target-format\""));
    assert!(html.contains("id=\"source-input\""));
    assert!(html.contains("id=\"raw-output\""));
    assert!(html.contains("id=\"tab-preview\""));
    assert!(html.contains("id=\"elapsed-time\""));
    assert!(html.contains("/api/convert"));
    assert!(html.contains("/api/preview"));
    assert!(html.contains("loading=\"lazy\"") || html.contains("\"loading\", \"lazy\""));

    let convert_body = json!({
        "source": "wikitext",
        "target": "html",
        "input": "Hello '''world'''"
    })
    .to_string();
    let (status, _, body) = server.request("POST", "/api/convert", Some(&convert_body));
    assert_eq!(status, 200, "{body}");
    let json: Value = serde_json::from_str(&body).expect("parse convert json");
    assert!(json["content"].as_str().unwrap().contains("<b>world</b>"));
    assert!(json["elapsed_us"].is_u64());

    let namu_body = json!({
        "source": "namumark",
        "target": "wikitext",
        "input": "'''굵게'''"
    })
    .to_string();
    let (status, _, body) = server.request("POST", "/api/convert", Some(&namu_body));
    assert_eq!(status, 200, "{body}");
    let json: Value = serde_json::from_str(&body).expect("parse namumark convert json");
    assert!(json["content"].as_str().unwrap().contains("'''굵게'''"));
    assert!(json["elapsed_us"].is_u64());

    let unsupported_body = json!({
        "source": "gfm",
        "target": "html",
        "input": "**bold**"
    })
    .to_string();
    let (status, _, body) = server.request("POST", "/api/convert", Some(&unsupported_body));
    assert_eq!(status, 400);
    let json: Value = serde_json::from_str(&body).expect("parse error json");
    assert!(json["error"]
        .as_str()
        .unwrap()
        .contains("unsupported conversion direction"));

    for (format, content, expected_snippet) in [
        ("html", "<p>Direct HTML</p>", "<p>Direct HTML</p>"),
        ("wikitext", "Hello '''wiki'''", "<b>wiki</b>"),
        ("namumark", "'''나무'''", "<strong>나무</strong>"),
        ("gfm", "**markdown**", "<strong>markdown</strong>"),
    ] {
        let preview_body = json!({
            "format": format,
            "content": content
        })
        .to_string();
        let (status, _, body) = server.request("POST", "/api/preview", Some(&preview_body));
        assert_eq!(status, 200, "preview {format}: {body}");
        let json: Value = serde_json::from_str(&body).expect("parse preview json");
        let rendered = json["html"].as_str().expect("preview html string");
        assert!(
            rendered.contains(expected_snippet),
            "preview {format}: expected {expected_snippet:?} in {rendered:?}"
        );
        assert!(json["elapsed_us"].is_u64());
    }

    let (status, _, _) = server.request("GET", "/nonexistent", None);
    assert_eq!(status, 404);

    let (status, _, _) = server.request("GET", "/api/convert", None);
    assert_eq!(status, 405);
}

#[test]
fn serve_supports_equals_flags_help_and_rejects_invalid_args() {
    let server = ServerGuard::spawn(&["--bind=127.0.0.1", "--port=0"]);
    let (status, _, _) = server.request("GET", "/", None);
    assert_eq!(status, 200);
    drop(server);

    let help = Command::new(env!("CARGO_BIN_EXE_rwikitext"))
        .args(["serve", "--help"])
        .output()
        .expect("run serve --help");
    assert!(help.status.success());
    let stdout = String::from_utf8(help.stdout).unwrap();
    assert!(stdout.contains("--port"));
    assert!(stdout.contains("--bind"));

    for bad_args in [
        &["serve", "--port", "not-a-port"][..],
        &["serve", "--port=99999"][..],
        &["serve", "--unknown"][..],
        &["serve", "unexpected-positional"][..],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_rwikitext"))
            .args(bad_args)
            .output()
            .expect("run invalid serve args");
        assert!(!output.status.success(), "expected failure for {bad_args:?}");
        assert!(!output.stderr.is_empty());
    }
}

const WIKI_DATA: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/wiki-data.json");

fn spawn_with_wiki_data() -> ServerGuard {
    ServerGuard::spawn(&[
        "--wiki-data",
        WIKI_DATA,
        "--bind",
        "127.0.0.1",
        "--port",
        "0",
    ])
}

#[test]
fn serve_converts_with_request_templates_without_wiki_data() {
    let server = ServerGuard::spawn(&["--bind", "127.0.0.1", "--port", "0"]);
    let body = json!({
        "source": "wikitext",
        "target": "html",
        "input": "{{Hello|world}}",
        "templates": [{"title": "Template:Hello", "body": "'''{{{1}}}'''"}]
    })
    .to_string();
    let (status, _, body) = server.request("POST", "/api/convert", Some(&body));
    assert_eq!(status, 200, "{body}");
    let json: Value = serde_json::from_str(&body).expect("parse convert json");
    let content = json["content"].as_str().unwrap();
    assert!(content.contains(">world</b>"), "{body}");
    assert!(content.contains("Template:Hello"), "{body}");
}

#[test]
fn serve_request_templates_override_wiki_data_templates() {
    let server = spawn_with_wiki_data();
    let body = json!({
        "source": "wikitext",
        "target": "html",
        "input": "{{Message|1=value|name=x|a=y}}",
        "templates": [{"title": "Template:Message", "body": "request:{{{1}}}"}]
    })
    .to_string();
    let (status, _, body) = server.request("POST", "/api/convert", Some(&body));
    assert_eq!(status, 200, "{body}");
    let json: Value = serde_json::from_str(&body).expect("parse convert json");
    let content = json["content"].as_str().unwrap();
    assert!(content.contains("request:value"), "{body}");
    assert!(!content.contains("<b>x</b>"), "{body}");
}

#[test]
fn serve_request_templates_compose_with_wiki_data_nested_templates() {
    let server = spawn_with_wiki_data();
    let body = json!({
        "source": "wikitext",
        "target": "html",
        "input": "{{Outer|example}}",
        "templates": [{"title": "Template:Inner", "body": "'''request-{{{1}}}'''"}]
    })
    .to_string();
    let (status, _, body) = server.request("POST", "/api/convert", Some(&body));
    assert_eq!(status, 200, "{body}");
    let json: Value = serde_json::from_str(&body).expect("parse convert json");
    let content = json["content"].as_str().unwrap();
    assert!(content.contains("request-example</b>"), "{body}");
}

#[test]
fn serve_request_templates_sort_main_and_template_namespace() {
    let server = ServerGuard::spawn(&["--bind", "127.0.0.1", "--port", "0"]);
    let body = json!({
        "source": "wikitext",
        "target": "html",
        "input": "{{:Main_Page}} {{Main_Page}}",
        "templates": [
            {"title": "Main_Page", "body": "MAIN"},
            {"title": "Template:Main_Page", "body": "TPL"}
        ]
    })
    .to_string();
    let (status, _, body) = server.request("POST", "/api/convert", Some(&body));
    assert_eq!(status, 200, "{body}");
    let json: Value = serde_json::from_str(&body).expect("parse convert json");
    let content = json["content"].as_str().unwrap();
    let main = content.find("MAIN").expect("main namespace body");
    let tpl = content.find("TPL").expect("template namespace body");
    assert!(main < tpl, "expected MAIN before TPL in {content:?}");
}

#[test]
fn serve_request_templates_render_unknown_links_as_red_without_wiki_data() {
    let server = ServerGuard::spawn(&["--bind", "127.0.0.1", "--port", "0"]);
    let body = json!({
        "source": "wikitext",
        "target": "html",
        "input": "{{Hello|world}} [[Some_Page]]",
        "templates": [{"title": "Template:Hello", "body": "ok"}]
    })
    .to_string();
    let (status, _, body) = server.request("POST", "/api/convert", Some(&body));
    assert_eq!(status, 200, "{body}");
    let json: Value = serde_json::from_str(&body).expect("parse convert json");
    let content = json["content"].as_str().unwrap();
    assert!(content.contains("ok"), "{body}");
    assert!(
        content.contains("./Some_Page?action=edit&amp;redlink=1"),
        "{body}"
    );
}

#[test]
fn serve_strict_missing_template_without_provider_is_400() {
    let server = ServerGuard::spawn(&["--bind", "127.0.0.1", "--port", "0"]);
    let body = json!({
        "source": "wikitext",
        "target": "html",
        "input": "{{Missing}}",
        "strict": true
    })
    .to_string();
    let (status, _, body) = server.request("POST", "/api/convert", Some(&body));
    assert_eq!(status, 400, "{body}");
    let json: Value = serde_json::from_str(&body).expect("parse error json");
    assert!(
        json["diagnostics"]
            .as_array()
            .is_some_and(|items| !items.is_empty()),
        "{body}"
    );
}

#[test]
fn serve_strict_missing_template_renders_redlink_with_provider() {
    let server = ServerGuard::spawn(&["--bind", "127.0.0.1", "--port", "0"]);
    let body = json!({
        "source": "wikitext",
        "target": "html",
        "input": "{{Missing}}",
        "strict": true,
        "templates": [{"title": "Template:Hello", "body": "ok"}]
    })
    .to_string();
    let (status, _, body) = server.request("POST", "/api/convert", Some(&body));
    assert_eq!(status, 200, "{body}");
    let json: Value = serde_json::from_str(&body).expect("parse convert json");
    assert!(
        json["content"]
            .as_str()
            .unwrap()
            .contains("?action=edit&amp;redlink=1"),
        "{body}"
    );
}

#[test]
fn serve_request_templates_do_not_affect_page_existence() {
    let server = spawn_with_wiki_data();
    let body = json!({
        "source": "wikitext",
        "target": "html",
        "input": "[[Main_Page]] [[Missing]]",
        "templates": [{"title": "Template:Hello", "body": "x"}]
    })
    .to_string();
    let (status, _, body) = server.request("POST", "/api/convert", Some(&body));
    assert_eq!(status, 200, "{body}");
    let json: Value = serde_json::from_str(&body).expect("parse convert json");
    let content = json["content"].as_str().unwrap();
    assert!(content.contains("href=\"./Main_Page\""), "{body}");
    assert!(!content.contains("./Main_Page?action=edit"), "{body}");
    assert!(
        content.contains("./Missing?action=edit&amp;redlink=1"),
        "{body}"
    );
}

#[test]
fn serve_preview_applies_request_templates() {
    let server = ServerGuard::spawn(&["--bind", "127.0.0.1", "--port", "0"]);
    let body = json!({
        "format": "wikitext",
        "content": "{{Hello|world}}",
        "templates": [{"title": "Template:Hello", "body": "'''{{{1}}}'''"}]
    })
    .to_string();
    let (status, _, body) = server.request("POST", "/api/preview", Some(&body));
    assert_eq!(status, 200, "{body}");
    let json: Value = serde_json::from_str(&body).expect("parse preview json");
    let html = json["html"].as_str().unwrap();
    assert!(html.contains(">world</b>"), "{body}");
    assert!(html.contains("Template:Hello"), "{body}");
}

#[test]
fn serve_rejects_invalid_request_templates() {
    let server = ServerGuard::spawn(&["--bind", "127.0.0.1", "--port", "0"]);

    let convert = |templates: Value| {
        json!({
            "source": "wikitext",
            "target": "html",
            "input": "Hello '''world'''",
            "templates": templates
        })
        .to_string()
    };

    let (status, _, body) = server.request(
        "POST",
        "/api/convert",
        Some(&convert(json!([
            {"title": "template:안내", "body": "body"}
        ]))),
    );
    assert_eq!(status, 400, "{body}");
    let json: Value = serde_json::from_str(&body).expect("parse error json");
    assert!(
        json["error"].as_str().unwrap().contains("not canonical"),
        "{body}"
    );
    assert!(json.get("elapsed_us").is_none(), "{body}");

    let (status, _, body) = server.request(
        "POST",
        "/api/convert",
        Some(&convert(json!([
            {"title": "Template:Same", "body": "one"},
            {"title": "Template:Same", "body": "two"}
        ]))),
    );
    assert_eq!(status, 400, "{body}");
    let json: Value = serde_json::from_str(&body).expect("parse error json");
    assert!(
        json["error"].as_str().unwrap().contains("duplicate"),
        "{body}"
    );

    let too_many: Vec<Value> = (0..129)
        .map(|index| json!({"title": format!("Template:T{index}"), "body": ""}))
        .collect();
    let (status, _, body) = server.request("POST", "/api/convert", Some(&convert(json!(too_many))));
    assert_eq!(status, 400, "{body}");
    let json: Value = serde_json::from_str(&body).expect("parse error json");
    assert!(
        json["error"]
            .as_str()
            .unwrap()
            .contains("too many templates"),
        "{body}"
    );

    let (status, _, body) = server.request(
        "POST",
        "/api/convert",
        Some(&convert(json!([{
            "title": "Template:Big",
            "body": "x".repeat(256 * 1024 + 1)
        }]))),
    );
    assert_eq!(status, 400, "{body}");
    let json: Value = serde_json::from_str(&body).expect("parse error json");
    assert!(
        json["error"].as_str().unwrap().contains("body is"),
        "{body}"
    );

    let (status, _, body) = server.request(
        "POST",
        "/api/convert",
        Some(&convert(json!("not-an-array"))),
    );
    assert_eq!(status, 400, "{body}");
    let json: Value = serde_json::from_str(&body).expect("parse error json");
    assert!(
        json["error"]
            .as_str()
            .unwrap()
            .contains("invalid JSON request"),
        "{body}"
    );

    let without_templates = json!({
        "source": "wikitext",
        "target": "html",
        "input": "Hello '''world'''"
    })
    .to_string();
    let (status, _, baseline) = server.request("POST", "/api/convert", Some(&without_templates));
    assert_eq!(status, 200, "{baseline}");
    let (status, _, empty) = server.request("POST", "/api/convert", Some(&convert(json!([]))));
    assert_eq!(status, 200, "{empty}");
    let baseline: Value = serde_json::from_str(&baseline).expect("parse baseline json");
    let empty: Value = serde_json::from_str(&empty).expect("parse empty json");
    assert_eq!(baseline["content"], empty["content"]);
}

#[test]
fn serve_resolves_template_names() {
    let server = ServerGuard::spawn(&["--bind", "127.0.0.1", "--port", "0"]);

    let body =
        json!({"names": ["안내", "Template:안내", "틀:안내", "안내|", ":Main_Page", "Template:_"]})
            .to_string();
    let (status, _, body) = server.request("POST", "/api/templates/resolve", Some(&body));
    assert_eq!(status, 200, "{body}");
    let json: Value = serde_json::from_str(&body).expect("parse resolve json");
    let resolved = json["resolved"].as_array().expect("resolved array");
    assert_eq!(resolved.len(), 6);
    assert_eq!(resolved[0]["name"], "안내");
    assert_eq!(resolved[0]["title"], "Template:안내");
    assert_eq!(resolved[1]["title"], "Template:안내");
    assert_eq!(resolved[2]["title"], "Template:틀:안내");
    assert_eq!(resolved[3]["name"], "안내|");
    assert!(resolved[3]["title"].is_null());
    assert!(resolved[3]["error"].is_string());
    assert_eq!(resolved[4]["name"], ":Main_Page");
    assert_eq!(resolved[4]["title"], "Main_Page");
    assert_eq!(resolved[5]["name"], "Template:_");
    assert!(resolved[5]["title"].is_null());
    assert!(resolved[5]["error"].is_string());

    let (status, _, body) = server.request("POST", "/api/templates/resolve", Some("{}"));
    assert_eq!(status, 400, "{body}");
    let json: Value = serde_json::from_str(&body).expect("parse error json");
    assert!(json["error"].as_str().unwrap().contains("names"), "{body}");

    let names: Vec<String> = (0..129).map(|index| format!("Name{index}")).collect();
    let body = json!({"names": names}).to_string();
    let (status, _, body) = server.request("POST", "/api/templates/resolve", Some(&body));
    assert_eq!(status, 400, "{body}");
    let json: Value = serde_json::from_str(&body).expect("parse error json");
    assert!(
        json["error"]
            .as_str()
            .unwrap()
            .contains("too many template names"),
        "{body}"
    );

    let (status, _, body) = server.request("POST", "/api/templates/resolve", Some("not json"));
    assert_eq!(status, 400, "{body}");

    let (status, _, _) = server.request("GET", "/api/templates/resolve", None);
    assert_eq!(status, 405);
}

#[test]
fn serve_ui_includes_template_modal_markup() {
    let server = ServerGuard::spawn(&["--bind", "127.0.0.1", "--port", "0"]);
    let (status, _, html) = server.request("GET", "/", None);
    assert_eq!(status, 200);
    for marker in [
        "id=\"templates-btn\"",
        "id=\"templates-dialog\"",
        "id=\"template-name\"",
        "id=\"template-body\"",
        "id=\"templates-count\"",
        "aria-modal=\"true\"",
        "/api/templates/resolve",
        "rwikitext.templates.v1",
    ] {
        assert!(html.contains(marker), "missing {marker}");
    }
}
