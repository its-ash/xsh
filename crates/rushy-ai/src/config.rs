//! `ai.toml`: provider choice, credentials, and context settings.
//!
//! ```toml
//! [default]
//! provider = "openai"
//! model = "gpt-4o-mini"
//! temperature = 0.2
//! max_context_tokens = 8000
//!
//! [providers.openai]
//! api_key = { keyring = "xsh-openai" }   # or { env = "OPENAI_API_KEY" }
//!
//! [providers.ollama]
//! base_url = "http://localhost:11434"
//! model = "llama3.1:8b"
//!
//! [providers.custom]                      # any OpenAI-compatible service
//! base_url = "http://127.0.0.1:9694/v1"  # models load from <base_url>/models
//! model = "my-model"
//! ```

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use serde::Deserialize;
use url::Url;
use zeroize::Zeroize as _;

use crate::{Error, Result};

/// Default Anthropic model.
pub const ANTHROPIC_MODEL: &str = "claude-sonnet-4-5-20250929";
/// Default OpenAI model.
pub const OPENAI_MODEL: &str = "gpt-5-mini";
/// Default Ollama model.
pub const OLLAMA_MODEL: &str = "llama3.1:8b";

/// Well-known models of `provider`, newest first, for completion and the app.
/// Any other name the service accepts works too.
#[must_use]
pub fn known_models(provider: &str) -> &'static [&'static str] {
    match provider {
        "anthropic" => &[
            "claude-sonnet-4-5-20250929",
            "claude-opus-4-5-20251101",
            "claude-haiku-4-5-20251001",
            "claude-sonnet-4-20250514",
            "claude-opus-4-20250514",
            "claude-3-7-sonnet-20250219",
        ],
        "openai" => &[
            "gpt-5",
            "gpt-5-mini",
            "gpt-4.1",
            "gpt-4.1-mini",
            "gpt-4o",
            "gpt-4o-mini",
            "o4-mini",
            "o3",
        ],
        "ollama" => &[OLLAMA_MODEL],
        _ => &[],
    }
}

/// A secret string that never appears in `Debug` or `Display` output and is
/// zeroized on drop.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Drop for Secret {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl Secret {
    /// Wraps a secret.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The secret value; keep it out of logs.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// Where an API key comes from.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum KeySpec {
    /// `{ keyring = "service" }`: the OS keychain entry `service` / `rushy`.
    Keyring {
        /// Keychain service name.
        keyring: String,
    },
    /// `{ env = "VAR" }`: an environment variable.
    Env {
        /// Variable name.
        env: String,
    },
}

impl fmt::Debug for KeySpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Keyring { keyring } => write!(f, "KeySpec::Keyring({keyring:?})"),
            Self::Env { env } => write!(f, "KeySpec::Env({env:?})"),
        }
    }
}

impl KeySpec {
    /// Reads the key using `std::env::var` for [`Self::Env`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::NoApiKey`] when the entry or variable is missing.
    pub fn resolve(&self, provider: &str) -> Result<Secret> {
        self.resolve_with_env(provider, |k| std::env::var(k).ok())
    }

    /// Reads the key, consulting `env_lookup` for [`Self::Env`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::NoApiKey`] when the entry or variable is missing.
    pub fn resolve_with_env<F>(&self, provider: &str, mut env_lookup: F) -> Result<Secret>
    where
        F: FnMut(&str) -> Option<String>,
    {
        match self {
            Self::Keyring { keyring } => keyring::Entry::new(keyring, "xsh")?
                .get_password()
                .map(Secret::new)
                .map_err(|e| match e {
                    keyring::Error::NoEntry => Error::NoApiKey(format!(
                        "{provider}; store a key in OS keychain entry `{keyring}` (account `xsh`) or configure an env var in ai.toml"
                    )),
                    other => other.into(),
                }),
            Self::Env { env } => env_lookup(env)
                .filter(|v| !v.is_empty())
                .map(Secret::new)
                .ok_or_else(|| {
                    Error::NoApiKey(format!(
                        "{provider}; set `{env}`, or configure `[providers.{provider}].api_key` in ai.toml or the OS keychain"
                    ))
                }),
        }
    }
}

/// Stores an API key in the Keychain entry `service` / `xsh`, the entry that
/// [`KeySpec::Keyring`] reads.
///
/// # Errors
///
/// Fails if the Keychain rejects the write.
pub fn store_api_key(service: &str, key: &Secret) -> Result<()> {
    keyring::Entry::new(service, "xsh")?.set_password(key.expose())?;
    Ok(())
}

