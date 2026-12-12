//! Herdr adapter implementing `fleet_adapters::bot::BotSpacePort` via `HerdrRunner`.

use fleet_adapters::bot::{BotError, BotSpacePort, CreateBotSpaceRequest, CreateBotTabRequest};
use fleet_core::bot::{BotSpaceView, BotTabView, BotTerminalStatus, BotTerminalView};
use serde::Deserialize;

use crate::{HerdrRunner, ProcessHerdrRunner};

#[derive(Debug, Clone)]
pub struct HerdrBotSpaceAdapter<R: HerdrRunner = ProcessHerdrRunner> {
    runner: R,
}

impl Default for HerdrBotSpaceAdapter<ProcessHerdrRunner> {
    fn default() -> Self {
        Self {
            runner: ProcessHerdrRunner::default(),
        }
    }
}

impl<R: HerdrRunner> HerdrBotSpaceAdapter<R> {
    pub const fn with_runner(runner: R) -> Self {
        Self { runner }
    }

    fn run_app(&self, args: &[&str]) -> Result<String, BotError> {
        let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        self.runner
            .run_app(&owned)
            .map_err(|e| BotError::SpaceHost(e.to_string()))
    }

    fn run_core(&self, args: &[&str]) -> Result<String, BotError> {
        let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        self.runner
            .run_core(&owned)
            .map_err(|e| BotError::SpaceHost(e.to_string()))
    }
}

#[derive(Debug, Deserialize)]
struct HerdrLsEnvelope {
    #[serde(default)]
    spaces: Vec<HerdrSpaceRaw>,
}

#[derive(Debug, Deserialize)]
struct HerdrSpaceRaw {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    tabs: Vec<HerdrTabRaw>,
}

#[derive(Debug, Deserialize)]
struct HerdrTabRaw {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    terminals: Vec<HerdrTerminalRaw>,
}

#[derive(Debug, Deserialize)]
struct HerdrTerminalRaw {
    #[serde(default)]
    terminal: Option<String>,
    #[serde(default)]
    app: Option<String>,
    #[serde(default)]
    status: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct SpaceNewResponse {
    #[serde(default)]
    space: Option<String>,
}

fn parse_status_value(val: Option<&serde_json::Value>) -> BotTerminalStatus {
    let word = match val {
        Some(serde_json::Value::String(s)) => Some(s.as_str()),
        Some(serde_json::Value::Object(map)) => {
            map.get("state").and_then(serde_json::Value::as_str)
        }
        _ => None,
    };
    BotTerminalStatus::parse_opt(word)
}

impl<R: HerdrRunner> BotSpacePort for HerdrBotSpaceAdapter<R> {
    fn list_spaces(&self) -> Result<Vec<BotSpaceView>, BotError> {
        let raw = self.run_app(&["ls"])?;
        let parsed: HerdrLsEnvelope = serde_json::from_str(&raw)
            .map_err(|e| BotError::SpaceHost(format!("invalid herdr-app ls JSON: {e}")))?;
        Ok(parsed
            .spaces
            .into_iter()
            .map(|sp| BotSpaceView {
                id: sp.id,
                name: sp.name,
                tabs: sp
                    .tabs
                    .into_iter()
                    .map(|tab| BotTabView {
                        id: tab.id,
                        name: tab.name,
                        terminals: tab
                            .terminals
                            .into_iter()
                            .map(|t| BotTerminalView {
                                terminal: t.terminal,
                                app: t.app,
                                status: parse_status_value(t.status.as_ref()),
                            })
                            .collect(),
                    })
                    .collect(),
            })
            .collect())
    }

    fn create_space(&self, req: &CreateBotSpaceRequest) -> Result<String, BotError> {
        let mut payload = serde_json::json!({
            "name": req.name,
            "folder": req.folder,
            "focus": req.focus,
        });
        if let Some(map) = payload.as_object_mut() {
            if let Some(tab) = &req.tab {
                map.insert("tab".to_owned(), serde_json::Value::String(tab.clone()));
            }
            if let Some(argv) = &req.argv {
                map.insert("argv".to_owned(), serde_json::json!(argv));
            }
        }
        let encoded = payload.to_string();
        let raw = self.run_app(&["do", "space.new", &encoded])?;
        let parsed: SpaceNewResponse = serde_json::from_str(&raw)
            .map_err(|e| BotError::SpaceHost(format!("invalid space.new response: {e}")))?;
        parsed.space.filter(|s| !s.is_empty()).ok_or_else(|| {
            BotError::SpaceHost(format!("Herdr did not return a space ID for {}", req.name))
        })
    }

    fn create_tab(&self, req: &CreateBotTabRequest) -> Result<(), BotError> {
        let encoded = serde_json::json!({
            "space": req.space_id,
            "name": req.name,
            "folder": req.folder,
            "argv": req.argv,
            "focus": req.focus,
        })
        .to_string();
        let _ = self.run_app(&["do", "tab.new", &encoded])?;
        Ok(())
    }

    fn close_tab(&self, tab_id: &str) -> Result<(), BotError> {
        let encoded = serde_json::json!({ "id": tab_id }).to_string();
        let _ = self.run_app(&["do", "tab.close", &encoded])?;
        Ok(())
    }

    fn select_space(&self, space_id: &str) -> Result<(), BotError> {
        let encoded = serde_json::json!({ "id": space_id }).to_string();
        let _ = self.run_app(&["do", "space.select", &encoded])?;
        Ok(())
    }

    fn send_to_terminal(&self, terminal_id: &str, text: &str) -> Result<(), BotError> {
        let _ = self.run_core(&["send", terminal_id, text])?;
        Ok(())
    }
}
