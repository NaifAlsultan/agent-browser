//! The tools every client gets: browse's page tools and screenshot, and our own `tabs` and `close` (which the server
//! handles, since it ends the session's browser).

use std::sync::Arc;

use anyhow::{Result, bail};
use async_trait::async_trait;
use browse_core::{TabInfo, TabOptions, Tool, ToolContext, ToolOutput, ToolSpec};
use serde_json::{Value, json};

pub const CLOSE: &str = "close";
pub const TABS: &str = "tabs";

/// browse tools agent-browser leaves out, so a call to one fails clearly.
const NOT_OFFERED: &[(&str, &str)] = &[
    ("pdf", "take a full-page screenshot instead"),
    ("emulate", "the browser presents itself as it is"),
    ("screenshot_diff", "take a screenshot and compare it yourself"),
    ("console", "the page's console can't be read"),
    ("recording", "the screen can't be recorded"),
    ("handoff", "no person watches this browser; tell the user what's needed instead"),
    ("demonstrate", "no person watches this browser"),
    ("status", "tabs lists this session's tabs"),
    ("settings", "configuration is set with AGENT_BROWSER_* variables when the server starts"),
    ("execute", "call the tools directly, or compose them in your client's code mode"),
];

pub fn not_offered(name: &str) -> Option<String> {
    NOT_OFFERED.iter().find(|(tool, _)| *tool == name).map(|(tool, instead)| format!("{tool} isn't available in agent-browser: {instead}."))
}

/// The browser tools, by name: everything but `close`.
pub fn registry() -> Vec<Arc<dyn Tool>> {
    let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
    for tool in browse_page::tools().into_iter().chain(browse_capture::tools()) {
        let name = tool.spec().name;
        if not_offered(&name).is_some() {
            continue;
        }
        tools.push(match name.as_str() {
            "navigate" => Arc::new(Adjusted { inner: tool, description: Some(NAVIGATE), refused: TAB_OPTIONS, parameters: &[] }),
            "screenshot" => Arc::new(Adjusted { inner: tool, description: Some(SCREENSHOT), refused: &[], parameters: &[("path", SCREENSHOT_PATH)] }),
            "upload" => Arc::new(Adjusted { inner: tool, description: Some(UPLOAD), refused: &[], parameters: &[] }),
            "network" => Arc::new(Adjusted { inner: tool, description: Some(NETWORK), refused: &[], parameters: &[("bodies", NETWORK_BODIES)] }),
            "click" => Arc::new(Adjusted { inner: tool, description: None, refused: &[], parameters: &[("hold", CLICK_HOLD), ("frame", INPUT_FRAME)] }),
            "type" => {
                Arc::new(Adjusted { inner: tool, description: None, refused: &[], parameters: &[("frame", INPUT_FRAME), ("shiftEnter", TYPE_SHIFT_ENTER)] })
            }
            "fill" | "press" | "select" | "hover" => Arc::new(Adjusted { inner: tool, description: None, refused: &[], parameters: &[("frame", INPUT_FRAME)] }),
            _ => tool,
        });
    }
    tools.push(Arc::new(TabsTool));
    tools
}

/// Adds navigate's `profile`, which the server takes out before navigate runs: it picks the browser, not the page.
pub fn add_profile(specs: &mut [ToolSpec], saved: &[String]) {
    let Some(properties) = specs.iter_mut().find(|spec| spec.name == "navigate").and_then(|spec| spec.input_schema.get_mut("properties")) else { return };
    let saved = if saved.is_empty() {
        "None are saved yet: the user makes one by running `agent-browser login <name>`.".to_string()
    } else {
        format!("Saved: {}.", saved.join(", "))
    };
    properties["profile"] = json!({
        "type": "string",
        "description": format!("Browse with a saved profile, which holds the user's logins and cookies, instead of a fresh one. Use it when the task needs the user's accounts. It applies when this session's browser starts; to switch, call close first. One session at a time can use a saved profile, and close keeps it. {saved}"),
    });
}

/// navigate's `profile`, taken out of its arguments.
pub fn take_profile(tool: &str, arguments: &mut Value) -> Result<Option<String>, String> {
    if tool != "navigate" {
        return Ok(None);
    }
    match arguments.as_object_mut().and_then(|object| object.remove("profile")) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(name)) => Ok(Some(name)),
        Some(other) => Err(format!("profile must be a saved profile's name, not {other}")),
    }
}

pub fn close_spec() -> ToolSpec {
    ToolSpec {
        name: CLOSE.into(),
        description: "Close this session's browser and delete its profile: its tabs, cookies and storage, though a saved profile keeps its cookies and logins. Call it when you're done browsing; the next call starts a new browser.".into(),
        input_schema: json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        output_schema: None,
    }
}