/// Removes the Keychain entry `service` / `xsh`. A missing entry is not an error.
///
/// # Errors
///
/// Fails if the Keychain rejects the removal.
pub fn delete_api_key(service: &str) -> Result<()> {
    match keyring::Entry::new(service, "xsh")?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

const fn default_timeout_secs() -> u64 {
    120
}

/// `[default]`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Defaults {
    /// `openai`, `anthropic`, `ollama`, or `custom`.
    pub provider: String,
    /// Model override for the chosen provider.
    pub model: Option<String>,
    /// Optional separate model used for the second-opinion safety review.
    #[serde(default)]
    pub review_model: Option<String>,
    /// Sampling temperature.
    pub temperature: f32,
    /// Context budget in tokens (about 4 bytes per token).
    pub max_context_tokens: u32,
    /// Output token limit.
    pub max_tokens: u32,
    /// HTTP request timeout in seconds.
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    /// Ask the model for a second-opinion safety review of every command.
    pub safety_review: bool,
    /// Ask before every agent step.
    pub approve_each_step: bool,
    /// Run every agent without questions and with the longer step limit. The
    /// safety checks stay on.
    pub autopilot: bool,
}

impl Default for Defaults {
    fn default() -> Self {
        Self {
            provider: "openai".into(),
            model: None,
            review_model: None,
            temperature: 0.2,
            max_context_tokens: 8_000,
            max_tokens: 1_024,
            timeout_secs: default_timeout_secs(),
            safety_review: true,
            approve_each_step: true,
            autopilot: false,
        }
    }
}

/// `[providers.<name>]`.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderConfig {
    /// API key source.
    pub api_key: Option<KeySpec>,
    /// Endpoint override.
    pub base_url: Option<String>,
    /// Model for this provider.
    pub model: Option<String>,
}

impl ProviderConfig {
    /// Base address of the `custom` provider, from `base_url`.
    #[must_use]
    pub fn chat_base(&self) -> Option<String> {
        endpoint_base(self.base_url.as_deref()?).map(String::from)
    }
}

/// Validates that `raw` uses `https://`, or `http://` only for localhost.
pub(crate) fn validate_url(raw: &str) -> Result<Url> {
    let url = Url::parse(raw.trim()).map_err(|_| Error::Url(raw.to_owned()))?;
    let local = matches!(
        url.host_str(),
        Some("localhost" | "127.0.0.1" | "::1" | "[::1]")
    );
    match url.scheme() {
        "https" => Ok(url),
        "http" if local => Ok(url),
        _ => Err(Error::Url(raw.to_owned())),
    }
}

/// Base address of an OpenAI-compatible endpoint. `/v1`, `/v1/`, and
/// `/v1/models` all give `/v1/`.
pub(crate) fn endpoint_base(raw: &str) -> Option<Url> {
    let mut url = Url::parse(raw.trim()).ok()?;
    url.set_query(None);
    url.set_fragment(None);
    let path = url.path().trim_end_matches('/');
    let path = format!("{}/", path.strip_suffix("/models").unwrap_or(path));
    url.set_path(&path);
    Some(url)
}

/// `[context]`: what each request includes.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[allow(clippy::struct_excessive_bools, reason = "independent TOML switches")]
pub struct ContextConfig {
    /// Depth-1 listing of the working directory.
    pub listing: bool,
    /// `$SHELL`.
    pub shell: bool,
    /// Active bundle names.
    pub bundles: bool,
    /// Number of recent history commands (0 disables).
    pub history: usize,
    /// `git status --short` in `ai fix`.
    pub git_status: bool,
}

impl Default for ContextConfig {
    fn default() -> Self {
        Self {
            listing: true,
            shell: true,
            bundles: true,
            history: 20,
            git_status: true,
        }
    }
}

/// The whole `ai.toml`.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AiConfig {
    /// Defaults.
    pub default: Defaults,
    /// Per-provider settings.
    pub providers: BTreeMap<String, ProviderConfig>,
    /// Context injection.
    pub context: ContextConfig,
}

