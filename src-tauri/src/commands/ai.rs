//! AI 助手 BYOK（V3-2.1）：OpenAI 兼容端点配置。
//! base_url/model 存应用数据目录的 ai.json；api_key 沿用连接密码的系统密钥环方案，
//! 请求由前端配置的端点直连，不经过任何中间服务。

use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf};
use tauri::Manager;

const KEYRING_SERVICE: &str = "com.auroradb.app";
const KEYRING_ENTRY: &str = "ai-api-key";
const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
const DEFAULT_MODEL: &str = "gpt-4o-mini";

#[derive(Serialize, Deserialize, Clone)]
pub struct AiConfig {
    pub base_url: String,
    pub model: String,
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_string(),
            model: DEFAULT_MODEL.to_string(),
        }
    }
}

#[derive(Serialize)]
pub struct AiConfigView {
    pub base_url: String,
    pub model: String,
    /// 前端只显示「已保存」，不回传明文 Key
    pub has_key: bool,
}

fn config_path(app: &tauri::AppHandle) -> anyhow::Result<PathBuf> {
    let dir = app.path().app_data_dir()?;
    Ok(dir.join("ai.json"))
}

fn load_config(app: &tauri::AppHandle) -> AiConfig {
    let path = match config_path(app) {
        Ok(p) => p,
        Err(_) => return AiConfig::default(),
    };
    fs::read(&path)
        .ok()
        .and_then(|data| serde_json::from_slice(&data).ok())
        .unwrap_or_default()
}

fn keyring_entry() -> anyhow::Result<keyring::Entry> {
    keyring::Entry::new(KEYRING_SERVICE, KEYRING_ENTRY)
        .context("无法打开系统密钥环条目")
}

fn read_api_key() -> anyhow::Result<Option<String>> {
    match keyring_entry()?.get_password() {
        Ok(k) => Ok(Some(k)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(anyhow::Error::new(e).context("无法从系统密钥环读取 API Key")),
    }
}

/// 读取 AI 配置（Key 不回传明文，只给 has_key 标记）
#[tauri::command]
pub fn ai_get_config(app: tauri::AppHandle) -> Result<AiConfigView, String> {
    let config = load_config(&app);
    let has_key = read_api_key().map_err(|e| e.to_string())?.is_some();
    Ok(AiConfigView {
        base_url: config.base_url,
        model: config.model,
        has_key,
    })
}

/// 保存 AI 配置；api_key 为 None/空串表示不修改已存 Key
#[tauri::command]
pub fn ai_save_config(
    app: tauri::AppHandle,
    base_url: String,
    model: String,
    api_key: Option<String>,
) -> Result<(), String> {
    let base_url = base_url.trim().to_string();
    if !base_url.is_empty() && !base_url.starts_with("http://") && !base_url.starts_with("https://") {
        return Err("Base URL 必须以 http:// 或 https:// 开头".to_string());
    }
    let config = AiConfig {
        base_url: if base_url.is_empty() { DEFAULT_BASE_URL.to_string() } else { base_url },
        model: if model.trim().is_empty() { DEFAULT_MODEL.to_string() } else { model.trim().to_string() },
    };
    let path = config_path(&app).map_err(|e| e.to_string())?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    fs::write(&path, serde_json::to_vec(&config).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;

    if let Some(key) = api_key {
        let key = key.trim().to_string();
        if !key.is_empty() {
            keyring_entry()
                .map_err(|e| e.to_string())?
                .set_password(&key)
                .map_err(|e| format!("无法将 API Key 写入系统密钥环：{e}"))?;
        }
    }
    Ok(())
}

/// AI 对话补全（V3-2.2 NL2SQL）：POST {base_url}/chat/completions，
/// 优先按非流式解析 choices[0].message.content；端点无视 stream:false
/// 强制返回 SSE 时降级按事件流拼接 delta.content；system 由前端按方言组装。
#[tauri::command]
pub async fn ai_chat(
    app: tauri::AppHandle,
    prompt: String,
    system: Option<String>,
) -> Result<String, String> {
    let config = load_config(&app);
    let key = read_api_key()
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "尚未配置 API Key，请先在设置 → AI 助手中配置".to_string())?;
    let url = format!("{}/chat/completions", normalize_base_url(&config.base_url));

    let mut messages = Vec::with_capacity(2);
    if let Some(sys) = system.filter(|s| !s.trim().is_empty()) {
        messages.push(serde_json::json!({ "role": "system", "content": sys }));
    }
    messages.push(serde_json::json!({ "role": "user", "content": prompt }));

    let body = serde_json::json!({
        "model": config.model,
        "messages": messages,
        "temperature": 0.2,
        // 部分本地 OpenAI 兼容网关默认流式返回，显式关闭避免 SSE 无法按 JSON 解析
        "stream": false,
    });
    // 桥接网关常设置较短的 Keep-Alive 超时（如 5s），池内空闲连接会被服务端
    // 静默关闭，复用死连接会导致读响应中断并被 reqwest 误报为
    // "error decoding response body"；AI 调用低频，禁用池化每次新建连接
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .pool_max_idle_per_host(0)
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client
        .post(&url)
        .bearer_auth(&key)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("请求失败：{}", error_chain(&e)))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        let brief = text.chars().take(200).collect::<String>();
        return Err(format!("端点返回 {status}：{brief}"));
    }
    #[derive(Deserialize)]
    struct ChatResp {
        choices: Vec<ChatChoice>,
    }
    #[derive(Deserialize)]
    struct ChatChoice {
        message: ChatMessage,
    }
    #[derive(Deserialize)]
    struct ChatMessage {
        content: Option<String>,
    }
    // 先取原始文本再解析：优先按整体 JSON 解析；若端点无视 stream:false 强制
    // 返回 SSE 流，则降级按事件流拼接，解析失败时携带响应片段便于定位
    let raw = resp
        .text()
        .await
        .map_err(|e| format!("响应读取失败（连接可能被端点中断）：{e}"))?;
    let content = match serde_json::from_str::<ChatResp>(&raw) {
        Ok(parsed) => parsed.choices.into_iter().next().and_then(|c| c.message.content),
        Err(parse_err) => {
            if !raw.lines().any(|l| l.trim_start().starts_with("data:")) {
                let brief: String = raw.chars().take(300).collect();
                return Err(format!(
                    "响应解析失败（确认是 OpenAI 兼容端点）：{parse_err}；原始响应片段：{brief}"
                ));
            }
            Some(parse_sse_content(&raw).ok_or_else(|| "端点返回了空流式响应".to_string())?)
        }
    };
    content
        .map(|c| c.trim().to_string())
        .filter(|c| !c.is_empty())
        .ok_or_else(|| "端点返回了空响应".to_string())
}

