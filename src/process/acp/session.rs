//! Metadata observed on the named ACP session. Selection always uses the native option values.
use super::{Event, Method, Transport, invalid, wire};
use crate::{
    config::Provider,
    error::{Error, Result},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Instant,
};
use uuid::Uuid;

pub(crate) enum Account {
    Missing,
    Subscription { catalog: Value },
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConfigOption {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    current_value: String,
    options: Vec<Choice>,
}
#[derive(Deserialize)]
struct Choice {
    value: String,
}
pub(crate) struct Options(BTreeMap<String, ConfigOption>);
impl Options {
    pub(crate) fn decode(value: &Value) -> Result<Self> {
        let entries = value
            .get("configOptions")
            .and_then(Value::as_array)
            .ok_or_else(invalid)?;
        if entries.len() > 64 {
            return Err(invalid());
        }
        let mut selected = BTreeMap::new();
        for raw in entries {
            let id = raw.get("id").and_then(Value::as_str).ok_or_else(invalid)?;
            if !matches!(id, "model" | "thought_level" | "mode") {
                continue;
            }
            let opt: ConfigOption = crate::decode::object(raw).map_err(|_| invalid())?;
            if opt.kind != "select" || opt.options.len() > 256 || opt.options.is_empty() {
                return Err(invalid());
            }
            let mut labels = BTreeSet::new();
            if opt
                .options
                .iter()
                .any(|choice| !wire::id_text(&choice.value) || !labels.insert(&choice.value))
                || !labels.contains(&opt.current_value)
                || selected.insert(opt.id.clone(), opt).is_some()
            {
                return Err(invalid());
            }
        }
        for id in ["model", "thought_level", "mode"] {
            if !selected.contains_key(id) {
                return Err(invalid());
            }
        }
        Ok(Self(selected))
    }
    pub(crate) fn permits(&self, id: &str, value: &str) -> bool {
        self.0
            .get(id)
            .is_some_and(|o| o.options.iter().any(|v| v.value == value))
    }
    pub(crate) fn selected(&self, id: &str, value: &str) -> bool {
        self.0.get(id).is_some_and(|o| o.current_value == value)
    }
    pub(crate) fn catalog(&self, session: &Value) -> Result<Value> {
        let choices = session
            .pointer("/models/availableModels")
            .and_then(Value::as_array)
            .ok_or_else(invalid)?;
        if choices.is_empty() || choices.len() > 1024 {
            return Err(invalid());
        }
        let mut ids = BTreeSet::new();
        for choice in choices {
            let id = choice
                .get("modelId")
                .and_then(Value::as_str)
                .filter(|s| wire::id_text(s))
                .ok_or_else(invalid)?;
            if !ids.insert(id) {
                return Err(invalid());
            }
        }
        let mut data = Vec::new();
        for model in &self.0["model"].options {
            let efforts: Vec<_> = self.0["thought_level"]
                .options
                .iter()
                .filter(|level| ids.contains(format!("{}-{}", model.value, level.value).as_str()))
                .map(|level| json!({"reasoningEffort":level.value}))
                .collect();
            if !efforts.is_empty() {
                data.push(json!({"id":model.value,"model":model.value,"resolvedModel":model.value,"displayName":model.value,"supportedReasoningEfforts":efforts}));
            }
        }
        if data.is_empty() {
            return Err(Provider::acp_unverified());
        }
        Ok(json!({"data":data,"nextCursor":null}))
    }
}

pub(crate) fn admitted_subscription(value: &Value) -> bool {
    // This is the Google One Starter subscription confirmed by native acceptance.
    // A purported model or a list of available sign-in methods does not identify billing.
    value
        .pointer("/_meta/antigravity/tier/id")
        .and_then(Value::as_str)
        == Some("g1-plus-tier")
}
impl Transport {
    pub(crate) fn metadata_call(
        &mut self,
        method: Method,
        params: Value,
        deadline: Instant,
    ) -> Result<std::result::Result<Value, i64>> {
        let ticket = self.begin(method, params, deadline)?;
        loop {
            match self.poll(deadline)? {
                Some(Event::Reply(t, outcome)) if t == ticket => return Ok(outcome),
                Some(Event::Update {
                    update: wire::Update::Other | wire::Update::Usage,
                    ..
                })
                | None => {}
                Some(_) => {
                    self.retired = true;
                    return Err(invalid());
                }
            }
        }
    }
    pub(crate) fn account(&mut self, cwd: &std::path::Path, deadline: Instant) -> Result<Account> {
        self.initialize(deadline)?;
        self.account_after_initialize(cwd, deadline)
    }
    pub(crate) fn account_after_initialize(
        &mut self,
        cwd: &std::path::Path,
        deadline: Instant,
    ) -> Result<Account> {
        let opened = self.metadata_call(
            Method::New {
                owner: Uuid::new_v4(),
            },
            json!({"cwd":cwd,"mcpServers":[]}),
            deadline,
        )?;
        let session = match opened {
            Ok(session) => session,
            Err(-32000) => return Ok(Account::Missing), // ACP AUTH_REQUIRED
            Err(_) => return Err(Error::provider_failed("Provider status command failed.")),
        };
        if !admitted_subscription(&session) {
            return Err(Error::authentication_required(
                "Provider account does not match the selected authentication method.",
            ));
        }
        let catalog = Options::decode(&session)?.catalog(&session)?;
        if self
            .peer
            .hello
            .as_ref()
            .is_some_and(|h| h.agent_capabilities.session_capabilities.close.is_some())
        {
            let id = wire::session_id(&session)?;
            self.metadata_call(
                Method::Close { session: id.into() },
                json!({"sessionId":id}),
                deadline,
            )?
            .map_err(|_| invalid())?;
        }
        Ok(Account::Subscription { catalog })
    }
}