/// The tab options browse's navigate takes, which only mean something in browse's extension.
const TAB_OPTIONS: &[&str] = &["group", "allowedOrigins", "readOnly", "keepVisible", "keepOpen", "browser", "newWindow", "windowOf"];

/// A browse tool with our descriptions, and without arguments that don't apply here.
struct Adjusted {
    inner: Arc<dyn Tool>,
    description: Option<&'static str>,
    refused: &'static [&'static str],
    parameters: &'static [(&'static str, &'static str)],
}

#[async_trait]
impl Tool for Adjusted {
    fn spec(&self) -> ToolSpec {
        let mut spec = self.inner.spec();
        if let Some(description) = self.description {
            spec.description = description.into();
        }
        if let Some(properties) = spec.input_schema.get_mut("properties").and_then(Value::as_object_mut) {
            for key in self.refused {
                properties.remove(*key);
            }
            for (key, description) in self.parameters {
                if let Some(property) = properties.get_mut(*key) {
                    property["description"] = json!(description);
                }
            }
        }
        if let Some(properties) = spec.output_schema.as_mut().and_then(|schema| schema.get_mut("properties")).and_then(Value::as_object_mut) {
            for key in self.refused {
                properties.remove(*key);
            }
        }
        spec
    }

    async fn call(&self, ctx: ToolContext, args: Value) -> Result<ToolOutput> {
        let given: Vec<&str> = self.refused.iter().copied().filter(|key| args.get(*key).is_some_and(|v| !v.is_null())).collect();
        if !given.is_empty() {
            return Ok(ToolOutput::error(format!("{} isn't supported by agent-browser's {}", given.join(", "), self.inner.spec().name)));
        }
        self.inner.call(ctx, args).await
    }
}

const NAVIGATE: &str = "Open a page. Without `tab` it opens a new tab at `url` and returns its id as `tab`: keep it and pass it to every other tool. With `tab` it goes to `url` in that tab, or back/forward/reload, and waits for the page. Returns JSON: tab, url, title, status (the HTTP status, when known), navigated, from, and when relevant redirects, pending (a navigation still loading when the timeout hit; url is what the tab shows meanwhile), dialog, newTabs, challenge (a bot check or block page was detected; follow its warning) and warning. An HTTP error status is a result, not a failure. A bare host gets https:// (\":3000\" means http://localhost:3000); http(s), about:blank, data:, blob:, file: and view-source: URLs are used as given; javascript: (use eval) and app schemes such as mailto: or tel: are refused.";

const SCREENSHOT: &str = "Capture the tab as an image: the viewport (default), the full page, one element (a snapshot ref, including refs inside iframes, or a selector, resolved exactly like the page tools) or a rectangle (clip, viewport CSS pixels). By default image pixels are CSS pixels, so a point (x, y) in a viewport screenshot is the same (x, y) mouse tools use. Returns the image and {width, height} (actual image pixels), or with path saves it there and returns {path, bytes, width, height}; images are scaled down to at most 8000 px per side (a note says so). fullPage on a page taller or wider than the viewport, and clips reaching outside it, make Chrome briefly resize the page (pages see resize events); elements are scrolled into view instead when they fit. labels: true numbers the visible interactive elements on the image (drawn on the PNG, nothing is added to the page) and returns [{label, role, text, context, selector, rect:[x,y,w,h]}] so an element seen in the image can be targeted by selector or by its rect's center.";

const UPLOAD: &str = "Set the files of a file input (input[type=file], or its label) without opening the file chooser. It also accepts a button or element that opens a file chooser: it is clicked, then the files are set on the input the chooser would fill. files are absolute paths on this machine, or inline { name, data } objects whose data is the file's bytes as base64. Chrome reads paths straight from disk (no size limit, real input and change events). Inline files fit about 10 MB per call: they're written to a private temporary folder for Chrome to read the same way, or copied into the page when human-like input is off or their name or type can't be kept, and mixing them with paths then copies the paths in too (at most 50 MB per call). The reply's via says whether Chrome read the files from disk (paths) or they were copied in (copy).";

const NETWORK: &str = "Capture a tab's network traffic. One capture per tab. start begins capturing (filters optional); status returns counters only; stop ends it and returns every exchange (method, url, headers, status, bodies; 1000 requests max); cancel discards it. JSON, form and multipart bodies are returned as text (≤1 MB each, 25 MB per capture); other bodies (HTML, scripts, CSS, images, ...) are never fetched and only described {mimeType, size, omitted}, since they can't be checked for credentials. If the tab closes, the capture ends and the next stop still returns what it captured, with endedBecause. Credentials are always replaced with [redacted]: authorization and API-key headers, all cookie values, secret-named query/fragment/JSON/form fields, token-like path segments, and known values where they reappear in URLs, headers and JSON bodies (inside JSON bodies a value under 16 characters is matched only if it came from a password or one-time-code field, or from a secret-named URL query or fragment field and is at least 8 characters). A capture ends itself after maxDurationMs.";

