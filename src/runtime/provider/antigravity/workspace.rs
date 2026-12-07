//! Map the role's sandbox onto the native provider. Keep project customization discovery private.
use super::{Config, Error, Result};
use crate::config::Sandbox;
use serde_json::{Value, json};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

// In addition to the shared coding-agent metadata, protect Google's project configuration.
const PROJECT_SETTINGS: &[&str] = &[".gemini", ".agents", "_agents", ".agent", "_agent", ".hive"];

fn rule(action: &str, path: &Path) -> Result<String> {
    let value = path
        .to_str()
        .filter(|p| {
            path.is_absolute()
                && !p.contains(['(', ')', '*', '?', '[', ']'])
                && !p.chars().any(char::is_control)
        })
        .ok_or_else(|| {
            Error::invalid_path("Antigravity sandbox paths must be literal absolute UTF-8 paths.")
        })?;
    Ok(format!("{action}({value})"))
}

impl Config {
    pub(super) fn sandbox(&self) -> Sandbox {
        self.permit
            .as_ref()
            .map_or(Sandbox::ReadOnly, |p| p.sandbox)
    }

    pub(super) fn native_tools(&self) -> (&'static str, &'static str) {
        match self.sandbox() {
            Sandbox::ReadOnly if self.workspace_read => (r#"["read_file"]"#, "off"),
            Sandbox::ReadOnly => ("[]", "off"),
            Sandbox::WorkspaceWrite | Sandbox::FullAccess => {
                (r#"["read_file","write_file","edit_file"]"#, "off")
            }
        }
    }

    pub(super) fn workspace_settings(&self, private_roots: &[&Path]) -> Result<Option<Value>> {
        let mode = self.sandbox();
        if mode == Sandbox::ReadOnly {
            return Ok(None);
        }
        let full = mode == Sandbox::FullAccess;
        let deny = if full {
            Vec::new()
        } else {
            let cwd = self.cwd.canonicalize().map_err(Error::state_io_from)?;
            let state = self
                .state_root
                .canonicalize()
                .map_err(Error::state_io_from)?;
            if cwd.components().any(|component| {
                crate::runtime::provider::claude::protected(component.as_os_str(), PROJECT_SETTINGS)
            }) {
                return Err(Error::invalid_cwd(
                    "Agent workspace is inside protected project metadata.",
                ));
            }
            let mut deny = Vec::new();
            for protected in std::iter::once(state.as_path()).chain(private_roots.iter().copied()) {
                if cwd.starts_with(protected) || protected.starts_with(&cwd) {
                    return Err(Error::invalid_cwd(
                        "Agent workspace overlaps private Hive files.",
                    ));
                }
                deny.push(rule("read_file", protected)?);
                deny.push(rule("write_file", protected)?);
            }
            for name in crate::runtime::provider::claude::PROTECTED
                .iter()
                .chain(PROJECT_SETTINGS)
            {
                deny.push(rule("write_file", &cwd.join(name))?);
            }
            for entry in std::fs::read_dir(&cwd).map_err(Error::state_io_from)? {
                let entry = entry.map_err(Error::state_io_from)?;
                if crate::runtime::provider::claude::protected(&entry.file_name(), PROJECT_SETTINGS)
                {
                    deny.push(rule("write_file", &entry.path())?);
                    deny.push(rule(
                        "write_file",
                        &entry.path().canonicalize().map_err(Error::state_io_from)?,
                    )?);
                }
            }
            deny.sort();
            deny.dedup();
            deny
        };
        Ok(Some(json!({
            "agentMode":"",
            "enableTerminalSandbox": !full,
            "toolPermission":"strict",
            "allowNonWorkspaceAccess":full,
            "permissions":{"allow":[],"deny":deny,"ask":["read_file(*)","write_file(*)","mcp(*)"]}
        })))
    }

    pub(super) fn native_action(&self, tool: &str, arguments: &Value) -> bool {
        let mode = self.sandbox();
        if mode == Sandbox::ReadOnly {
            return false;
        }
        if !matches!(tool, "read_file" | "write_file" | "edit_file")
            || arguments["artifact"] != false
        {
            return false;
        }
        let Some(path) = arguments["read_path"].as_str() else {
            return false;
        };
        if !Path::new(path).is_absolute() {
            return false;
        }
        if mode == Sandbox::FullAccess {
            return true;
        }
        let allowed = || -> std::io::Result<bool> {
            if !crate::runtime::provider::claude::workspace_file(&self.cwd, path, PROJECT_SETTINGS)?
            {
                return Ok(false);
            }
            match std::fs::symlink_metadata(path) {
                Ok(meta) => Ok(meta.is_file() && meta.nlink() == 1),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(tool == "write_file"),
                Err(e) => Err(e),
            }
        };
        allowed()
            .inspect_err(|e| crate::observability::observation_failed("acp_workspace_path", e))
            .unwrap_or(false)
    }
}
