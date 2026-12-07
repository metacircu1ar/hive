//! The released control and hosted interfaces can only address representable identities.
use super::{
    api::{self, Request},
    caller::Caller,
    store::Queries,
};
use crate::{
    config::{Config, Provider},
    error::{Error, Result},
};

/// Hosted catalog 1 never constrained the tool catalog of ordinary peers in its output.
#[derive(Clone, Copy)]
pub(crate) enum View {
    Control,
    Hosted,
}

impl View {
    pub(super) fn for_caller(caller: &Caller) -> Self {
        if caller.is_human() {
            Self::Control
        } else {
            Self::Hosted
        }
    }
    pub(crate) fn agent(
        self,
        profile: &crate::config::Profile,
        id: &str,
        catalog: crate::compatibility::AgentCatalog,
    ) -> Result<()> {
        self::profile(profile, id)?;
        if matches!(self, Self::Control) {
            catalog.require_v1(id)?;
        }
        Ok(())
    }
}

pub(super) fn provider_required() -> Error {
    Error::incompatible_protocol("Antigravity requires Hive control protocol and agent catalog 2.")
}

pub(super) fn provider(value: Option<Provider>) -> Result<()> {
    if value == Some(Provider::Antigravity) {
        return Err(provider_required());
    }
    Ok(())
}

pub(super) fn profile(profile: &crate::config::Profile, id: &str) -> Result<()> {
    if profile.released_v1() {
        return Ok(());
    }
    let message = uuid::Uuid::parse_str(id).map_or_else(
        |_| "This agent requires Hive control protocol 2.".to_owned(),
        |id| format!("Agent {id} requires Hive control protocol 2."),
    );
    Err(Error::IncompatibleProtocol {
        message: message.into(),
        source: None,
    })
}

pub(super) fn agent(queries: &Queries, id: &str) -> Result<()> {
    existing(queries.agent(id))
}

// Only a proven provider identity can narrow the released interface. Each
// operation owns its lookup errors, including valid tombstones and aliases.
fn existing(result: Result<super::domain::Agent>) -> Result<()> {
    match result {
        Ok(saved) => profile(&saved.profile, &saved.id),
        Err(Error::AgentPurged { .. } | Error::UnknownAgent { .. } | Error::Input { .. }) => Ok(()),
        Err(error) => Err(error),
    }
}

pub(super) fn request(
    queries: &Queries,
    config: &Config,
    caller: &Caller,
    request: &Request,
) -> Result<()> {
    use api::InputContext as Op;
    let auth = match request {
        Request::AuthAvailability(a) | Request::LoginRestored(a) => a.auth.as_str(),
        Request::Agents(a) => a.auth.as_str(),
        Request::SetAuth(a) => a.auth.as_str(),
        Request::Spawn(a) => a.auth.as_str(),
        Request::KeySource(a) => {
            provider(Some(a.profile.provider))?;
            Some(a.auth.as_str())
        }
        _ => None,
    };
    if let Some(profile) = auth.and_then(|name| config.auth_profiles.get(name)) {
        provider(Some(profile.provider))?;
    }
    let target = match request {
        Request::Spawn(a) => {
            provider(a.provider.copied())?;
            if a.from_agent.is_missing() {
                let options = a.options()?;
                provider(config.spawn_provider_for(&options).ok())?;
            }
            a.from_agent.as_str()
        }
        Request::OptionsCatalog(a) => return provider(a.provider.copied()),
        Request::Status(a) => a.target.as_str(),
        Request::Read(a) => match a.target.as_str().map(super::domain::ReadTarget::parse) {
            Some(super::domain::ReadTarget::Agent(id)) => Some(id),
            Some(super::domain::ReadTarget::Artifact { id, .. }) => return artifact(queries, id),
            _ => None,
        },
        Request::Output(a) => {
            if let Some(id) = a.id.as_str() {
                artifact(queries, id)?;
            }
            None
        }
        Request::Messages(a) => a.target.as_str(),
        Request::Approvals(a) => a.agent.as_str(),
        Request::Complete(a) => caller.agent_id().or(a.target.as_str()),
        Request::SetOptions(a) => a.target.as_str(),
        Request::SetAuth(a) => a.target.as_str(),
        Request::SetName(a) => a.target.as_str(),
        Request::Stop(a) | Request::Resume(a) | Request::Interrupt(a) => a.target.as_str(),
        Request::Send(a) => return relative(queries, caller, a.target.as_str(), Op::Send),
        Request::Terminate(a) => {
            return relative(queries, caller, a.target.as_str(), Op::Terminate);
        }
        Request::Tree(a) => a.root.as_str(),
        Request::Attach(a) => a.target.as_str(),
        Request::Live(a) => a.target.as_str(),
        // The agents page validates its own parent filter, including tombstones.
        // Purge checks each candidate inside its deletion transaction.
        _ => None,
    };
    if let Some(id) = target {
        agent(queries, id)?;
    }
    Ok(())
}

fn artifact(queries: &Queries, id: &str) -> Result<()> {
    if let Ok(id) = uuid::Uuid::parse_str(id)
        && let Some(owner) = queries.artifact_owner(&id.to_string())?
    {
        agent(queries, &owner)?;
    }
    Ok(())
}

fn relative(
    queries: &Queries,
    caller: &Caller,
    target: Option<&str>,
    op: api::InputContext,
) -> Result<()> {
    if let Some(id) = target {
        if matches!(id, "@parent" | "@child") {
            existing(queries.relative_target(caller, id, op))?;
        } else {
            agent(queries, id)?;
        }
    }
    Ok(())
}

pub(super) fn page(queries: &Queries, reply: &api::Response) -> Result<()> {
    match reply {
        api::Response::Read(api::ReadOutput::Join(join)) => {
            for id in std::iter::once(&join.requester)
                .chain(join.members.iter().map(|member| &member.target))
            {
                agent(queries, id)?;
            }
        }
        api::Response::Tree(tree) => {
            for row in &tree.agents {
                agent(queries, &row.id)?;
            }
        }
        api::Response::MessageResult(result) => agent(queries, &result.recipient)?,
        api::Response::Approvals(page) => {
            for row in &page.approvals {
                agent(queries, &row.agent_id)?;
            }
        }
        api::Response::Approval(row) => agent(queries, &row.approval.agent_id)?,
        api::Response::Stalled(page) => {
            for group in &page.groups {
                agent(queries, &group.root_id)?;
                for id in &group.open_preview {
                    agent(queries, id)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}
