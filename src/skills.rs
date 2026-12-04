//! Agent Skills payload generation.
//!
//! `get_agent_skills` and `pcms skills` share this renderer so an MCP
//! client and a local agent receive the same current-machine guidance.
//! The payload is one standards-shaped skill directory:
//! `pcms/SKILL.md`, with YAML frontmatter followed by Markdown
//! instructions. Configuration values that describe the current safety
//! posture are included; the bearer token never is.

use crate::config::{Config, SafetyConfig, ShellMode};
use serde_json::{json, Value};
use std::path::PathBuf;

pub const SKILL_NAME: &str = "pcms";
pub const SKILL_PATH: &str = "pcms/SKILL.md";

struct SkillContext {
    config_loaded: bool,
    config_path: PathBuf,
    state_dir: PathBuf,
    host: String,
    port: u16,
    safety: SafetyConfig,
    max_shell_timeout: u64,
    max_read_bytes: u64,
    max_write_bytes: u64,
    max_download_bytes: u64,
    max_shell_output_bytes: u64,
    max_process_output_bytes: u64,
    tunnel_enabled: bool,
    tunnel_mcp_url: Option<String>,
}

impl SkillContext {
    fn from_config(config: &Config) -> Self {
        Self {
            config_loaded: true,
            config_path: config.config_path(),
            state_dir: config.state_dir.clone(),
            host: config.host.clone(),
            port: config.port,
            safety: config.safety.clone(),
            max_shell_timeout: config.max_shell_timeout,
            max_read_bytes: config.max_read_bytes,
            max_write_bytes: config.max_write_bytes,
            max_download_bytes: config.max_download_bytes,
            max_shell_output_bytes: config.max_shell_output_bytes,
            max_process_output_bytes: config.max_process_output_bytes,
            tunnel_enabled: config.tunnel.enabled,
            tunnel_mcp_url: crate::tunnel::info(config).mcp_url,
        }
    }

    fn defaults() -> Self {
        let home = crate::config::home_dir().unwrap_or_else(|_| PathBuf::from("~"));
        let config_dir = crate::config::config_dir(&home);
        Self {
            config_loaded: false,
            config_path: config_dir.join(crate::config::CONFIG_FILE_NAME),
            state_dir: crate::config::state_dir(&home),
            host: "127.0.0.1".to_string(),
            port: 8765,
            safety: SafetyConfig::default(),
            max_shell_timeout: 600,
            max_read_bytes: 50 * 1024 * 1024,
            max_write_bytes: 50 * 1024 * 1024,
            max_download_bytes: 2 * 1024 * 1024 * 1024,
            max_shell_output_bytes: 1024 * 1024,
            max_process_output_bytes: 1024 * 1024,
            tunnel_enabled: false,
            tunnel_mcp_url: None,
        }
    }
}

/// Escape a dynamic value for a Markdown code span. Newlines and
/// backticks in paths or config strings must not break out of the
/// generated instructions.
fn code(value: impl std::fmt::Display) -> String {
    let text = value
        .to_string()
        .replace(['\r', '\n'], " ")
        .replace('`', "'");
    format!("`{text}`")
}

fn code_list(values: &[String]) -> String {
    if values.is_empty() {
        "none".to_string()
    } else {
        values.iter().map(code).collect::<Vec<_>>().join(", ")
    }
}

fn shell_mode(mode: ShellMode) -> &'static str {
    match mode {
        ShellMode::Allowlist => "allowlist",
        ShellMode::Unrestricted => "unrestricted",
        ShellMode::Deny => "deny",
    }
}

/// Allowlist-mode guidance for the skill bundle. Pure (platform
/// passed in) so the Windows wording is unit-testable anywhere.
fn allowlist_guidance(allowed_commands: &[String], windows: bool) -> String {
    let mut guidance = format!(
        "Shell mode is `allowlist`: commands run directly without a shell, \
         metacharacters such as pipes, redirects, `;`, and command substitution are \
         rejected, and the command basename must be in this list: {}.",
        code_list(allowed_commands)
    );
    if windows {
        guidance.push_str(
            " On Windows the defaults are native System32 `.exe` tools; Unix names \
             and `cmd.exe` built-ins (`echo`, `dir`, `type`, `copy`, `del`, `ver`) \
             are not executables and cannot run in allowlist mode. Full paths match \
             by basename, e.g. `C:\\Windows\\System32\\ping.exe` matches `ping`; \
             quote paths containing spaces.",
        );
    }
    guidance
}