/// 归一化 Base URL：去尾部 `/` 与用户多粘贴的 `/chat/completions` 后缀
fn normalize_base_url(base_url: &str) -> String {
    base_url
        .trim()
        .trim_end_matches('/')
        .trim_end_matches("/chat/completions")
        .to_string()
}

/// 展开错误原因链：reqwest 的 Display 只含最外层描述，
/// 连接被拒/超时/中断等根因在 source 链里，需逐级展开才能定位
fn error_chain(e: &dyn std::error::Error) -> String {
    let mut msg = e.to_string();
    let mut source = e.source();
    while let Some(cause) = source {
        msg.push_str(&format!("（原因：{cause}）"));
        source = cause.source();
    }
    msg
}

/// 解析 SSE 事件流：逐行取 `data:` 负载，拼接 `choices[0].delta.content`
/// （兼容部分网关在流事件里回传完整 `message.content`），遇到 `[DONE]` 结束。
fn parse_sse_content(raw: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct StreamResp {
        choices: Option<Vec<StreamChoice>>,
    }
    #[derive(Deserialize)]
    struct StreamChoice {
        delta: Option<StreamDelta>,
        message: Option<StreamDelta>,
    }
    #[derive(Deserialize)]
    struct StreamDelta {
        content: Option<String>,
    }
    let mut text = String::new();
    for line in raw.lines() {
        let Some(payload) = line.trim_start().strip_prefix("data:") else {
            continue;
        };
        let payload = payload.trim();
        if payload == "[DONE]" {
            break;
        }
        if payload.is_empty() {
            continue;
        }
        if let Ok(resp) = serde_json::from_str::<StreamResp>(payload) {
            if let Some(choice) = resp.choices.and_then(|c| c.into_iter().next()) {
                let delta = choice.delta.or(choice.message);
                if let Some(content) = delta.and_then(|d| d.content) {
                    text.push_str(&content);
                }
            }
        }
    }
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::parse_sse_content;

    #[test]
    fn sse_delta_content_concatenates_until_done() {
        let raw = concat!(
            "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"SELECT\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\" 1;\"}}]}\n\n",
            "data: [DONE]\n\n",
        );
        assert_eq!(parse_sse_content(raw).as_deref(), Some("SELECT 1;"));
    }

    #[test]
    fn sse_message_content_fallback() {
        let raw = "data: {\"choices\":[{\"message\":{\"content\":\"SELECT 1;\"}}]}\n\ndata: [DONE]\n";
        assert_eq!(parse_sse_content(raw).as_deref(), Some("SELECT 1;"));
    }

    #[test]
    fn sse_without_content_returns_none() {
        let raw = "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\ndata: [DONE]\n";
        assert_eq!(parse_sse_content(raw), None);
        assert_eq!(parse_sse_content("event: ping\n\n"), None);
    }
}

/// 连通性测试：POST {base_url}/chat/completions 发送 1 条 ping 消息。
/// 不用 GET /models——部分 OpenAI 兼容端点（如火山方舟）只实现了
/// chat/completions，/models 不存在或挂起，会导致测试永远转圈。
/// 只要返回 2xx 即视为连通（不解析内容，推理型模型可能返回空 content）。
/// api_key 传空则使用已保存的 Key；model 用对话框当前填写的模型名。
#[tauri::command]
pub async fn ai_test_connection(
    base_url: String,
    model: String,
    api_key: Option<String>,
) -> Result<(), String> {
    let key = match api_key.map(|k| k.trim().to_string()).filter(|k| !k.is_empty()) {
        Some(k) => k,
        None => read_api_key()
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "尚未配置 API Key".to_string())?,
    };
    let model = model.trim();
    if model.is_empty() {
        return Err("请填写模型名称".to_string());
    }
    let url = format!("{}/chat/completions", normalize_base_url(&base_url));
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|e| e.to_string())?;
    let body = serde_json::json!({
        "model": model,
        "messages": [{ "role": "user", "content": "ping" }],
        "max_tokens": 16,
        "stream": false,
    });
    let resp = client
        .post(&url)
        .bearer_auth(&key)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("请求失败：{}", error_chain(&e)))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        let brief = body.chars().take(200).collect::<String>();
        return Err(format!("端点返回 {status}：{brief}"));
    }
    Ok(())
}
