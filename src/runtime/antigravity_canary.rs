//! Operator-only ACP diagnostics. The real daemon owns the probe, its receipts and publication.
mod exercise;
mod proof;
use crate::{
    config::{Method, Provider},
    error::{Error, Result},
    launch::LauncherCache,
    runtime::Core,
    state::{Lock, State},
};
pub(super) use proof::{Permit, require};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
pub(crate) const LIVE_DEADLINE: Duration = Duration::from_secs(120);

#[derive(Clone, Copy, PartialEq, Eq, Debug, clap::ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Capability {
    Transport,
    HostedTools,
    WorkspaceRead,
    Steering,
    Fork,
    CredentialIsolation,
}
#[derive(Clone, Debug, clap::Args, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Args {
    /// Configured Antigravity subscription profile.
    #[arg(long,value_parser=hive_input::clap::parsers::config_name)]
    pub auth: String,
    /// Behavior to check in the running daemon.
    #[arg(long, value_enum)]
    pub capability: Capability,
    /// Allow a native model prompt in a private scratch workspace.
    #[arg(long,requires_all=["model","effort"])]
    pub live: bool,
    /// Exact model for the live scratch prompt, as listed by models.
    #[arg(long,requires="live",value_parser=hive_input::clap::parsers::model)]
    pub model: Option<String>,
    /// Reasoning effort for the selected model during the live check.
    #[arg(long,requires="live",value_parser=hive_input::clap::parsers::effort)]
    pub effort: Option<String>,
}

#[derive(Serialize)]
#[serde(transparent)]
pub(super) struct Report(Value);
pub(super) struct Inputs {
    state: State,
    binary: PathBuf,
    profile: crate::config::Profile,
    owner: Arc<Lock>,
    launcher: Arc<LauncherCache>,
}
impl Inputs {
    pub(super) fn capture(core: &Core, args: &Args) -> Result<Self> {
        if !crate::provider::valid_name(&args.auth)
            || args.live != args.model.is_some()
            || args.live != args.effort.is_some()
        {
            return Err(Error::invalid_request(
                "A bounded model and effort are required.",
            ));
        }
        if let (Some(m), Some(e)) = (&args.model, &args.effort) {
            super::provider::protocol::validate_model_input(m, e)?;
        }
        let profile = core.config().profile(&args.auth)?.clone();
        if profile.provider != Provider::Antigravity || profile.method != Method::Subscription {
            return Err(Provider::acp_unverified());
        }
        Ok(Self {
            state: core.state().clone(),
            binary: core.binaries().resolve(Provider::Antigravity)?,
            profile,
            owner: core.daemon_lock().clone(),
            launcher: core.launcher().clone(),
        })
    }
    fn transport(&self) -> Result<Report> {
        // No profile credentials or model prompt are needed to negotiate ACP.
        let binary = self.binary.canonicalize().map_err(Error::state_io_from)?;
        let identity = crate::binary::BinaryIdentity::read(&binary)?;
        let advertised = crate::provider_support::antigravity::probe(
            &self.launcher,
            &self.state,
            &binary,
            &identity,
        )?;
        if !identity.unchanged()
            || self.binary.canonicalize().map_err(Error::state_io_from)? != binary
        {
            return Err(Provider::acp_unverified());
        }
        Ok(Report(
            json!({"provider":"antigravity","capability":"transport","verified":true,
            "prompt_count":0,"acp_protocol":1,"native_advertised":advertised}),
        ))
    }
    pub(super) fn run(&self, args: &Args) -> Result<Report> {
        let binding = self.state.lookup(&args.auth, &self.profile)?;
        if args.capability == Capability::Transport && !args.live {
            return self.transport();
        }
        if !matches!(
            args.capability,
            Capability::HostedTools | Capability::WorkspaceRead
        ) {
            return Err(Provider::acp_unverified());
        }
        let binding = binding
            .filter(|b| b.ready)
            .ok_or_else(|| Error::login_required("Run auth login first."))?;
        let attempt = proof::Attempt::begin(&self.state, &binding, args)?;
        let (Some(model), Some(effort)) = (&args.model, &args.effort) else {
            return Err(Provider::acp_unverified());
        };
        let binary = self.binary.canonicalize().map_err(Error::state_io_from)?;
        if args.capability == Capability::WorkspaceRead {
            require(
                &self.state,
                binding.id,
                &binary,
                model,
                effort,
                crate::config::Sandbox::ReadOnly,
            )?;
        }
        let stamp = proof::Stamp::read(&binary)?;
        let mut operation = self
            .state
            .operation(&binding, crate::state::OperationKind::AntigravityCanary)?;
        let workspace = tempfile::Builder::new()
            .prefix("acp-canary-")
            .permissions({
                use std::os::unix::fs::PermissionsExt;
                std::fs::Permissions::from_mode(0o700)
            })
            .tempdir()
            .map_err(Error::state_io_from)?;
        let evidence = exercise::run(
            self,
            &binding,
            &mut operation,
            &binary,
            &stamp,
            workspace.path(),
            args.capability == Capability::WorkspaceRead,
            model,
            effort,
            Instant::now() + LIVE_DEADLINE,
        );
        let confirmed = operation.children_confirmed();
        let evidence =
            crate::observability::settle(evidence, operation.finish(), "acp_canary_finish");
        let cleanup = if confirmed {
            workspace.close().map_err(Error::state_io_from)
        } else {
            let _ = workspace.keep();
            Err(crate::state::recovery_required())
        };
        let evidence = crate::observability::settle(evidence, cleanup, "acp_canary_cleanup")?;
        if self
            .state
            .lookup(&args.auth, &self.profile)?
            .is_none_or(|b| b.id != binding.id)
            || self.binary.canonicalize().map_err(Error::state_io_from)? != binary
        {
            return Err(Provider::acp_unverified());
        }
        attempt.publish(&self.state, &stamp)?;
        Ok(Report(
            json!({"provider":"antigravity","capability":args.capability,"verified":true,"sandbox":"read-only",
            "session":evidence,"model":model,"effort":effort,"prompt_count":1,"cleanup_confirmed":true}),
        ))
    }
}
