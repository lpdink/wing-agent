//! 首次启动的单模型配置。只有网关生成的空模板才允许提交整份新配置。

use crossterm::event::KeyModifiers;
use serde_json::json;
use url::Url;

use super::*;
use crate::shared::text_edit::{self, EditOp};

mod view;

fn is_openai_host(base: &str) -> bool {
    // Go 按原始主机名匹配。避免 URL 规范化把全角字母或编码后的域名映射为官方主机。
    let Some((_, rest)) = base.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    authority.is_ascii()
        && !authority.contains('%')
        && Url::parse(base).is_ok_and(|url| url.host_str() == Some("api.openai.com"))
}

struct Preset {
    label: &'static str,
    protocol: &'static str,
    base_url: &'static str,
}

const PRESETS: &[Preset] = &[
    Preset {
        label: "OpenAI",
        protocol: "openai",
        base_url: "https://api.openai.com/v1",
    },
    Preset {
        label: "Anthropic",
        protocol: "anthropic",
        base_url: "https://api.anthropic.com",
    },
    Preset {
        label: "DeepSeek",
        protocol: "openai",
        base_url: "https://api.deepseek.com",
    },
];

#[derive(Default, PartialEq, Eq, Clone, Copy)]
enum Step {
    #[default]
    Provider,
    BaseUrl,
    ApiKey,
    Model,
}

#[derive(Default)]
struct Field {
    value: String,
    cursor: usize,
}

impl Field {
    fn edit(&mut self, key: KeyEvent) {
        let op = match key.code {
            KeyCode::Char('u' | 'U') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                *self = Self::default();
                return;
            }
            KeyCode::Char(c)
                if !c.is_control() && (key.modifiers - KeyModifiers::SHIFT).is_empty() =>
            {
                EditOp::Insert(c)
            }
            KeyCode::Left => EditOp::Move(-1),
            KeyCode::Right => EditOp::Move(1),
            KeyCode::Backspace => EditOp::Backspace,
            KeyCode::Delete => EditOp::Delete,
            KeyCode::Home => EditOp::Move(-(self.cursor as isize)),
            KeyCode::End => {
                self.cursor = self.value.chars().count();
                return;
            }
            _ => return,
        };
        text_edit::apply(&mut self.value, &mut self.cursor, op);
    }

    fn paste(&mut self, text: &str) -> Result<(), &'static str> {
        let text = text.trim();
        if text.contains(char::is_control) {
            return Err("请粘贴单行文本");
        }
        let byte = text_edit::char_to_byte(&self.value, self.cursor);
        self.value.insert_str(byte, text);
        self.cursor += text.chars().count();
        Ok(())
    }
}

enum Save {
    Retry(Note),
    Ready(Note),
    Pending {
        failure: Option<String>,
        readiness: Readiness,
    },
}

#[derive(Default)]
struct Wizard {
    step: Step,
    selected: usize,
    url: Field,
    key: Field,
    model: Field,
}

impl Wizard {
    fn preset(&self) -> &'static Preset {
        &PRESETS[self.selected]
    }

    fn base_url(&self) -> &str {
        match self.url.value.trim() {
            "" => self.preset().base_url,
            custom => custom,
        }
    }

    fn field(&mut self) -> Option<&mut Field> {
        match self.step {
            Step::Provider => None,
            Step::BaseUrl => Some(&mut self.url),
            Step::ApiKey => Some(&mut self.key),
            Step::Model => Some(&mut self.model),
        }
    }

    fn back(&mut self) {
        self.step = match self.step {
            Step::Provider | Step::BaseUrl => Step::Provider,
            Step::ApiKey => {
                // 不把上个服务的凭据交给新地址。
                self.key = Field::default();
                Step::BaseUrl
            }
            Step::Model => Step::ApiKey,
        };
    }

    fn edit(&mut self, key: KeyEvent) {
        if let Some(field) = self.field() {
            field.edit(key);
            return;
        }
        self.selected = match key.code {
            KeyCode::Up | KeyCode::Left => (self.selected + PRESETS.len() - 1) % PRESETS.len(),
            KeyCode::Down | KeyCode::Right | KeyCode::Tab => (self.selected + 1) % PRESETS.len(),
            _ => return,
        };
        self.url = Field::default();
        self.model = Field::default();
    }

    fn advance(&mut self) -> Result<Option<Value>, &'static str> {
        match self.step {
            Step::Provider => self.step = Step::BaseUrl,
            Step::BaseUrl => {
                let base = self.base_url();
                let authority = base
                    .strip_prefix("https://")
                    .or_else(|| base.strip_prefix("http://"));
                if authority.is_none_or(|s| s.is_empty() || s.starts_with('/'))
                    || base.contains(char::is_whitespace)
                    || base.contains('\\')
                    || !Url::parse(base).is_ok_and(|url| {
                        url.has_host()
                            && url.username().is_empty()
                            && url.password().is_none()
                            && url.fragment().is_none()
                    })
                {
                    return Err("请输入 http(s):// 地址");
                }
                self.step = Step::ApiKey;
            }
            Step::ApiKey => {
                if self.key.value.is_empty()
                    || !self.key.value.bytes().all(|b| b.is_ascii_graphic())
                {
                    return Err("请输入不含空格的 API Key");
                }
                self.step = Step::Model;
            }
            Step::Model => {
                if self.model.value.trim().is_empty() {
                    return Err("请输入模型名");
                }
                return Ok(Some(self.document()));
            }
        }
        Ok(None)
    }

    fn document(&self) -> Value {
        let model = self.model.value.trim();
        let mut provider = json!({
            "name": "default", "protocol": self.preset().protocol,
            "base_url": self.base_url(), "api_key": self.key.value,
            "models": [{"name": model}]
        });
        if self.preset().protocol == "anthropic" {
            provider["max_tokens"] = json!(8192);
        } else if !is_openai_host(self.base_url()) {
            provider["explicit_cache_mode"] = json!(false);
        }
        json!({
            "providers": [provider],
            "agents": [{
                "name": "default", "default": true, "model": model,
                "tools": ["Bash", "Read", "Write", "Edit", "Glob", "Grep", "WebFetch", "AskUserQuestion"]
            }],
            "yolo": false,
            "fleet": {"enabled": false}
        })
    }

    async fn save(&self, http: &impl SettingsApi, document: Value, fingerprint: &str) -> Save {
        let request = SettingsSetRequest {
            base: Some(fingerprint.to_owned()),
            document,
        };
        let (response, readiness) = match save_gateway(http, &request).await {
            Ok(saved) => saved,
            Err(error) if error.is_conflict() => {
                return Save::Retry(Note::error("配置已变更，请重开 Wing"));
            }
            Err(_) => return Save::Retry(Note::error("保存失败，按 Enter 重试")),
        };
        let redact = |text: &str| text.replace(&self.key.value, "•••");
        if !response.ok {
            let message = response
                .problems
                .first()
                .map_or("请检查输入", |p| &p.message);
            return Save::Retry(Note::error(format!("校验失败 · {}", redact(message))));
        }
        if readiness != Readiness::Ready {
            // 只展示失败步骤，detail 可能含凭据和路径。
            let failure = response
                .reload
                .as_ref()
                .and_then(|reload| reload.results.iter().find(|item| !item.ok))
                .map(|item| redact(&item.name));
            return Save::Pending { failure, readiness };
        }
        let mut message = "✓ 配置就绪，正在启动…".to_owned();
        for warning in response.warnings {
            message.push_str(&format!(" · {}", redact(&warning)));
        }
        Save::Ready(Note::ok(message))
    }
}

