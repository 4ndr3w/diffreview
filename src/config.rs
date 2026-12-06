//! Optional per-user configuration and model-setting precedence.
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::{ai, cli};

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    auto_split: bool,
    model: Model,
    forgejo: Forgejo,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Model {
    base_url: Option<String>,
    model: Option<String>,
    api_key: Option<String>,
    max_input: Option<usize>,
    plan_tokens: Option<u64>,
    summary_tokens: Option<u64>,
    concurrency: Option<usize>,
    graph_tokens: Option<u64>,
}

/// Credentials for forgejo pull requests, keyed by nothing: one instance's
/// token serves whichever pull request URL is opened.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Forgejo {
    token: Option<String>,
}

impl Config {
    pub fn load(explicit: Option<&Path>) -> Result<Self, String> {
        if let Some(path) = explicit {
            return Self::read(path, false);
        }
        let Some(root) = env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| env::home_dir().map(|home| home.join(".config")))
        else {
            return Ok(Self::default());
        };
        let path = root.join("diffreview");
        // Also accept the conventional config.toml within an app directory.
        if path.is_dir() {
            Self::read(&path.join("config.toml"), true)
        } else {
            Self::read(&path, true)
        }
    }

    fn read(path: &Path, optional: bool) -> Result<Self, String> {
        let fail = |message| {
            let mut safe_path = String::new();
            for c in path.to_string_lossy().chars() {
                if c.is_control() {
                    safe_path.extend(c.escape_default());
                } else {
                    safe_path.push(c);
                }
            }
            format!("config {safe_path}: {message}")
        };
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if optional && error.kind() == io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(fail(error.to_string())),
        };
        let config: Self = toml::from_str(&text).map_err(|error| {
            // TOML's display includes source text; it can contain credentials.
            let location = error.span().map_or_else(String::new, |span| {
                let offset = span.start.min(text.len());
                let line = text.as_bytes()[..offset]
                    .iter()
                    .filter(|&&b| b == b'\n')
                    .count()
                    + 1;
                format!(" near line {line}")
            });
            fail(format!("invalid TOML or setting{location}"))
        })?;
        for (name, zero) in [
            ("max_input", config.model.max_input == Some(0)),
            ("concurrency", config.model.concurrency == Some(0)),
            ("plan_tokens", config.model.plan_tokens == Some(0)),
            ("summary_tokens", config.model.summary_tokens == Some(0)),
            ("graph_tokens", config.model.graph_tokens == Some(0)),
        ] {
            if zero {
                return Err(fail(format!("model.{name} must be at least 1")));
            }
        }
        if let Some(model) = &config.model.model {
            // Route at load so a wrong vendor is reported with the config file,
            // not at the first model call.
            ai::target(model).map_err(fail)?;
        }
        Ok(config)
    }

    pub fn auto_split(&self, options: &cli::Options) -> bool {
        !options.ai.disabled && (options.analyze || self.auto_split)
    }

    /// The token for forgejo pull requests: the flag wins over the
    /// environment, which wins over the config file. Only if none of those
    /// sources was set do we look for a matching tea login.
    pub fn pr_token(&self, options: &cli::Options, pr: &crate::forgejo::PrRef) -> Option<String> {
        match self.pr_token_with(options, |key| env::var(key).ok()) {
            Some(token) => (!token.trim().is_empty()).then_some(token),
            None => crate::tea::token_for(&pr.host),
        }
    }

    fn pr_token_with(
        &self,
        options: &cli::Options,
        env: impl Fn(&str) -> Option<String>,
    ) -> Option<String> {
        options
            .pr_token
            .clone()
            .or_else(|| env("DIFFREVIEW_PR_TOKEN"))
            .or_else(|| self.forgejo.token.clone())
    }

    pub fn model(self, options: &cli::AiOptions) -> ai::Config {
        self.with_env(options, |key| env::var(key).ok())
    }

    fn with_env(
        self,
        options: &cli::AiOptions,
        env: impl Fn(&str) -> Option<String>,
    ) -> ai::Config {
        let defaults = ai::Config::default();
        let env = |key: &str| env(key).filter(|value| !value.trim().is_empty());
        // The app's own variables beat the standard ones, so a caller such as
        // the opencode plugin can redirect diffreview whatever the shell exports.
        let model = options
            .model
            .clone()
            .or_else(|| env("DIFFREVIEW_MODEL"))
            .or_else(|| env("OPENAI_MODEL"))
            .or(self.model.model)
            .or(defaults.model);
        // `api_key` replaces a named vendor's own key, so an OpenAI key that
        // happens to be exported must not be sent to, say, Anthropic.
        let uses_endpoint = model
            .as_deref()
            .is_none_or(|model| matches!(ai::target(model), Ok(ai::Target::Generic(_))));
        ai::Config {
            base_url: options
                .base_url
                .clone()
                .or_else(|| env("DIFFREVIEW_API_BASE"))
                .or_else(|| env("OPENAI_BASE_URL"))
                .or(self.model.base_url)
                .unwrap_or(defaults.base_url),
            api_key: options
                .api_key
                .clone()
                .or_else(|| env("DIFFREVIEW_API_KEY"))
                .or_else(|| env("OPENAI_API_KEY").filter(|_| uses_endpoint))
                .or(self.model.api_key)
                .unwrap_or(defaults.api_key),
            model,
            max_input: options
                .max_input
                .or(self.model.max_input)
                .unwrap_or(defaults.max_input),
            concurrency: options
                .concurrency
                .or(self.model.concurrency)
                .unwrap_or(defaults.concurrency),
            plan_tokens: self.model.plan_tokens.unwrap_or(defaults.plan_tokens),
            summary_tokens: self.model.summary_tokens.unwrap_or(defaults.summary_tokens),
            graph_tokens: self.model.graph_tokens.unwrap_or(defaults.graph_tokens),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_precedence_cli_over_env_over_toml_over_defaults() {
        let defaults = Config::default().with_env(&cli::AiOptions::default(), |_| None);
        assert_eq!(defaults.model, None);
        assert_eq!(defaults.max_input, 200_000);

        let parse = || {
            toml::from_str::<Config>(
                "[model]\nmodel = 'from-file'\nmax_input = 1000\nplan_tokens = 512\n\
                 graph_tokens = 300",
            )
            .unwrap()
        };
        let file = parse().with_env(&cli::AiOptions::default(), |_| None);
        assert_eq!(file.model.as_deref(), Some("from-file"));
        assert_eq!(file.max_input, 1000);
        let env = |key: &str| (key == "DIFFREVIEW_MODEL").then(|| "from-env".into());
        let resolved = parse().with_env(&cli::AiOptions::default(), env);
        assert_eq!(resolved.model.as_deref(), Some("from-env"));
        let cli = cli::AiOptions {
            model: Some("from-cli".into()),
            max_input: Some(99),
            ..Default::default()
        };
        let resolved = parse().with_env(&cli, env);
        assert_eq!(resolved.model.as_deref(), Some("from-cli"));
        assert_eq!(resolved.max_input, 99);
        assert_eq!(resolved.plan_tokens, 512);
        assert_eq!(resolved.graph_tokens, 300);
        assert_eq!(defaults.graph_tokens, 4_096);
    }

    #[test]
    fn standard_openai_variables_sit_between_our_own_and_the_file() {
        let resolve = |vars: &[(&str, &str)]| {
            toml::from_str::<Config>(
                "[model]\nbase_url = 'file-url'\nmodel = 'file-model'\napi_key = 'file-key'",
            )
            .unwrap()
            .with_env(&cli::AiOptions::default(), |key| {
                vars.iter()
                    .find(|(name, _)| *name == key)
                    .map(|(_, value)| value.to_string())
            })
        };
        let standard = [
            ("OPENAI_BASE_URL", "openai-url"),
            ("OPENAI_MODEL", "openai-model"),
            ("OPENAI_API_KEY", "openai-key"),
        ];
        let config = resolve(&standard);
        assert_eq!(config.base_url, "openai-url");
        assert_eq!(config.model.as_deref(), Some("openai-model"));
        assert_eq!(config.api_key, "openai-key");

        let mut both = standard.to_vec();
        both.extend([
            ("DIFFREVIEW_API_BASE", "own-url"),
            ("DIFFREVIEW_MODEL", "own-model"),
            ("DIFFREVIEW_API_KEY", "own-key"),
        ]);
        let config = resolve(&both);
        assert_eq!(config.base_url, "own-url");
        assert_eq!(config.model.as_deref(), Some("own-model"));
        assert_eq!(config.api_key, "own-key");

        // Blank counts as unset.
        assert_eq!(resolve(&[("OPENAI_API_KEY", " ")]).api_key, "file-key");
    }

    #[test]
    fn an_exported_openai_key_is_not_given_to_another_vendor() {
        let key_for = |model: &str| {
            let options = cli::AiOptions {
                model: Some(model.into()),
                ..Default::default()
            };
            Config::default()
                .with_env(&options, |key| {
                    (key == "OPENAI_API_KEY").then(|| "openai-key".into())
                })
                .api_key
        };
        assert_eq!(key_for("anthropic/claude-x"), "");
        assert_eq!(key_for("local-model"), "openai-key");
        assert_eq!(key_for("generic/org/model"), "openai-key");
    }

    #[test]
    fn the_pr_token_follows_flag_over_env_over_file() {
        let parse = || toml::from_str::<Config>("[forgejo]\ntoken = 'from-file'").unwrap();
        let options = cli::Options::default();
        // Nothing configured: no token, comments stay local.
        let empty = toml::from_str::<Config>("").unwrap();
        assert_eq!(empty.pr_token_with(&options, |_| None), None);
        // The file's token is found; a blank one counts as absent.
        let env = |key: &str| (key == "DIFFREVIEW_PR_TOKEN").then(|| "from-env".to_string());
        assert_eq!(
            parse().pr_token_with(&options, |_| None).as_deref(),
            Some("from-file")
        );
        let blank = toml::from_str::<Config>("[forgejo]\ntoken = '  '").unwrap();
        assert_eq!(
            blank.pr_token_with(&options, |_| None).as_deref(),
            Some("  ")
        );
        // The environment beats the file.
        assert_eq!(
            parse().pr_token_with(&options, env).as_deref(),
            Some("from-env")
        );
        // The flag beats everything.
        let options = cli::Options {
            pr_token: Some("from-cli".into()),
            ..Default::default()
        };
        assert_eq!(
            parse().pr_token_with(&options, env).as_deref(),
            Some("from-cli")
        );
    }
}
