use mahalaxmi_core::error::MahalaxmiError;
use mahalaxmi_core::i18n::messages::keys;
use mahalaxmi_core::i18n::I18nService;
use mahalaxmi_core::types::{ProcessCommand, TerminalConfig, TerminalId};
use mahalaxmi_core::MahalaxmiResult;
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use tracing::info;

use crate::terminal::ManagedTerminal;

/// POSIX / cross-platform env vars that are safe to inherit from the host.
///
/// These are the only variables copied from the orchestrator's environment
/// into each spawned worker process. All other inherited variables are
/// discarded to prevent API keys, session tokens, and other secrets from
/// leaking between concurrent workers.
const ENV_WHITELIST: &[&str] = &[
    "PATH", "HOME", "USER", "LOGNAME", "TERM", "LANG", "LC_ALL", "TMPDIR",
];

/// Windows-specific host vars forwarded so CLI tools can find their
/// configuration and data directories.
#[cfg(target_os = "windows")]
const ENV_WHITELIST_WINDOWS: &[&str] = &["USERPROFILE", "APPDATA", "LOCALAPPDATA"];

/// Build the environment for a spawned worker child process.
///
/// The result contains:
/// 1. Whitelisted host vars present in the current process environment.
/// 2. Explicitly provided `explicit_vars`, which override whitelist values
///    when a key appears in both (e.g. the caller may supply a custom HOME).
///
/// Nothing from the host environment outside the whitelist is forwarded, so
/// secrets present in the orchestrator environment are never visible to
/// worker processes.
fn build_child_env<K, V>(explicit_vars: impl IntoIterator<Item = (K, V)>) -> Vec<(String, String)>
where
    K: AsRef<str>,
    V: AsRef<str>,
{
    let mut env: Vec<(String, String)> = ENV_WHITELIST
        .iter()
        .filter_map(|key| std::env::var(key).ok().map(|val| (key.to_string(), val)))
        .collect();

    #[cfg(target_os = "windows")]
    for key in ENV_WHITELIST_WINDOWS {
        if let Ok(val) = std::env::var(key) {
            env.push((key.to_string(), val));
        }
    }

    for (k, v) in explicit_vars {
        let key = k.as_ref().to_string();
        let value = v.as_ref().to_string();
        if let Some(pos) = env.iter().position(|(ek, _)| ek == &key) {
            env[pos].1 = value;
        } else {
            env.push((key, value));
        }
    }

    env
}

/// Spawns PTY processes from `ProcessCommand` specifications.
pub struct PtySpawner;

impl PtySpawner {
    /// Spawn a new PTY terminal running the given command.
    ///
    /// Returns a `ManagedTerminal` that wraps the PTY pair and provides
    /// read/write access to the terminal streams.
    pub fn spawn(
        command: &ProcessCommand,
        config: &TerminalConfig,
        terminal_id: TerminalId,
        i18n: &I18nService,
    ) -> MahalaxmiResult<ManagedTerminal> {
        let pty_system = native_pty_system();

        let pty_size = PtySize {
            rows: config.rows,
            cols: config.cols,
            pixel_width: 0,
            pixel_height: 0,
        };

        let pair = pty_system.openpty(pty_size).map_err(|e| {
            MahalaxmiError::pty(i18n, keys::pty::OPEN_FAILED, &[("reason", &e.to_string())])
        })?;

        let mut cmd = CommandBuilder::new(&command.program);
        for arg in &command.args {
            cmd.arg(arg);
        }

        cmd.env_clear();
        for (key, value) in build_child_env(&command.env) {
            cmd.env(key, value);
        }

        if let Some(dir) = &command.working_dir {
            cmd.cwd(dir);
        }

        let child = pair.slave.spawn_command(cmd).map_err(|e| {
            MahalaxmiError::pty(
                i18n,
                keys::pty::SPAWN_FAILED,
                &[("program", &command.program), ("reason", &e.to_string())],
            )
        })?;

        info!(
            terminal_id = %terminal_id,
            program = %command.program,
            "PTY process spawned"
        );

        ManagedTerminal::new(terminal_id, pair, child, config.clone(), i18n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_map(vars: Vec<(String, String)>) -> std::collections::HashMap<String, String> {
        vars.into_iter().collect()
    }

    /// (a) A synthetic secret var set in the parent must NOT appear in child env.
    #[test]
    fn strips_non_whitelisted_var() {
        unsafe {
            std::env::set_var("SECRET_VAR_MAHALAXMI_TEST", "super-secret-value");
        }

        let env = env_map(build_child_env::<&str, &str>(std::iter::empty()));

        unsafe {
            std::env::remove_var("SECRET_VAR_MAHALAXMI_TEST");
        }

        assert!(
            !env.contains_key("SECRET_VAR_MAHALAXMI_TEST"),
            "SECRET_VAR_MAHALAXMI_TEST must not leak into child env"
        );
    }

    /// (b) PATH must always be present so spawned AI CLI tools can locate binaries.
    #[test]
    fn preserves_path() {
        let original = std::env::var("PATH").unwrap_or_default();
        let test_path = if original.is_empty() {
            "/usr/bin:/bin".to_string()
        } else {
            original.clone()
        };
        unsafe {
            std::env::set_var("PATH", &test_path);
        }

        let env = env_map(build_child_env::<&str, &str>(std::iter::empty()));

        if !original.is_empty() {
            unsafe {
                std::env::set_var("PATH", &original);
            }
        }

        assert!(env.contains_key("PATH"), "PATH must be present in child env");
        assert_eq!(env["PATH"], test_path, "PATH value must match parent");
    }

    /// (c) Env vars explicitly injected via command.env must appear in child env.
    #[test]
    fn explicit_vars_are_injected() {
        let explicit = vec![
            ("ANTHROPIC_API_KEY", "sk-ant-test-key"),
            ("MY_CUSTOM_VAR", "custom-value"),
        ];

        let env = env_map(build_child_env(explicit));

        assert_eq!(
            env.get("ANTHROPIC_API_KEY").map(String::as_str),
            Some("sk-ant-test-key"),
            "ANTHROPIC_API_KEY must be present with injected value"
        );
        assert_eq!(
            env.get("MY_CUSTOM_VAR").map(String::as_str),
            Some("custom-value"),
            "MY_CUSTOM_VAR must be present with injected value"
        );
    }
}
