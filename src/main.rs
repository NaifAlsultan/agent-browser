mod browser;
mod cdp;
mod chrome;
mod config;
mod log;
mod mcp;
mod net;
mod order;
mod process;
mod profiles;
mod sessions;
mod temp;
mod tools;
mod validate;
mod xvfb;

use std::sync::Arc;

use async_trait::async_trait;
use browse_core::{Content, Tool, ToolContext, ToolOutput, ToolSpec};
use serde_json::Value;

use crate::config::Config;
use crate::sessions::{Closed, Sessions};

struct App {
    sessions: Arc<Sessions>,
    tools: Vec<Arc<dyn Tool>>,
}

#[async_trait]
impl mcp::Handler for App {
    fn tools(&self) -> Vec<ToolSpec> {
        let mut specs: Vec<ToolSpec> = self.tools.iter().map(|tool| tool.spec()).collect();
        tools::add_profile(&mut specs, &profiles::list());
        specs.push(tools::close_spec());
        specs
    }

    async fn call(&self, name: &str, mut arguments: Value, session: &str) -> ToolOutput {
        if name == tools::CLOSE {
            return ToolOutput::text(match self.sessions.close(session).await {
                Closed::Fresh => "Closed this session's browser and deleted its profile. The next call starts a fresh browser.".to_string(),
                Closed::Saved(profile) => format!("Closed this session's browser. The saved profile {profile:?} keeps its cookies and logins."),
                Closed::Nothing => "This session had no browser open.".to_string(),
            });
        }
        let profile = match tools::take_profile(name, &mut arguments) {
            Ok(profile) => profile,
            Err(message) => return ToolOutput::error(message),
        };
        if let Some(message) = tools::not_offered(name) {
            return ToolOutput::error(message);
        }
        let Some(tool) = self.tools.iter().find(|tool| tool.spec().name == name).cloned() else {
            return ToolOutput::error(format!("Unknown tool {name:?}."));
        };
        let spec = tool.spec();
        let ignored = match validate::arguments(&spec, &arguments) {
            Ok(note) => note,
            Err(message) => return ToolOutput::error(message),
        };
        let listing = name == tools::TABS && arguments.get("action").and_then(Value::as_str).unwrap_or("list") == "list";
        if listing && !self.sessions.has(session) {
            return ToolOutput::text(r#"{"tabs":[]}"#);
        }
        let lease = match self.sessions.acquire(session, profile.as_deref()).await {
            Ok(lease) => lease,
            Err(error) => return ToolOutput::error(format!("{error:#}")),
        };
        let ctx = ToolContext { browser: Arc::new(lease.browser.clone()), file_roots: vec!["/".into()] };
        let mut output = tool.call(ctx, arguments).await.unwrap_or_else(|error| ToolOutput::error(format!("{error:#}")));
        if output.is_error
            && let Some(note) = ignored
        {
            // An argument the call ignored is often the one it needed under another name.
            match output.content.iter_mut().rev().find_map(|c| if let Content::Text { text } = c { Some(text) } else { None }) {
                Some(text) => text.push_str(&format!("\n\n{note}")),
                None => output.content.push(Content::Text { text: note }),
            }
        }
        if spec.output_schema.is_some() {
            structure(&mut output);
        }
        if let Some(notice) = &lease.notice {
            if let Some(Value::Object(structured)) = output.structured_content.as_mut() {
                structured.insert("notice".into(), Value::String(notice.clone()));
            }
            output.content.insert(0, Content::Text { text: notice.clone() });
        }
        output
    }
}

/// A tool with an outputSchema returns its JSON object as structured content too: clients that read it (OpenCode's
/// code mode) get the object itself instead of text.
fn structure(output: &mut ToolOutput) {
    if output.is_error || output.structured_content.is_some() {
        return;
    }
    let Some(Content::Text { text }) = output.content.first() else { return };
    if let Ok(value @ Value::Object(_)) = serde_json::from_str::<Value>(text) {
        output.structured_content = Some(value);
    }
}

const USAGE: &str = "Usage:
  agent-browser               Run the MCP server on stdin and stdout
  agent-browser login [name]  Sign in to sites in a saved profile for agents (default name: main)";

#[tokio::main]
async fn main() {
    let config = match Config::from_env() {
        Ok(config) => config,
        Err(error) => {
            crate::log!("server.config-error", error = format!("{error:#}"));
            std::process::exit(2);
        }
    };
    log::set_debug(config.debug);
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => {}
        ["login"] | ["login", _] => {
            let name = args.get(1).map_or(profiles::DEFAULT_NAME, String::as_str);
            if let Err(error) = profiles::login(&config, name) {
                eprintln!("{error:#}");
                std::process::exit(1);
            }
            return;
        }
        ["-h" | "--help" | "help"] => {
            println!("{USAGE}");
            return;
        }
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    }
    let meta_key = config.session_meta_key.clone();
    crate::log!("server.started", version = mcp::VERSION, pid = std::process::id(), chrome = config.chrome, xvfb = config.xvfb);
    let sessions = match Sessions::new(config) {
        Ok(sessions) => sessions,
        Err(error) => {
            crate::log!("server.start-failed", error = format!("{error:#}"));
            std::process::exit(1);
        }
    };
    let app = Arc::new(App { sessions: sessions.clone(), tools: tools::registry() });
    let serving = mcp::serve(tokio::io::BufReader::new(tokio::io::stdin()), tokio::io::stdout(), app, meta_key);
    let signal = |kind| async move {
        match tokio::signal::unix::signal(kind) {
            Ok(mut stream) => {
                stream.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    use tokio::signal::unix::SignalKind;
    let reason = tokio::select! {
        _ = serving => "stdin closed",
        _ = signal(SignalKind::terminate()) => "SIGTERM",
        _ = signal(SignalKind::interrupt()) => "SIGINT",
        _ = signal(SignalKind::hangup()) => "SIGHUP",
    };
    crate::log!("server.stopping", reason = reason);
    sessions.shutdown().await;
    // Calls still running hold runtime threads; don't wait for them.
    std::process::exit(0);
}
