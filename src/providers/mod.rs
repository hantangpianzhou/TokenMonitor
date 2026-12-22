//! Provider data-source adapters: one per AI coding tool.

pub mod antigravity;
pub mod atomcode;
pub mod claude;
pub mod codearts;
pub mod codebuddy;
pub mod codex;
pub mod deepseek;
pub mod gemini;
pub mod openclaw;
pub mod opencode;
pub mod pi;
pub mod qoder;
pub mod qwenwork;
mod roots;
mod source;
pub mod teleagent;
pub mod trae;
pub mod workbuddy;

pub use source::{FileStates, ProviderConfig, ProviderError, ProviderSource, ScanOutput};

use crate::core::model::Provider;

/// All providers TokenMonitor can track, in display order.
pub fn all_providers() -> [Provider; 16] {
    Provider::ALL
}

/// Default scan configs for every provider.
pub fn default_configs() -> Vec<ProviderConfig> {
    Provider::ALL
        .into_iter()
        .map(ProviderConfig::for_provider)
        .collect()
}

/// Build source adapters for the enabled configs.
pub fn build_sources(configs: &[ProviderConfig]) -> Vec<Box<dyn ProviderSource>> {
    configs
        .iter()
        .filter(|c| c.enabled)
        .map(|c| match c.provider {
            Provider::Claude => {
                Box::new(claude::ClaudeSource::new(c.clone())) as Box<dyn ProviderSource>
            }
            Provider::Codex => {
                Box::new(codex::CodexSource::new(c.clone())) as Box<dyn ProviderSource>
            }
            Provider::Gemini => {
                Box::new(gemini::GeminiSource::new(c.clone())) as Box<dyn ProviderSource>
            }
            Provider::Antigravity => {
                Box::new(antigravity::AntigravitySource::new(c.clone())) as Box<dyn ProviderSource>
            }
            Provider::Codebuddy => {
                Box::new(codebuddy::CodebuddySource::new(c.clone())) as Box<dyn ProviderSource>
            }
            Provider::Workbuddy => {
                Box::new(workbuddy::WorkbuddySource::new(c.clone())) as Box<dyn ProviderSource>
            }
            Provider::OpenCode => {
                Box::new(opencode::OpenCodeSource::new(c.clone())) as Box<dyn ProviderSource>
            }
            Provider::Qoder => {
                Box::new(qoder::QoderSource::new(c.clone())) as Box<dyn ProviderSource>
            }
            Provider::OpenClaw => {
                Box::new(openclaw::OpenClawSource::new(c.clone())) as Box<dyn ProviderSource>
            }
            Provider::DeepSeek => {
                Box::new(deepseek::DeepSeekSource::new(c.clone())) as Box<dyn ProviderSource>
            }
            Provider::Pi => Box::new(pi::PiSource::new(c.clone())) as Box<dyn ProviderSource>,
            Provider::Trae => Box::new(trae::TraeSource::new(c.clone())) as Box<dyn ProviderSource>,
            Provider::AtomCode => {
                Box::new(atomcode::AtomCodeSource::new(c.clone())) as Box<dyn ProviderSource>
            }
            Provider::CodeArts => {
                Box::new(codearts::CodeArtsSource::new(c.clone())) as Box<dyn ProviderSource>
            }
            Provider::TeleAgent => {
                Box::new(teleagent::TeleAgentSource::new(c.clone())) as Box<dyn ProviderSource>
            }
            Provider::QwenWork => {
                Box::new(qwenwork::QwenWorkSource::new(c.clone())) as Box<dyn ProviderSource>
            }
        })
        .collect()
}
