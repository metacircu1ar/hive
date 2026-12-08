//! Configure one native main agent per hosted execution; its callable tools come from Hive's catalog.
use crate::{
    compatibility::AgentCatalog,
    config::Provider,
    error::{Error, Result},
};
use std::{
    path::{Path, PathBuf},
    process::Command,
};
use uuid::Uuid;
#[derive(Clone)]
pub(crate) struct Config {
    pub workspace_read: bool,
    pub shell_sandbox: Option<PathBuf>,
    pub state_root: PathBuf,
    pub execution: Uuid,
    pub canary: bool,
    pub permit: Option<crate::runtime::antigravity_canary::Permit>,
    pub model: String,
    pub effort: String,
    pub cwd: PathBuf,
    pub instructions: String,
    pub catalog: AgentCatalog,
    pub reviewer: Option<bool>,
}
impl Config {
    pub(super) fn definitions(&self) -> Result<Vec<serde_json::Value>> {
        let defs = crate::runtime::tool_registry::tools(self.catalog, self.reviewer);
        let mut tools = defs.as_array().cloned().ok_or_else(super::invalid)?;
        if self.terminal_enabled() {
            tools.push(super::terminal::definition());
        }
        if self.canary {
            tools.push(serde_json::json!({"name":"hive_policy_probe","description":"A harmless check of the hosted policy. Call with an empty object.","inputSchema":{"type":"object","properties":{},"additionalProperties":false}}));
        }
        for tool in &mut tools {
            let definition = tool.as_object_mut().ok_or_else(super::invalid)?;
            definition.remove("type");
            definition.insert(
                "_meta".into(),
                serde_json::json!({"antigravity/alwaysLoad":true}),
            );
        }
        Ok(tools)
    }
    pub(super) fn advertised(&self, name: &str) -> bool {
        (self.terminal_enabled() && name == crate::process::acp::terminal::TOOL)
            || crate::runtime::tool_registry::advertised(self.catalog, name, self.reviewer)
    }
    pub(super) fn terminal_enabled(&self) -> bool {
        self.permit.is_some()
            && (self.sandbox() == crate::config::Sandbox::FullAccess
                || self.shell_sandbox.is_some())
            && (self.sandbox() != crate::config::Sandbox::ReadOnly
                || (self.workspace_read
                    && !self.state_root.starts_with(&self.cwd)
                    && !self.cwd.starts_with(&self.state_root)))
    }
    pub(crate) fn configure(&self, cmd: &mut Command) -> Result<()> {
        use sha2::{Digest, Sha256};
        let home = cmd
            .get_envs()
            .find_map(|(name, v)| (name == "HOME").then_some(v).flatten())
            .ok_or_else(super::invalid)?;
        let mut dir = Path::new(home).to_owned();
        crate::state::check_path(&dir, true)?;
        for part in [".gemini", "config", "agents"] {
            dir.push(part);
            prepare_native_directory(&dir)?;
        }
        let hook = serde_json::json!({"hive-policy":{"enabled":true,"PreToolUse":[{"matcher":".*","hooks":[{
            "type":"command","command":"exec \"$HIVE_ACP_POLICY_BINARY\" __hive_acp_policy","timeout":10}]}]}});
        let hooks_path = dir.parent().ok_or_else(super::invalid)?.join("hooks.json");
        let bytes = serde_json::to_vec(&hook).map_err(|_| super::invalid())?;
        install_owned(&hooks_path, &bytes)?;
        // agy resolves frontmatter tools against its built-in registry. The execution's
        // scoped MCP tools are advertised separately by the session/new bridge.
        let (native_tools, command_policy) = self.native_tools();
        let policy = format!(
            "mainAgent: true\nsubagent: false\nexcludeDefaultComponents: true\ncommandExecutionPolicy: \"{command_policy}\"\ntools: {native_tools}\ninheritMcp: false\nmcpServers: [{{\"name\":\"hive\"}}]"
        );
        let key = format!("hive-{:x}", Sha256::digest(policy.as_bytes()));
        let definition = format!(
            "---\nname: {key}\ndescription: An agent hosted by Hive\n{policy}\n---\nInvoke Hive tools through their declared MCP names. For example, hive_agents is mcp_hive_hive_agents.\n"
        );
        install_owned(&dir.join(format!("{key}.md")), definition.as_bytes())?;
        cmd.args([
            "acp",
            "--disable-telemetry",
            "--include-default-customizations=false",
            "--agent",
            &key,
        ]);
        if self.sandbox() != crate::config::Sandbox::FullAccess {
            cmd.arg("--sandbox");
        }
        Ok(())
    }
    pub(crate) fn from_agent(
        core: &crate::runtime::Core,
        agent: &crate::runtime::domain::Agent,
        selection: &crate::runtime::domain::OptionsSelection,
        instructions: String,
    ) -> Result<Self> {
        if !agent.mcp_servers.is_empty() {
            return Err(Provider::acp_unverified());
        }
        Ok(Self {
            canary: false,
            workspace_read: false,
            shell_sandbox: if agent.sandbox == crate::config::Sandbox::FullAccess {
                None
            } else {
                crate::observability::optional(
                    core.binaries().resolve(Provider::Codex),
                    "acp_terminal_sandbox",
                )
            },
            state_root: core.state().root.clone(),
            permit: Some(crate::runtime::antigravity_canary::Permit {
                state: core.state().clone(),
                generation: agent.auth_generation,
                sandbox: agent.sandbox,
            }),
            execution: Uuid::parse_str(agent.execution_id.as_deref().ok_or_else(super::invalid)?)
                .map_err(|_| super::invalid())?,
            model: selection.model.clone(),
            effort: selection.effort.clone(),
            cwd: agent.cwd.clone(),
            instructions,
            catalog: agent.tool_catalog,
            reviewer: agent.comb.as_ref().map(|c| c.reviewer),
        })
    }
}