const NETWORK_BODIES: &str = "start: capture request and response bodies (default true).";

const CLICK_HOLD: &str = "Keep the button pressed this many milliseconds before releasing it (a long press). One click only.";

const TYPE_SHIFT_ENTER: &str = "Type each newline in text as Shift+Enter instead of Enter: a line break in web chats and rich-text editors that send on Enter.";

const INPUT_FRAME: &str = "Selector of the <iframe> the selector is in, as for eval (same as chaining `<frame> >> frame >> <selector>`). Not with ref.";

const SCREENSHOT_PATH: &str = "Save here instead of returning the image: an absolute path. Missing folders are created, and an existing file is replaced.";

struct TabsTool;

#[async_trait]
impl Tool for TabsTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: TABS.into(),
            description: "List, open or close this session's tabs. Tabs are the handle every other tool takes as `tab`. `list` (the default) returns each tab's id, url and title, and `opener` for popups a page opened. `new` opens a tab (at `url`, else about:blank), waits for it to load and returns it; navigate without `tab` does the same. `close` closes `tab` or `tabs`.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "new", "close"], "description": "What to do. Defaults to list." },
                    "url": { "type": "string", "description": "new: the URL to open (else about:blank)." },
                    "tab": { "type": ["integer", "string"], "description": "close: the tab to close." },
                    "tabs": { "type": "array", "items": { "type": ["integer", "string"] }, "description": "close: several tabs to close." },
                },
                "additionalProperties": false,
            }),
            output_schema: Some(json!({
                "type": "object",
                "properties": {
                    "tabs": { "type": "array", "items": { "type": "object" }, "description": "list: the tabs." },
                    "tab": { "type": "integer", "description": "new: the tab id: pass it as `tab` to every other tool." },
                    "url": { "type": "string" },
                    "title": { "type": "string" },
                    "closed": { "type": "array", "items": { "type": "integer" }, "description": "close: the tabs closed." },
                    "failed": { "type": "array", "items": { "type": "object" }, "description": "close: the tabs that couldn't be closed, with why." },
                },
            })),
        }
    }

    async fn call(&self, ctx: ToolContext, args: Value) -> Result<ToolOutput> {
        let text = |value: Value| ToolOutput::text(value.to_string());
        match args.get("action").and_then(Value::as_str).unwrap_or("list") {
            "list" => {
                let tabs = ctx.browser.tabs().await?;
                Ok(text(json!({ "tabs": tabs.iter().map(tab_json).collect::<Vec<_>>() })))
            }
            "new" => match args.get("url").and_then(Value::as_str).filter(|url| !url.trim().is_empty()) {
                // Through navigate, which checks the URL and reports bot challenges.
                Some(url) => {
                    let navigate = registry().into_iter().find(|tool| tool.spec().name == "navigate").expect("navigate");
                    navigate.call(ctx, json!({ "url": url })).await
                }
                None => Ok(text(tab_json(&ctx.browser.open_tab(None, &TabOptions::default()).await?))),
            },
            "close" => {
                let mut picked = Vec::new();
                if let Some(tab) = args.get("tab").filter(|v| !v.is_null()) {
                    picked.push(browse_core::tab_arg(tab)?);
                }
                match args.get("tabs") {
                    None | Some(Value::Null) => {}
                    Some(Value::Array(list)) => {
                        for tab in list {
                            picked.push(browse_core::tab_arg(tab)?);
                        }
                    }
                    Some(other) => bail!("tabs must be an array of tab ids, not {other}"),
                }
                if picked.is_empty() {
                    return Ok(ToolOutput::error("Say which tabs to close: tab or tabs. To close the whole browser, call close."));
                }
                let (mut closed, mut failed) = (Vec::new(), Vec::new());
                for tab in picked {
                    match ctx.browser.close_tab(tab).await {
                        Ok(()) => closed.push(tab),
                        Err(error) => failed.push(json!({ "tab": tab, "error": format!("{error:#}") })),
                    }
                }
                let mut output = json!({ "closed": closed });
                if !failed.is_empty() {
                    output["failed"] = json!(failed);
                }
                Ok(ToolOutput { is_error: closed.is_empty(), ..text(output) })
            }
            other => Ok(ToolOutput::error(format!("Unknown action {other:?}: use list, new or close"))),
        }
    }
}

