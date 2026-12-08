//! Provider configuration and private working directory held across native spawn.
use super::{Arc, Bridge, Config, Error, Path, PathBuf, Provider, Result};
use crate::launch::LauncherCache;
use std::process::Command;

pub(in crate::runtime::provider) struct PreparedLaunch {
    pub(super) config: Arc<Config>,
    pub(super) bridge: Bridge,
    pub(super) hook: Bridge,
    pub(super) native_workspace: PathBuf,
    pub(super) terminal: Option<super::terminal::Terminal>,
}

impl PreparedLaunch {
    pub(in crate::runtime::provider) fn new(
        launcher: &LauncherCache,
        cmd: &mut Command,
        config: &mut Arc<Config>,
    ) -> Result<Self> {
        if let Some(permit) = &config.permit {
            let reads =
                permit.check(Path::new(cmd.get_program()), &config.model, &config.effort)?;
            Arc::make_mut(config).workspace_read = reads;
        }
        let binary = launcher.executable()?;
        let protected = launcher.protected_root()?;
        let bridge = Bridge::new(binary.clone(), &protected)?;
        let terminal = config
            .terminal_enabled()
            .then(|| super::terminal::Terminal::new(&protected, binary.clone()));
        let mut hook = Bridge::new(binary, &protected)?;
        let private_read_workspace = cmd
            .get_current_dir()
            .ok_or_else(super::super::error::protocol)?
            .join("acp-workspace");
        let native_workspace = if config.sandbox() == crate::config::Sandbox::ReadOnly {
            private_read_workspace
        } else {
            hook.private_workspace().to_owned()
        };
        crate::state::directory(&native_workspace)?;
        if std::fs::read_dir(&native_workspace)
            .map_err(Error::state_io_from)?
            .next()
            .transpose()
            .map_err(Error::state_io_from)?
            .is_some()
        {
            return Err(crate::state::unsafe_state());
        }
        if let Some(settings) = config.workspace_settings(&[
            &protected,
            &native_workspace,
            hook.socket_directory(),
            bridge.socket_directory(),
        ])? {
            // This is a top-level agy option. After "acp" the native CLI rejects it.
            cmd.arg("--settings").arg(settings.to_string());
        }
        hook.configure_hook(cmd);
        Ok(Self {
            config: config.clone(),
            bridge,
            hook,
            native_workspace,
            terminal,
        })
    }

    pub(in crate::runtime::provider) fn authorize(&self, executable: &Path) -> Result<()> {
        if let Some(permit) = &self.config.permit
            && permit.check(executable, &self.config.model, &self.config.effort)?
                != self.config.workspace_read
        {
            return Err(Provider::acp_unverified());
        }
        Ok(())
    }
}
