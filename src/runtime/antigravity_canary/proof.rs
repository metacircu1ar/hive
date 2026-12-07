//! A verification may establish only its own unrevoked attempt on this daemon and executable.
use super::{Args, Provider, Result, State};
use crate::{binary::BinaryIdentity, error::Error, state::Binding};
use serde::{Deserialize, Serialize};
use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::OnceLock,
};
use uuid::Uuid;
fn incarnation() -> Uuid {
    static ID: OnceLock<Uuid> = OnceLock::new();
    *ID.get_or_init(Uuid::new_v4)
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Stamp {
    binary: BinaryIdentity,
    digest: String,
}
impl Stamp {
    pub(super) fn read(binary: &Path) -> Result<Self> {
        let identity = BinaryIdentity::read(binary)?;
        let digest = crate::executable::sha256(binary)?;
        if !identity.unchanged() {
            return Err(Provider::acp_unverified());
        }
        Ok(Self {
            binary: identity,
            digest,
        })
    }
    pub(super) fn matches(&self, selected: &Path) -> Result<bool> {
        let live = BinaryIdentity::read(selected)?;
        Ok(self.binary.matches_saved(&live)?
            && crate::executable::sha256(selected)? == self.digest
            && live.unchanged()
            && self.current())
    }
    pub(super) fn current(&self) -> bool {
        self.binary.unchanged()
    }
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    attempt: Uuid,
    daemon: Uuid,
    generation: Uuid,
    model: String,
    effort: String,
    stamp: Option<Stamp>,
    workspace_read: bool,
}
fn path(state: &State, id: Uuid, model: &str, effort: &str, read: bool) -> PathBuf {
    use sha2::{Digest, Sha256};
    let scope = Sha256::new()
        .chain_update(model.as_bytes())
        .chain_update([0])
        .chain_update(effort.as_bytes())
        .finalize();
    let capability = if read { "read" } else { "tools" };
    state
        .root
        .join("runtime")
        .join(format!("antigravity-{id}-{scope:x}-{capability}.json"))
}
impl Record {
    fn path(&self, state: &State) -> PathBuf {
        path(
            state,
            self.generation,
            &self.model,
            &self.effort,
            self.workspace_read,
        )
    }
}
fn read(path: &Path) -> Result<Record> {
    let mut data = Vec::new();
    crate::state::private_reader(path)?
        .take(16 * 1024 + 1)
        .read_to_end(&mut data)
        .map_err(Error::state_io_from)?;
    if data.len() > 16 * 1024 {
        return Err(Provider::acp_unverified());
    }
    serde_json::from_slice(&data).map_err(|e| Provider::acp_unverified().with_source(e))
}
pub(super) struct Attempt {
    record: Record,
}
impl Attempt {
    pub(super) fn begin(state: &State, binding: &Binding, args: &Args) -> Result<Self> {
        let _lock = state.metadata_lock()?;
        let record = Record {
            attempt: Uuid::new_v4(),
            daemon: incarnation(),
            generation: binding.id,
            model: args.model.clone().ok_or_else(Provider::acp_unverified)?,
            effort: args.effort.clone().ok_or_else(Provider::acp_unverified)?,
            stamp: None,
            workspace_read: args.capability == super::Capability::WorkspaceRead,
        };
        crate::state::write_json(&record.path(state), &record)?;
        Ok(Self { record })
    }
    pub(super) fn publish(mut self, state: &State, stamp: &Stamp) -> Result<()> {
        let _lock = state.metadata_lock()?;
        let file = self.record.path(state);
        let saved = read(&file)?;
        if saved.attempt != self.record.attempt || saved.daemon != incarnation() || !stamp.current()
        {
            return Err(Provider::acp_unverified());
        }
        self.record.stamp = Some(stamp.clone());
        crate::state::write_json(&file, &self.record)
    }
}
#[expect(
    clippy::too_many_arguments,
    reason = "Proof admission must match the exact state, generation, executable, model, effort and requested capability."
)]
pub(in crate::runtime) fn require(
    state: &State,
    generation: Uuid,
    binary: &Path,
    model: &str,
    effort: &str,
    sandbox: crate::config::Sandbox,
) -> Result<bool> {
    if !verified(state, generation, binary, model, effort, false)? {
        return Err(Provider::acp_unverified());
    }
    // Writable sessions use their configured native file tools. Snapshot read
    // approvals are an independently verified feature of read-only sessions.
    if sandbox == crate::config::Sandbox::ReadOnly {
        verified(state, generation, binary, model, effort, true)
    } else {
        Ok(false)
    }
}
#[expect(
    clippy::too_many_arguments,
    reason = "Proof admission must match the exact state, generation, executable, model, effort and requested capability."
)]
fn verified(
    state: &State,
    generation: Uuid,
    binary: &Path,
    model: &str,
    effort: &str,
    read_files: bool,
) -> Result<bool> {
    let p = path(state, generation, model, effort, read_files);
    let meta = match std::fs::symlink_metadata(&p) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(Error::state_io_from(e)),
    };
    crate::state::check_metadata(&meta, false)?;
    let saved = read(&p)?;
    let Some(stamp) = saved.stamp else {
        return Ok(false);
    };
    Ok(saved.generation == generation
        && saved.daemon == incarnation()
        && saved.model == model
        && saved.effort == effort
        && saved.workspace_read == read_files
        && stamp.matches(binary)?)
}

