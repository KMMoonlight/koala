use super::{LlmClient, LlmError, provider};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashSet;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedModel {
    pub id: String,
    pub effort: Option<ModelEffort>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelEffort {
    pub levels: Vec<String>,
    pub default: Option<String>,
}

impl ListedModel {
    pub fn named(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            effort: None,
        }
    }

    fn from_json(item: Value) -> Option<Self> {
        let id = item.get("id")?.as_str()?.to_owned();
        let effort = item
            .pointer("/effort/supported_levels")
            .or_else(|| item.get("supported_reasoning_levels"))
            .or_else(|| item.get("reasoning_efforts"))
            .and_then(Value::as_array)
            .map(|entries| {
                let mut levels = Vec::new();
                for entry in entries {
                    let level = entry.as_str().or_else(|| entry.get("effort")?.as_str());
                    if let Some(level) = level.filter(|s| valid_id(s))
                        && !levels.iter().any(|v| v == level)
                    {
                        levels.push(level.to_owned());
                    }
                }
                let default = item
                    .pointer("/effort/default_level")
                    .or_else(|| item.get("default_reasoning_level"))
                    .and_then(Value::as_str)
                    .filter(|s| levels.iter().any(|v| v == s))
                    .map(str::to_owned);
                ModelEffort { levels, default }
            });
        Some(Self { id, effort })
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && !id.chars().any(|c| c.is_whitespace() || c.is_control())
}

impl LlmClient {
    pub async fn list_model_names(&self) -> Result<Vec<String>, LlmError> {
        Ok(self
            .list_models()
            .await?
            .into_iter()
            .map(|m| m.id)
            .collect())
    }

    pub async fn list_models(&self) -> Result<Vec<ListedModel>, LlmError> {
        let connection = self.connection.read().unwrap().clone();
        let mut models: Vec<_> = if matches!(
            connection.provider.as_str(),
            "openai_compatible" | "deepseek"
        ) {
            #[derive(Deserialize)]
            struct ModelList {
                data: Vec<Value>,
            }
            let base = if connection.provider == "deepseek" && connection.base_url.is_empty() {
                "https://api.deepseek.com/v1"
            } else {
                connection.base_url.trim_end_matches('/')
            };
            let response = connection
                .authenticate(self.http.get(format!("{base}/models")))
                .send()
                .await?;
            let list: ModelList = response.error_for_status()?.json().await?;
            list.data
                .into_iter()
                .filter_map(ListedModel::from_json)
                .collect()
        } else {
            provider::list_model_names(&connection)
                .await?
                .into_iter()
                .map(ListedModel::named)
                .collect()
        };
        let mut seen = HashSet::new();
        models.retain(|m| valid_id(&m.id) && seen.insert(m.id.clone()));
        if models.is_empty() {
            return Err(LlmError::ModelList("provider returned no usable model IDs"));
        }
        Ok(models)
    }
}
