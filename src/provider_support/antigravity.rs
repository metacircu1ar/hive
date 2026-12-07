//! Negotiate the selected image's ACP wire version in a private, credential-free metadata home.
use crate::{
    binary::BinaryIdentity, config::Provider, error::Result, launch::LauncherCache,
    process::acp::Transport, state::State,
};
use std::{
    path::Path,
    time::{Duration, Instant},
};

#[derive(serde::Serialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "These independent booleans report native ACP capability advertisements."
)]
pub(crate) struct NativeCapabilities {
    load: bool,
    resume: bool,
    fork: bool,
    close: bool,
    session_instructions: bool,
}
pub(crate) fn probe(
    launcher: &LauncherCache,
    state: &State,
    binary: &Path,
    identity: &BinaryIdentity,
) -> Result<NativeCapabilities> {
    let mut operation = state.metadata_probe()?;
    let result = (|| {
        operation.verify_binary(identity.clone())?;
        let mut command = operation.metadata_command(binary, Provider::Antigravity)?;
        let mut transport = Transport::start_probe(launcher, &mut command, &mut operation)?;
        let hello = transport
            .initialize(Instant::now() + Duration::from_secs(15))
            .and_then(|()| {
                let hello = transport.hello().ok_or_else(Provider::acp_unverified)?;
                let caps = &hello.agent_capabilities;
                Ok(NativeCapabilities {
                    load: caps.load_session,
                    resume: caps.session_capabilities.resume.is_some(),
                    fork: caps.session_capabilities.fork.is_some(),
                    close: caps.session_capabilities.close.is_some(),
                    session_instructions: hello.session_instructions(),
                })
            });
        crate::observability::settle(
            hello,
            transport.finish_probe(&operation),
            "provider_acp_probe",
        )
    })();
    let finished = operation.finish();
    state.sweep_metadata_probes();
    crate::observability::settle(result, finished, "provider_acp_probe_cleanup")
}
