//! Model discovery (`GET {baseUrl}/models`) matching JS `fetchGatewayModels`.

use serde::Deserialize;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelInfo {
    pub id: String,
    pub context: usize,
    pub levels: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ModelEntry {
    Id(String),
    Obj(ModelObj),
}

#[derive(Debug, Deserialize)]
struct ModelObj {
    id: Option<String>,
    context_length: Option<usize>,
    context_window: Option<usize>,
    reasoning_levels: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct ModelsEnvelope {
    data: Option<Vec<ModelEntry>>,
    models: Option<Vec<ModelEntry>>,
}

/// Parse `/models` JSON payload into normalized `ModelInfo` items.
pub fn parse_models_json(body: &str) -> Vec<ModelInfo> {
    let Ok(env) = serde_json::from_str::<ModelsEnvelope>(body) else {
        return Vec::new();
    };
    let entries = env.data.or(env.models).unwrap_or_default();
    entries
        .into_iter()
        .filter_map(|entry| match entry {
            ModelEntry::Id(id) if !id.trim().is_empty() => Some(ModelInfo {
                id,
                context: 0,
                levels: Vec::new(),
            }),
            ModelEntry::Obj(obj) => {
                let id = obj.id?.trim().to_string();
                if id.is_empty() {
                    return None;
                }
                let context = obj.context_length.or(obj.context_window).unwrap_or(0);
                let levels = obj.reasoning_levels.unwrap_or_default();
                Some(ModelInfo {
                    id,
                    context,
                    levels,
                })
            }
            _ => None,
        })
        .collect()
}

/// Fetch model list from `{base_url}/models` with a short timeout.
/// Returns `Ok(models)` on HTTP 2xx, or `Err(reason)` on network/HTTP error.
pub async fn fetch_models(
    base_url: &str,
    api_key: &str,
    timeout: Duration,
) -> Result<Vec<ModelInfo>, String> {
    let client = crate::client::shared_client();

    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let mut req = client.get(&url).timeout(timeout);
    if !api_key.trim().is_empty() {
        req = req.bearer_auth(api_key.trim());
    }

    let res = req.send().await.map_err(|e| e.to_string())?;
    let status = res.status();
    if !status.is_success() {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    let text = res.text().await.map_err(|e| e.to_string())?;
    Ok(parse_models_json(&text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_openai_style_data_array() {
        let json = r#"{
            "data": [
                {"id": "auto/deepseek-v4.1-flash", "context_length": 1000000, "reasoning_levels": ["low", "high"]},
                {"id": "qwen3-coder", "context_window": 262144},
                {"id": ""}
            ]
        }"#;
        let models = parse_models_json(json);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "auto/deepseek-v4.1-flash");
        assert_eq!(models[0].context, 1_000_000);
        assert_eq!(models[0].levels, vec!["low", "high"]);
        assert_eq!(models[1].context, 262_144);
    }

    #[test]
    fn parses_models_string_array() {
        let json = r#"{"models": ["glm-5", "kimi-k2"]}"#;
        let models = parse_models_json(json);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "glm-5");
        assert_eq!(models[1].id, "kimi-k2");
    }
}