fn visible_tools(safety: &SafetyConfig) -> Vec<&'static str> {
    crate::TOOL_NAMES
        .iter()
        .copied()
        .filter(|name| crate::safety::tool_allowed(safety, name))
        .collect()
}

/// Render the complete `SKILL.md` for this machine. Pass the loaded
/// config when one exists; `None` renders the documented defaults and
/// tells the agent to run `pcms init` before relying on local paths.
pub fn render_skill_markdown(config: Option<&Config>) -> String {
    let ctx = match config {
        Some(config) => SkillContext::from_config(config),
        None => SkillContext::defaults(),
    };
    let visible = visible_tools(&ctx.safety);
    let visible_list = visible.iter().map(code).collect::<Vec<_>>().join(", ");
    let hostname = sysinfo::System::host_name().unwrap_or_default();
    let os_name = sysinfo::System::name().unwrap_or_else(|| std::env::consts::OS.to_string());
    let architecture = sysinfo::System::cpu_arch();
    let config_status = if ctx.config_loaded {
        "loaded"
    } else {
        "not created yet; values below are defaults"
    };
    let shell_guidance = match ctx.safety.shell.mode {
        ShellMode::Allowlist => {
            allowlist_guidance(&ctx.safety.shell.allowed_commands, cfg!(windows))
        }
        ShellMode::Unrestricted => {
            "Shell mode is `unrestricted` (explicit opt-in, root-equivalent for anyone \
             holding the token): `shell_exec` and `start_process` run through the \
             platform shell. Treat every command as a direct change to this machine and keep \
             it narrow, bounded, and reversible where possible."
                .to_string()
        }
        ShellMode::Deny => {
            "Shell mode is `deny`: `shell_exec` and `start_process` always fail. Use the \
             dedicated file, process, system, and desktop tools instead."
                .to_string()
        }
    };

    let example_allowed_commands = if cfg!(windows) {
        r#"["hostname", "whoami", "ping"]"#
    } else {
        r#"["ls", "cat", "echo"]"#
    };

    format!(
        r#"---
name: pcms
description: Use the pcms MCP server and CLI safely on this computer. Use when controlling this machine through pcms tools, changing pcms configuration, starting or stopping the server, rotating its token, or troubleshooting pcms access.
license: MIT
compatibility: Requires the pcms MCP server or the pcms command-line binary.
metadata:
  version: "{version}"
  generated-by: "pcms"
---

# pcms

Use pcms to inspect and control this computer through MCP tools. Prefer the narrowest tool that completes the task, verify state before changing it, and check the result after every change.

## Current machine

- Hostname: {hostname}
- Operating system: {os_name}
- Architecture: {architecture}
- pcms version: {version_code}
- Configuration: {config_status}
- Config file: {config_path}
- State directory: {state_dir}
- Server bind: {bind}
- MCP endpoint path: `/mcp`
- Health endpoint path: `/health`
- Visible tools ({visible_count}/{tool_count}): {visible_list}
- Read-only mode: {read_only}
- Shell mode: {shell_mode}
- Audit log: {audit}
- Private-address downloads allowed: {allow_private}
- Download host allowlist: {download_hosts}
- Untracked process kills allowed: {allow_untracked}
- Path allow roots: {path_allow}
- Path deny roots: {path_deny}
- Public tunnel: {tunnel_state}

The bearer token is deliberately not included in this skill. Never print, copy, log, or commit it.

## Start safely

1. Call `system_info` first when access or machine identity is uncertain.
2. Inspect before changing: use `list_directory`, `read_file`, `search_files`, `file_stat`, `list_processes`, or `disk_usage` as appropriate.
3. Treat shell commands, file writes, downloads, process kills, and desktop input as changes to a real machine.
4. Keep commands bounded. Set explicit timeouts and avoid unbounded output, recursion, or disk writes.
5. After a timeout or ambiguous failure, read the current state before retrying. The first request may have completed.
6. Read structured tool results carefully. Some failures return an `error` field inside an otherwise successful MCP result.

## Choose the right tool

- Use `shell_exec` for short commands and Git operations. Pass `working_dir` explicitly for project work.
- Use `start_process` for long-running work, keep the returned PID, poll with `get_process_output`, and kill only a process you started and verified.
- Use dedicated file tools instead of shell redirection when possible: `read_file`, `write_file`, `edit_file`, `copy_file`, `move_file`, and `delete_file`.
- Use `search_files` for recursive name or text search instead of scanning an entire home directory.
- Use `download_file` only for an authorized URL and destination. Public HTTP/HTTPS targets are allowed by default; private and loopback targets are blocked unless configuration explicitly allows them.
- Use desktop tools only when desktop interaction is requested. Coordinates for `click`, `move_mouse`, and `scroll` are pixels in the screenshot image returned by `take_screenshot`, not raw desktop pixels.
- Call `get_agent_skills` again after pcms configuration or version changes to refresh this guidance.

## Shell and process rules

{shell_guidance}

- `shell_exec` timeout is capped at {max_shell_timeout} seconds.
- Shell stdout and stderr are each capped at {max_shell_output_bytes} bytes.
- Stored background-process output is capped at {max_process_output_bytes} bytes per stream.
- Do not kill a process merely because its PID or name looks familiar. Verify ownership and identity first.
- Do not use shell commands to bypass path, tool, download, or read-only policy.

## File rules

- Reads are capped at {max_read_bytes} bytes. Writes and copies are capped at {max_write_bytes} bytes. Downloads are capped at {max_download_bytes} bytes.
- Prefer `edit_file` for one exact replacement. It fails when the old text occurs zero times or more than once.
- Confirm the exact target before overwrite, move, recursive delete, or any destructive operation.
- The pcms config and state directories, `~/.ssh`, and `~/.gnupg` are protected from file-tool access. Do not try to route around that protection.
- When path allow roots are configured, keep file targets and explicit working directories under them unless the user changes the policy.

## Configuration

All pcms settings live in the config file above. Environment variables do not configure the server. Unknown keys are rejected.

Useful configuration shape:

```toml
host = "127.0.0.1"
port = 8765

[safety]
read_only = false

[safety.shell]
mode = "allowlist"
allowed_commands = {example_allowed_commands}

[safety.tools]
allow = []
deny = []

[safety.paths]
allow = []
deny = []

[tunnel]
enabled = false
# api_url = "https://opentunnel.xyz"  # self-hosted relay override
```

Configuration rules:

- Run `pcms init` to create the config with a fresh token. It refuses to overwrite an existing config.
- Restart pcms after changing settings other than the token: `pcms restart`.
- The default bind is `127.0.0.1` (loopback only). Keep it and reach pcms through a trusted tunnel, VPN, or private network; `host = "0.0.0.0"` (all interfaces, LAN-reachable) is an explicit opt-in for networks you control only.
- Tool deny rules win over allow rules. Denied tools are hidden from `tools/list` and fail like unknown tools.
- Read-only mode exposes read-class tools unless an explicit tool allow list says otherwise.
- `unrestricted` shell mode is root-equivalent for anyone holding the token. Enable it only when that access level is intended.
- Keep the audit log enabled unless the user explicitly accepts losing that record.
- The public tunnel (`[tunnel]`, OpenTunnel) is off by default. Enabling it publishes pcms at a stable public HTTPS hostname; anyone who knows the URL can reach the server and the bearer token is still required. Never enable it without the user's explicit request.

## CLI

- `pcms init` creates the config file and token.
- `pcms start` starts the server in the background.
- `pcms status` reports whether the server is running and prints the safety posture.
- `pcms logs` prints recent logs and follows new output.
- `pcms stop` stops the running server. If a server is responding but this CLI cannot identify it as its own (no verified pid file for this config/state home), `stop` refuses with exit 1 rather than killing by port; stop it from where it was started, or re-run with the same `XDG_CONFIG_HOME`/`XDG_STATE_HOME` it was started with.
- `pcms restart` stops, then starts. In that same unidentified-server state it refuses (exit 1) before starting a second instance.
- `pcms serve` runs in the foreground.
- `pcms rotate-token` replaces the token, reloads it, verifies the old token is rejected, and prints the new token once.
- `pcms enable --now` enables start-on-login and starts now. On Windows, registering the Task Scheduler task may require an elevated terminal (Run as administrator); a `schtasks` "Access is denied" failure means no login service was installed.
- `pcms disable` stops and disables start-on-login.
- `pcms tunnel enable` provisions the stable public hostname, enables the public tunnel, and prints the public and MCP URLs; `pcms tunnel disable` turns it off (the address is kept for re-enable); `pcms tunnel status` shows tunnel state. Restart pcms after enabling or disabling if it is running.
- `pcms skills` prints this skill. Use `pcms skills --json` for the machine-readable bundle or `pcms skills --output <directory>` to write `pcms/SKILL.md` under that directory.

## Troubleshooting

1. Run `pcms status`.
2. Check `/health` on the configured host and port.
3. Run `pcms logs` and read the newest error before changing configuration.
4. For HTTP 401, confirm the client sends `Authorization: Bearer <token>` with the current token.
5. For a rejected shell command, check the shell mode and allowed-command list above.
6. For a rejected download, check private-address policy and the download host allowlist.
7. For missing screenshot support on Linux, install `scrot`, `gnome-screenshot`, or ImageMagick.
8. Rotate the token immediately if it may have leaked, then update every client.
"#,
        version = crate::VERSION,
        hostname = code(if hostname.is_empty() {
            "unknown".to_string()
        } else {
            hostname
        }),
        os_name = code(os_name),
        architecture = code(architecture),
        version_code = code(crate::VERSION),
        config_status = config_status,
        config_path = code(ctx.config_path.display()),
        state_dir = code(ctx.state_dir.display()),
        bind = code(format!("{}:{}", ctx.host, ctx.port)),
        visible_count = visible.len(),
        tool_count = crate::TOOL_NAMES.len(),
        visible_list = visible_list,
        read_only = ctx.safety.read_only,
        shell_mode = code(shell_mode(ctx.safety.shell.mode)),
        audit = if ctx.safety.audit.enabled {
            "enabled"
        } else {
            "disabled"
        },
        allow_private = ctx.safety.network.allow_private,
        download_hosts = code_list(&ctx.safety.download.allowed_hosts),
        allow_untracked = ctx.safety.kill.allow_untracked,
        path_allow = code_list(&ctx.safety.paths.allow),
        path_deny = code_list(&ctx.safety.paths.deny),
        shell_guidance = shell_guidance,
        max_shell_timeout = ctx.max_shell_timeout,
        max_shell_output_bytes = ctx.max_shell_output_bytes,
        max_process_output_bytes = ctx.max_process_output_bytes,
        max_read_bytes = ctx.max_read_bytes,
        max_write_bytes = ctx.max_write_bytes,
        max_download_bytes = ctx.max_download_bytes,
        tunnel_state = match (ctx.tunnel_enabled, &ctx.tunnel_mcp_url) {
            (true, Some(url)) => format!("enabled, public MCP URL {}", code(url)),
            (true, None) => "enabled, not provisioned yet".to_string(),
            (false, _) => "disabled".to_string(),
        },
    )
}