/// A tab as `tabs` returns it. browse's TabInfo also carries the relay's fields (lent, busy, chosen ids), which never
/// apply here.
fn tab_json(tab: &TabInfo) -> Value {
    let mut value = json!({ "tab": tab.tab, "url": tab.url, "title": tab.title });
    if let Some(opener) = tab.opener {
        value["opener"] = json!(opener);
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offers_the_page_tools_screenshot_and_tabs() {
        let mut names: Vec<String> = registry().iter().map(|tool| tool.spec().name).collect();
        names.push(close_spec().name);
        assert_eq!(
            names,
            [
                "navigate",
                "snapshot",
                "click",
                "fill",
                "type",
                "press",
                "select",
                "hover",
                "drag",
                "scroll",
                "eval",
                "wait_for",
                "dialog",
                "upload",
                "webmcp",
                "screenshot",
                "network",
                "tabs",
                "close"
            ]
        );
    }

    #[test]
    fn descriptions_mention_nothing_agent_browser_lacks() {
        let words = [
            "handoff",
            "extension",
            "lent",
            "allowedOrigins",
            "readOnly",
            "keepVisible",
            "keepOpen",
            "chosen id",
            "work-mail",
            "file roots",
            "emulate",
            "the user's",
            "Labs",
        ];
        let mut specs: Vec<ToolSpec> = registry().iter().map(|tool| tool.spec()).collect();
        specs.push(close_spec());
        for spec in specs {
            let text = format!("{} {}", spec.description, spec.input_schema);
            for word in words {
                assert!(!text.contains(word), "{} mentions {word}: {text}", spec.name);
            }
        }
    }

    #[test]
    fn navigate_loses_the_arguments_that_dont_apply_and_screenshot_gets_our_path_text() {
        let specs: Vec<ToolSpec> = registry().iter().map(|tool| tool.spec()).collect();
        let navigate = specs.iter().find(|s| s.name == "navigate").unwrap();
        for key in TAB_OPTIONS {
            assert!(navigate.input_schema["properties"].get(key).is_none(), "{key}");
        }
        assert!(navigate.input_schema["properties"].get("url").is_some());
        assert!(navigate.input_schema["properties"]["tab"]["description"].as_str().unwrap().contains("navigate or tabs"));
        let screenshot = specs.iter().find(|s| s.name == "screenshot").unwrap();
        assert_eq!(screenshot.input_schema["properties"]["path"]["description"], SCREENSHOT_PATH);
        assert!(screenshot.input_schema["properties"].get("fullPage").is_some());
    }

    #[test]
    fn navigate_takes_a_profile_that_the_server_removes() {
        let mut specs: Vec<ToolSpec> = registry().iter().map(|tool| tool.spec()).collect();
        add_profile(&mut specs, &["main".to_string(), "work".to_string()]);
        let navigate = specs.iter().find(|s| s.name == "navigate").unwrap();
        assert!(navigate.input_schema["properties"]["profile"]["description"].as_str().unwrap().ends_with("Saved: main, work."));
        add_profile(&mut specs, &[]);
        let navigate = specs.iter().find(|s| s.name == "navigate").unwrap();
        assert!(navigate.input_schema["properties"]["profile"]["description"].as_str().unwrap().contains("agent-browser login"));

        let mut args = json!({ "url": "a.test", "profile": "main" });
        assert_eq!(take_profile("navigate", &mut args), Ok(Some("main".to_string())));
        assert_eq!(args, json!({ "url": "a.test" }));
        assert_eq!(take_profile("navigate", &mut args), Ok(None));
        assert!(take_profile("navigate", &mut json!({ "profile": 1 })).is_err());
        let mut other = json!({ "profile": "main" });
        assert_eq!(take_profile("snapshot", &mut other), Ok(None));
        assert_eq!(other, json!({ "profile": "main" }), "only navigate has it");
    }

    #[test]
    fn tabs_return_only_what_applies_here() {
        let mut tab = TabInfo { tab: 3, url: "https://a.test/".into(), title: "A".into(), ..TabInfo::default() };
        assert_eq!(tab_json(&tab), json!({ "tab": 3, "url": "https://a.test/", "title": "A" }));
        tab.opener = Some(1);
        assert_eq!(tab_json(&tab), json!({ "tab": 3, "url": "https://a.test/", "title": "A", "opener": 1 }));
    }

    #[test]
    fn removed_tools_say_so_without_pointing_at_another_removed_one() {
        for (name, _) in NOT_OFFERED {
            let message = not_offered(name).unwrap();
            for (other, _) in NOT_OFFERED {
                if other != name {
                    assert!(!message.contains(&format!(" {other}")), "{message} mentions {other}");
                }
            }
        }
        assert!(not_offered("navigate").is_none());
    }
}
