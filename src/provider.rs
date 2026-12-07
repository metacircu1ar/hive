//! Provider identity and common configuration-name validation.
use serde::{Deserialize, Serialize};

#[derive(
    Clone,
    Copy,
    Debug,
    Deserialize,
    Serialize,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    schemars::JsonSchema,
    clap::ValueEnum,
)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Codex,
    Claude,
    Antigravity,
}

impl Provider {
    pub(crate) fn require_runtime(self) -> crate::error::Result<()> {
        if self == Self::Antigravity {
            return Err(Self::acp_unverified());
        }
        Ok(())
    }

    pub(crate) fn acp_unverified() -> crate::error::Error {
        crate::error::Error::unsupported_provider(
            "Native Antigravity ACP capabilities have not been verified.",
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Antigravity => "antigravity",
        }
    }
}

pub(crate) fn valid_name(name: &str) -> bool {
    hive_input::validate::config_name(name).is_ok()
}