#[derive(Clone)]
pub(in crate::runtime) struct Permit {
    pub state: State,
    pub generation: Uuid,
    pub sandbox: crate::config::Sandbox,
}
impl Permit {
    pub(in crate::runtime) fn check(
        &self,
        selected: &Path,
        model: &str,
        effort: &str,
    ) -> Result<bool> {
        require(
            &self.state,
            self.generation,
            selected,
            model,
            effort,
            self.sandbox,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::super::Capability;
    use super::*;
    #[test]
    fn rechecking_one_selection_preserves_the_others() {
        let temp = tempfile::tempdir().unwrap();
        let state = State::new(temp.path().join("state")).unwrap();
        let profile = serde_json::from_value(
            serde_json::json!({"provider":"antigravity","method":"subscription"}),
        )
        .unwrap();
        let binding = state.register("main", &profile).unwrap();
        crate::state::directory(&state.root.join("runtime")).unwrap();
        let image = temp.path().join("provider");
        std::fs::write(&image, b"image").unwrap();
        let stamp = Stamp::read(&image).unwrap();
        let begin = |effort: &str, capability| {
            Attempt::begin(
                &state,
                &binding,
                &Args {
                    auth: "main".into(),
                    live: true,
                    model: Some("model".into()),
                    effort: Some(effort.into()),
                    capability,
                },
            )
            .unwrap()
        };
        let admitted = |effort| {
            require(
                &state,
                binding.id,
                &image,
                "model",
                effort,
                crate::config::Sandbox::ReadOnly,
            )
        };
        begin("low", Capability::HostedTools)
            .publish(&state, &stamp)
            .unwrap();
        begin("medium", Capability::HostedTools)
            .publish(&state, &stamp)
            .unwrap();
        begin("low", Capability::WorkspaceRead)
            .publish(&state, &stamp)
            .unwrap();
        assert!(admitted("low").unwrap());
        assert!(!admitted("medium").unwrap());
        let old = begin("low", Capability::WorkspaceRead);
        assert!(!admitted("low").unwrap());
        let _current = begin("low", Capability::WorkspaceRead);
        assert!(old.publish(&state, &stamp).is_err());
        let _revoked = begin("medium", Capability::HostedTools);
        assert!(admitted("medium").is_err());
        assert!(!admitted("low").unwrap());
        std::fs::write(&image, b"updated image").unwrap();
        assert!(admitted("low").is_err());
    }
}