pub(super) async fn run<B: Backend>(
    terminal: &mut Terminal<B>,
    http: &impl SettingsApi,
    config: &AppConfig,
    events: &mut impl SetupEvents,
    fingerprint: String,
) -> Result<SetupOutcome> {
    let palette = ThemePalette::from_config_with_appearance(
        &config.colors,
        crate::tui::detected_appearance(),
    );
    let mut wizard = Wizard::default();
    let mut note = None;
    let mut ctrl_c_at = None;
    loop {
        wizard.draw(terminal, &palette, note.as_ref())?;
        let input = next_setup_input(terminal, events, &mut ctrl_c_at).await?;
        note = match input {
            SetupInput::Handled => continue,
            SetupInput::Quit => return Ok(SetupOutcome::Quit),
            SetupInput::QuitHint => Some(Note::hint("再按一次 Ctrl+C 退出")),
            SetupInput::Paste(text) => wizard
                .field()
                .and_then(|field| field.paste(&text).err())
                .map(Note::error),
            SetupInput::Key(key) => match key.code {
                KeyCode::Esc | KeyCode::Char('q') if wizard.step == Step::Provider => {
                    return Ok(SetupOutcome::Quit);
                }
                KeyCode::Esc | KeyCode::BackTab => {
                    wizard.back();
                    None
                }
                KeyCode::Enter => match wizard.advance() {
                    Ok(None) => None,
                    Err(message) => Some(Note::error(message)),
                    Ok(Some(document)) => {
                        wizard.draw(terminal, &palette, Some(&Note::hint("正在保存…")))?;
                        match wizard.save(http, document, &fingerprint).await {
                            Save::Retry(note) => Some(note),
                            Save::Ready(note) => {
                                wizard.draw(terminal, &palette, Some(&note))?;
                                tokio::time::sleep(READY_DWELL).await;
                                return Ok(SetupOutcome::Ready);
                            }
                            Save::Pending { failure, readiness } => {
                                return wait_for_gateway(
                                    terminal,
                                    http,
                                    events,
                                    &palette,
                                    failure.as_deref(),
                                    readiness,
                                )
                                .await;
                            }
                        }
                    }
                },
                _ => {
                    wizard.edit(key);
                    None
                }
            },
        };
    }
}

/// 保存已确认，后续 Enter 只读状态，避免再次写盘替换原始备份。
async fn wait_for_gateway<B: Backend>(
    terminal: &mut Terminal<B>,
    http: &impl SettingsApi,
    events: &mut impl SetupEvents,
    palette: &ThemePalette,
    failure: Option<&str>,
    mut readiness: Readiness,
) -> Result<SetupOutcome> {
    let mut ctrl_c_at = None;
    loop {
        view::draw_pending(terminal, palette, failure, readiness, ctrl_c_at.is_some())?;
        match next_setup_input(terminal, events, &mut ctrl_c_at).await? {
            SetupInput::Quit => return Ok(SetupOutcome::Quit),
            SetupInput::Key(key) => match key.code {
                KeyCode::Esc | KeyCode::Char('q') => return Ok(SetupOutcome::Quit),
                KeyCode::Enter => {
                    readiness = check_readiness(http).await;
                    if readiness == Readiness::Ready {
                        return Ok(SetupOutcome::Ready);
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
}
