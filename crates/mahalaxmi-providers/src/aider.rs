use async_trait::async_trait;
use mahalaxmi_core::config::{AiderConfig, MahalaxmiConfig, ModelConfig};
use mahalaxmi_core::error::MahalaxmiError;
use mahalaxmi_core::i18n::messages::keys;
use mahalaxmi_core::i18n::I18nService;
use mahalaxmi_core::types::{ProcessCommand, ProviderId};
use mahalaxmi_core::MahalaxmiResult;
use std::path::Path;

use crate::credentials::{AuthMethod, AuthMode, CredentialSpec, ProviderStatus};
use crate::markers::OutputMarkers;
use crate::metadata::{find_binary, parse_version_from_output, version_meets_minimum, ProviderMetadata};
use crate::traits::AiProvider;
use crate::types::{CostTier, Proficiency, ProviderCapabilities, TaskType};

#[derive(Clone)]
/// AI provider for Aider CLI.
pub struct AiderProvider {
    id: ProviderId,
    capabilities: ProviderCapabilities,
    markers: OutputMarkers,
    cli_binary: String,
    metadata: ProviderMetadata,
    config: AiderConfig,
}

impl AiderProvider {
    pub fn new() -> Self {
        Self {
            id: ProviderId::new("aider-cli"),
            capabilities: ProviderCapabilities {
                supports_streaming: true,
                supports_agent_teams: true,
                supports_tool_use: true,
                max_context_tokens: 128_000,
                cost_tier: CostTier::Medium,
                avg_latency_ms: 2000,
                supports_concurrent_sessions: true,
                task_proficiency: {
                    let mut m = std::collections::HashMap::new();
                    m.insert(TaskType::CodeGeneration, Proficiency::Excellent);
                    m.insert(TaskType::Refactoring, Proficiency::Excellent);
                    m.insert(TaskType::General, Proficiency::Good);
                    m
                },
                supports_local_only: false,
                supports_web_search: true,
                supports_structured_output: false,
            },
            markers: OutputMarkers::new(
                r"AIDER_COMPLETE",
                r"(?i)(error|fatal|failed)",
                r"(>\s*$|waiting for input)",
            )
            .expect("Aider markers are valid regex"),
            metadata: ProviderMetadata::new("pip install aider-chat")
                .with_install_url("https://aider.chat")
                .with_test_args(vec!["--version".to_string()])
                .with_auth_mode(AuthMode::ApiKey {
                    env_var: "OPENAI_API_KEY".to_string(),
                })
                .with_config_file("~/.aider.conf.yml")
                .with_min_version("0.40.0"),
            cli_binary: "aider".to_string(),
            config: AiderConfig::default(),
        }
    }

    pub fn from_mahalaxmi_config(mahalaxmi_config: &MahalaxmiConfig) -> Self {
        let mut provider = Self::new();
        provider.config = mahalaxmi_config.aider.clone();
        provider
    }

    /// Check if the Aider CLI binary exists and meets the minimum version.
    ///
    /// Returns [`ProviderStatus::NotInstalled`] when the binary is absent,
    /// [`ProviderStatus::VersionTooOld`] when the installed version is below
    /// the minimum (0.40.0), [`ProviderStatus::Error`] on subprocess failure,
    /// or [`ProviderStatus::Ready`] otherwise.
    pub fn get_status(&self) -> ProviderStatus {
        if find_binary(&self.cli_binary).is_none() {
            return ProviderStatus::NotInstalled;
        }

        let output = match std::process::Command::new(&self.cli_binary)
            .arg("--version")
            .output()
        {
            Ok(o) => o,
            Err(e) => return ProviderStatus::Error(format!("failed to run aider --version: {e}")),
        };

        let raw = String::from_utf8_lossy(&output.stdout);
        let version_str = raw.trim();

        match parse_version_from_output(version_str) {
            None => {
                tracing::warn!(
                    version = version_str,
                    "aider: could not parse version string; skipping version gate"
                );
                ProviderStatus::Ready
            }
            Some(found) => {
                const MIN: (u32, u32, u32) = (0, 40, 0);
                if !version_meets_minimum(found, MIN) {
                    ProviderStatus::VersionTooOld(format!(
                        "aider {}.{}.{} is older than required 0.40.0",
                        found.0, found.1, found.2
                    ))
                } else {
                    ProviderStatus::Ready
                }
            }
        }
    }

