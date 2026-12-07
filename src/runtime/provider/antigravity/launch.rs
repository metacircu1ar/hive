//! Provider configuration and private working directory held across native spawn.
use super::{Arc, Bridge, Config, Error, Path, PathBuf, Provider, Result};
use crate::launch::LauncherCache;
use std::process::Command;

pub(in crate::runtime::provider) struct PreparedLaunch {
    pub(super) config: Arc<Config>,
    pub(super) binary: PathBuf,
    pub(super) hook: Bridge,
    pub(super) native_workspace: PathBuf,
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
        let native_workspace = cmd
            .get_current_dir()
            .ok_or_else(super::super::error::protocol)?
            .join("acp-workspace");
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
        let mut hook = Bridge::new(binary.clone(), 0)?;
        hook.configure_hook(cmd);
        Ok(Self {
            config: config.clone(),
            binary,
            hook,
            native_workspace,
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