/// Machine-readable Agent Skills bundle returned by
/// `get_agent_skills` and `pcms skills --json`.
pub fn skill_bundle(config: Option<&Config>) -> Value {
    json!({
        "format": "agent-skills",
        "skills": [{
            "name": SKILL_NAME,
            "path": SKILL_PATH,
            "media_type": "text/markdown",
            "content": render_skill_markdown(config),
        }],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skill_has_agent_skills_frontmatter_and_no_token_field() {
        let markdown = render_skill_markdown(None);
        assert!(markdown.starts_with("---\nname: pcms\ndescription: "));
        assert!(markdown.contains("\nlicense: MIT\n"));
        assert!(markdown.contains("\ncompatibility: "));
        assert!(markdown.contains("\nmetadata:\n"));
        assert!(markdown.contains("# pcms\n"));
        assert!(markdown.contains("## Configuration"));
        assert!(markdown.contains("## CLI"));
        assert!(markdown.contains("pcms tunnel enable"));
        assert!(markdown.contains("Public tunnel: disabled"));
        assert!(!markdown.contains("token ="));
    }

    #[test]
    fn bundle_uses_skill_directory_path() {
        let bundle = skill_bundle(None);
        assert_eq!(bundle["format"], "agent-skills");
        assert_eq!(bundle["skills"][0]["name"], "pcms");
        assert_eq!(bundle["skills"][0]["path"], "pcms/SKILL.md");
        assert_eq!(bundle["skills"][0]["media_type"], "text/markdown");
        assert!(bundle["skills"][0]["content"]
            .as_str()
            .unwrap()
            .contains("get_agent_skills"));
    }

    #[test]
    fn allowlist_guidance_names_windows_native_defaults() {
        let allowed = vec!["hostname".to_string(), "ping".to_string()];
        let windows = allowlist_guidance(&allowed, true);
        assert!(windows.contains("native System32"), "{windows}");
        assert!(windows.contains("built-ins"), "{windows}");
        assert!(
            windows.contains(r"C:\Windows\System32\ping.exe"),
            "{windows}"
        );
        let unix = allowlist_guidance(&allowed, false);
        assert!(!unix.contains("System32"), "{unix}");
        assert!(unix.contains("`hostname`, `ping`"), "{unix}");
    }

    #[test]
    fn dynamic_values_cannot_break_code_spans() {
        assert_eq!(code("a`b\nc"), "`a'b c`");
    }
}