    fn select_best_model(&self) -> Option<ModelConfig> {
        if !self.config.auto_select.enabled {
            if let Some(ref selected_id) = self.config.selected_model {
                return self
                    .config
                    .models
                    .iter()
                    .find(|m| m.id == *selected_id && m.enabled)
                    .cloned();
            }
        }

        let mut best_model: Option<ModelConfig> = None;
        let mut highest_score = -1.0;

        for model in &self.config.models {
            if !model.enabled {
                continue;
            }

            let cost_score = match model.tier {
                mahalaxmi_core::config::ModelTier::Free => 1.0,
                mahalaxmi_core::config::ModelTier::Tier1 => 0.7,
                mahalaxmi_core::config::ModelTier::Tier1_5 => 0.5,
                mahalaxmi_core::config::ModelTier::Tier3 => 0.2,
            };

            let performance_score = if model.id.contains("fast") || model.id.contains("haiku") {
                0.9
            } else {
                0.6
            };
            let quality_score = if model.id.contains("sonnet-3.5") || model.id.contains("gpt-4o") {
                0.95
            } else {
                0.8
            };

            let score = (cost_score * self.config.auto_select.cost_weight)
                + (performance_score * self.config.auto_select.performance_weight)
                + (quality_score * self.config.auto_select.quality_weight);

            if score > highest_score {
                highest_score = score;
                best_model = Some(model.clone());
            }
        }

        best_model.or_else(|| self.config.models.iter().find(|m| m.enabled).cloned())
    }
}

impl Default for AiderProvider {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl AiProvider for AiderProvider {
    fn name(&self) -> &str {
        "Aider"
    }

    fn id(&self) -> &ProviderId {
        &self.id
    }

    fn cli_binary(&self) -> &str {
        &self.cli_binary
    }

    fn metadata(&self) -> &ProviderMetadata {
        &self.metadata
    }

    fn build_command(&self, working_dir: &Path, prompt: &str) -> MahalaxmiResult<ProcessCommand> {
        let model = self.select_best_model();
        let mut command = ProcessCommand::new(&self.cli_binary)
            .arg("--no-git")
            .arg("--message")
            .arg(prompt)
            .working_dir(working_dir);

        if let Some(ref m) = model {
            command = command.arg("--model").arg(&m.id);
            if let Some(ref opt_cfg) = m.optimal_config {
                command = command.arg("--config").arg(opt_cfg);
            }
        }

        if let Some(api_key) = &self.config.anthropic_api_key {
            command = command.env_var("ANTHROPIC_API_KEY", api_key);
        }
        if let Some(api_key) = &self.config.openai_api_key {
            command = command.env_var("OPENAI_API_KEY", api_key);
        }

        Ok(command)
    }

    async fn validate_credentials(&self, i18n: &I18nService) -> MahalaxmiResult<()> {
        if self.config.anthropic_api_key.is_some() || self.config.openai_api_key.is_some() {
            return Ok(());
        }

        if std::env::var("ANTHROPIC_API_KEY").is_ok() || std::env::var("OPENAI_API_KEY").is_ok() {
            return Ok(());
        }

        Err(MahalaxmiError::provider(
            i18n,
            keys::provider::CREDENTIALS_MISSING,
            &[
                ("provider", "Aider"),
                ("env_var", "ANTHROPIC_API_KEY or OPENAI_API_KEY"),
            ],
        ))
    }

    fn credential_requirements(&self) -> Vec<CredentialSpec> {
        vec![
            CredentialSpec {
                method: AuthMethod::ApiKey,
                env_var_name: Some("ANTHROPIC_API_KEY".to_string()),
                description_key: String::from("credential-anthropic-api-key"),
                required: false,
            },
            CredentialSpec {
                method: AuthMethod::ApiKey,
                env_var_name: Some("OPENAI_API_KEY".to_string()),
                description_key: String::from("credential-openai-api-key"),
                required: false,
            },
        ]
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.capabilities
    }

    fn output_markers(&self) -> &OutputMarkers {
        &self.markers
    }

    fn apply_model_override(&mut self, model_id: Option<String>) {
        self.config.selected_model = model_id;
    }

    fn configure(&self, config: &mahalaxmi_core::config::MahalaxmiConfig) -> Box<dyn AiProvider> {
        Box::new(Self::from_mahalaxmi_config(config))
    }

    fn clone_box(&self) -> Box<dyn AiProvider> {
        Box::new(self.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check_version_string(version_str: &str) -> ProviderStatus {
        const MIN: (u32, u32, u32) = (0, 40, 0);
        match parse_version_from_output(version_str) {
            None => ProviderStatus::Ready,
            Some(found) => {
                if !version_meets_minimum(found, MIN) {
                    ProviderStatus::VersionTooOld(format!(
                        "aider {}.{}.{} is older than required 0.40.0",
                        found.0, found.1, found.2
                    ))
                } else {
                    ProviderStatus::Ready
                }
            }
        }
    }

    #[test]
    fn version_0_39_0_is_too_old() {
        assert!(matches!(
            check_version_string("aider v0.39.0"),
            ProviderStatus::VersionTooOld(_)
        ));
    }

    #[test]
    fn version_0_40_0_is_acceptable() {
        assert!(matches!(
            check_version_string("0.40.0"),
            ProviderStatus::Ready
        ));
    }

    #[test]
    fn version_1_2_3_is_acceptable() {
        assert!(matches!(
            check_version_string("1.2.3"),
            ProviderStatus::Ready
        ));
    }

    #[test]
    fn unparseable_version_is_acceptable() {
        assert!(matches!(
            check_version_string("dev-build-abc"),
            ProviderStatus::Ready
        ));
    }
}