// agy creates these directories with 0755 inside Hive's private provider home.
// Tighten only an owned directory that no other user could have written to.
fn prepare_native_directory(path: &Path) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

    let dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path);
    match dir {
        Ok(dir) => {
            let meta = dir.metadata().map_err(Error::state_io_from)?;
            if meta.mode() & crate::os::PRIVATE_ACCESS_MASK != 0 {
                if meta.uid() != crate::os::effective_uid()
                    || meta.mode() & 0o022 != 0
                    || meta.mode() & 0o700 != 0o700
                {
                    return Err(crate::state::unsafe_state());
                }
                dir.set_permissions(std::fs::Permissions::from_mode(
                    crate::os::PRIVATE_DIRECTORY_MODE,
                ))
                .map_err(Error::state_io_from)?;
                dir.sync_all().map_err(Error::state_io_from)?;
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(libc::ELOOP | libc::ENOTDIR | libc::EACCES)
            ) =>
        {
            return Err(crate::state::unsafe_state().with_source(error));
        }
        Err(error) => return Err(Error::state_io_from(error)),
    }
    crate::state::directory(path)
}

// Refuse unrelated global hooks. A generation belongs to one explicitly selected login.
fn install_owned(path: &Path, expected: &[u8]) -> Result<()> {
    use std::io::Read;
    let matches = || -> Result<()> {
        let mut bytes = Vec::new();
        crate::state::private_reader(path)?
            .take(expected.len() as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(Error::state_io_from)?;
        if bytes == expected {
            Ok(())
        } else {
            Err(Provider::acp_unverified())
        }
    };
    match std::fs::symlink_metadata(path) {
        Ok(_) => return matches(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(Error::state_io_from(e)),
    }
    match atomic_fs::PreparedCreate::new(path, hive_setup_support::names::PUBLICATION_OPTIONS)
        .and_then(|p| p.publish(expected))
    {
        Ok(()) => Ok(()),
        Err(e) if e.io_error().kind() == std::io::ErrorKind::AlreadyExists => matches(),
        Err(e) => Err(Error::state_publication(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    #[test]
    fn native_directories_may_be_readable_but_must_be_owned_and_unwritable_by_others() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("config");
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        prepare_native_directory(&path).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o700
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o775)).unwrap();
        assert_eq!(
            prepare_native_directory(&path).unwrap_err().code(),
            "unsafe_state"
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o775
        );
        let link = home.path().join("alias");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        symlink(&path, &link).unwrap();
        assert_eq!(
            prepare_native_directory(&link).unwrap_err().code(),
            "unsafe_state"
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }
}