impl AiConfig {
    /// Loads `path`, or defaults when it does not exist.
    ///
    /// # Errors
    ///
    /// Fails with a located error when the file is invalid.
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(rushy_config::parse_toml(path, &text)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    /// Settings for `name`, or empty ones.
    #[must_use]
    pub fn provider(&self, name: &str) -> ProviderConfig {
        self.providers.get(name).cloned().unwrap_or_default()
    }

    /// Validates settings ranges, provider name, and configured URLs.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnknownProvider`], [`Error::InvalidConfig`], or
    /// [`Error::Url`] when a setting is invalid.
    pub fn validate(&self) -> Result<()> {
        if !matches!(
            self.default.provider.as_str(),
            "openai" | "anthropic" | "ollama" | "custom"
        ) {
            return Err(Error::UnknownProvider(self.default.provider.clone()));
        }
        if !self.default.temperature.is_finite() || !(0.0..=2.0).contains(&self.default.temperature)
        {
            return Err(Error::InvalidConfig(format!(
                "default.temperature ({}) must be between 0.0 and 2.0",
                self.default.temperature
            )));
        }
        if self.default.max_context_tokens < 512 {
            return Err(Error::InvalidConfig(format!(
                "default.max_context_tokens ({}) must be at least 512",
                self.default.max_context_tokens
            )));
        }
        if self.default.max_tokens == 0 {
            return Err(Error::InvalidConfig(
                "default.max_tokens must be greater than 0".into(),
            ));
        }
        if self.default.timeout_secs < 5 {
            return Err(Error::InvalidConfig(format!(
                "default.timeout_secs ({}) must be at least 5 seconds",
                self.default.timeout_secs
            )));
        }
        for p in self.providers.values() {
            if let Some(raw) = &p.base_url {
                validate_url(raw)?;
            }
        }
        if self.default.provider == "custom"
            && let Some(raw) = self.provider("custom").base_url.as_deref()
        {
            let base = endpoint_base(raw).ok_or_else(|| Error::Url(raw.to_owned()))?;
            validate_url(base.as_str())?;
        }
        Ok(())
    }

    /// Model for `name`: `[default].model` when `name` is the default
    /// provider, else `[providers.name].model`, else the built-in default.
    #[must_use]
    pub fn model(&self, name: &str) -> String {
        let fallback = match name {
            "anthropic" => ANTHROPIC_MODEL,
            "ollama" => OLLAMA_MODEL,
            "custom" => "",
            _ => OPENAI_MODEL,
        };
        self.provider(name)
            .model
            .or_else(|| {
                self.default
                    .model
                    .clone()
                    .filter(|_| self.default.provider == name)
            })
            .unwrap_or_else(|| fallback.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_spec_example_and_redacts() -> Result<()> {
        let text = r#"
[default]
provider = "openai"
model = "gpt-4o-mini"
temperature = 0.2
max_context_tokens = 8000

[providers.openai]
api_key = { keyring = "xsh-openai" }

[providers.ollama]
base_url = "http://localhost:11434"
model = "llama3.1:8b"
"#;
        let cfg: AiConfig = rushy_config::parse_toml(Path::new("ai.toml"), text)?;
        assert_eq!(cfg.model("openai"), "gpt-4o-mini");
        assert_eq!(cfg.model("ollama"), "llama3.1:8b");
        assert_eq!(cfg.model("anthropic"), ANTHROPIC_MODEL);
        assert!(known_models("anthropic").contains(&ANTHROPIC_MODEL));
        assert!(known_models("openai").contains(&OPENAI_MODEL));
        assert!(known_models("custom").is_empty());
        assert_eq!(
            cfg.provider("openai").api_key,
            Some(KeySpec::Keyring {
                keyring: "xsh-openai".into()
            })
        );
        assert_eq!(
            format!("{:?}", Secret::new("sk-live-123")),
            "Secret(<redacted>)"
        );
        assert_eq!(cfg.default.timeout_secs, 120);
        assert_eq!(cfg.default.review_model, None);
        cfg.validate()?;
        Ok(())
    }

    #[test]
    fn validate_checks_ranges_provider_and_urls() {
        let mut cfg = AiConfig::default();
        assert!(cfg.validate().is_ok());

        cfg.default.temperature = 2.5;
        assert!(matches!(cfg.validate(), Err(Error::InvalidConfig(_))));
        cfg.default.temperature = -0.1;
        assert!(matches!(cfg.validate(), Err(Error::InvalidConfig(_))));
        cfg.default.temperature = f32::NAN;
        assert!(matches!(cfg.validate(), Err(Error::InvalidConfig(_))));
        cfg.default.temperature = 0.2;

        cfg.default.max_context_tokens = 256;
        assert!(matches!(cfg.validate(), Err(Error::InvalidConfig(_))));
        cfg.default.max_context_tokens = 8_000;

        cfg.default.timeout_secs = 2;
        assert!(matches!(cfg.validate(), Err(Error::InvalidConfig(_))));
        cfg.default.timeout_secs = 60;

        cfg.default.provider = "bogus".into();
        assert!(matches!(cfg.validate(), Err(Error::UnknownProvider(_))));
        cfg.default.provider = "openai".into();

        cfg.providers.insert(
            "openai".into(),
            ProviderConfig {
                base_url: Some("http://insecure.example.com/v1".into()),
                ..ProviderConfig::default()
            },
        );
        assert!(matches!(cfg.validate(), Err(Error::Url(_))));
    }

    #[test]
    fn key_spec_resolve_with_env_reports_exact_var_name() {
        let spec = KeySpec::Env {
            env: "MY_CUSTOM_API_KEY".into(),
        };
        let err = spec
            .resolve_with_env("openai", |_| None)
            .expect_err("missing env var");
        assert!(err.to_string().contains("MY_CUSTOM_API_KEY"), "{err}");

        let secret = spec
            .resolve_with_env("openai", |k| {
                (k == "MY_CUSTOM_API_KEY").then(|| "sk-test-value".into())
            })
            .expect("resolved");
        assert_eq!(secret.expose(), "sk-test-value");
    }
}
