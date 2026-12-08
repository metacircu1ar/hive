//! Hive-owned data families frozen for the first supported release.
use hive_input::compatibility::{Entry, Released};

pub const EXTERNAL_MCP: &[&str] = &["2025-11-25"];
pub const CLAUDE_MCP: &[&str] = &["2024-11-05"];

pub const STATE: Entry = Entry {
    name: "state",
    current: 2,
    minimum: 1,
    maximum: 2,
    released: &[
        Released {
            product_version: "0.1.0",
            number: 1,
            fingerprint: "9c501bef9c7f7096a6c51f47d073527fd97d04b6d1641a4d727425a470390bf1",
        },
        Released {
            product_version: "0.2.0",
            number: 2,
            fingerprint: "212432b13ae7cb63f993ba2d1bf780d198546eb2acf6173456057e88cd5cce2d",
        },
        Released {
            product_version: "0.2.1",
            number: 2,
            fingerprint: "212432b13ae7cb63f993ba2d1bf780d198546eb2acf6173456057e88cd5cce2d",
        },
    ],
};
pub const SHELL: Entry = Entry {
    name: "shell_protocol",
    current: 1,
    minimum: 1,
    maximum: 1,
    released: &[
        Released {
            product_version: "0.1.0",
            number: 1,
            fingerprint: "b7f35d9daff4bed6b351e83d1ebd9213bbe7594aa04b2591beb2216f37539bc7",
        },
        Released {
            product_version: "0.2.0",
            number: 1,
            fingerprint: "b7f35d9daff4bed6b351e83d1ebd9213bbe7594aa04b2591beb2216f37539bc7",
        },
        Released {
            product_version: "0.2.1",
            number: 1,
            fingerprint: "b7f35d9daff4bed6b351e83d1ebd9213bbe7594aa04b2591beb2216f37539bc7",
        },
    ],
};
pub const CONTROL: Entry = Entry {
    name: "control_protocol",
    current: 2,
    minimum: 1,
    maximum: 2,
    released: &[
        Released {
            product_version: "0.1.0",
            number: 1,
            fingerprint: "75c79c51d74c978786e023be9e27a224f456739b40abf806ce246ef1e95f6bb9",
        },
        Released {
            product_version: "0.2.0",
            number: 2,
            fingerprint: "ffaafcff4f5c0ef4f3a6de9621aad24bb721ffd682d18d29f81f940f1e37c255",
        },
        Released {
            product_version: "0.2.1",
            number: 2,
            fingerprint: "ffaafcff4f5c0ef4f3a6de9621aad24bb721ffd682d18d29f81f940f1e37c255",
        },
    ],
};
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(try_from = "u32", into = "u32")]
pub enum AgentCatalog {
    V1,
    V2,
}
impl AgentCatalog {
    pub const CURRENT: Self = Self::V2;

    pub(crate) fn require_v1(self, agent: &str) -> crate::error::Result<()> {
        if self == Self::V1 {
            return Ok(());
        }
        let message = uuid::Uuid::parse_str(agent).map_or_else(
            |_| "This agent's tool catalog requires Hive control protocol 2.".to_owned(),
            |id| format!("Agent {id} uses a tool catalog that requires Hive control protocol 2."),
        );
        Err(crate::error::Error::IncompatibleProtocol {
            message: message.into(),
            source: None,
        })
    }

    pub const fn number(self) -> u32 {
        match self {
            Self::V1 => 1,
            Self::V2 => 2,
        }
    }
}
impl TryFrom<u32> for AgentCatalog {
    type Error = &'static str;

    fn try_from(number: u32) -> Result<Self, Self::Error> {
        match number {
            1 => Ok(Self::V1),
            2 => Ok(Self::V2),
            _ => Err("Unsupported Hive agent tool catalog"),
        }
    }
}
impl From<AgentCatalog> for u32 {
    fn from(catalog: AgentCatalog) -> Self {
        catalog.number()
    }
}

pub const AGENT_CATALOG: Entry = Entry {
    name: "agent_catalog",
    current: AgentCatalog::CURRENT.number(),
    minimum: 1,
    maximum: 2,
    released: &[
        Released {
            product_version: "0.1.0",
            number: 1,
            fingerprint: "e72f7d92f643190d1d3f021876bb94f8903bf575e1af0924c13a7d178fb2ca14",
        },
        Released {
            product_version: "0.2.0",
            number: 2,
            fingerprint: "0912e0990d38dd63cd5d0a5dd7b904bb1f691d4ed22ee3b265ec6b3268deb1d4",
        },
        Released {
            product_version: "0.2.1",
            number: 2,
            fingerprint: "0912e0990d38dd63cd5d0a5dd7b904bb1f691d4ed22ee3b265ec6b3268deb1d4",
        },
    ],
};
pub const CONTROL_PROTOCOL: u32 = CONTROL.current;
pub const CONTROL_RANGE: hive_input::compatibility::ProtocolRange =
    hive_input::compatibility::ProtocolRange::for_entry(&CONTROL);
pub const COLLECTOR: Entry = Entry {
    name: "collector",
    current: 1,
    minimum: 1,
    maximum: 1,
    released: &[
        Released {
            product_version: "0.1.0",
            number: 1,
            fingerprint: "bfaa8c1d7ddf988855254f748d66bd424f05528a4a7cc5cace04fd0f341dafd0",
        },
        Released {
            product_version: "0.2.0",
            number: 1,
            fingerprint: "bfaa8c1d7ddf988855254f748d66bd424f05528a4a7cc5cace04fd0f341dafd0",
        },
        Released {
            product_version: "0.2.1",
            number: 1,
            fingerprint: "bfaa8c1d7ddf988855254f748d66bd424f05528a4a7cc5cace04fd0f341dafd0",
        },
    ],
};
pub const CONTROLLER_EXPORT: Entry = Entry {
    name: "controller_export",
    current: 1,
    minimum: 1,
    maximum: 1,
    released: &[
        Released {
            product_version: "0.1.0",
            number: 1,
            fingerprint: "be049fa30c3c9d4f1da820300c53edf260be6f08bcc7ca3639ce7953b75f28a3",
        },
        Released {
            product_version: "0.2.0",
            number: 1,
            fingerprint: "be049fa30c3c9d4f1da820300c53edf260be6f08bcc7ca3639ce7953b75f28a3",
        },
        Released {
            product_version: "0.2.1",
            number: 1,
            fingerprint: "be049fa30c3c9d4f1da820300c53edf260be6f08bcc7ca3639ce7953b75f28a3",
        },
    ],
};
pub const FORMATS: &[Entry] = &[
    STATE,
    COLLECTOR,
    CONTROLLER_EXPORT,
    CONTROL,
    AGENT_CATALOG,
    SHELL,
];

#[cfg(test)]
pub(crate) fn contract(name: &str, actual: &impl serde::Serialize) {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/compatibility/contracts")
        .join(name);
    let mut bytes = serde_json::to_vec_pretty(actual).unwrap();
    bytes.push(b'\n');
    if std::env::var_os("COMB_RECORD_GOLDENS").is_some() {
        atomic_fs::Publisher::new(
            (hive_setup_support::names::PUBLICATION_OPTIONS).with_mode(0o644),
        )
        .write(&path, &bytes)
        .unwrap();
    }
    assert_eq!(std::fs::read(&path).unwrap(), bytes, "{name}");
}

#[cfg(test)]
#[test]
fn compatibility_registry_matches_contract_inventory() {
    let expected: serde_json::Value =
        serde_json::from_str(include_str!("compatibility/registry.json")).unwrap();
    assert_eq!(serde_json::to_value(FORMATS).unwrap(), expected);
}

pub(crate) fn native_permission_requires_v2() -> crate::error::Error {
    crate::error::Error::incompatible_protocol(
        "Native provider permissions require Hive control protocol 2.",
    )
}

pub(crate) fn newer() -> crate::error::Error {
    crate::error::Error::newer_format(
        "This data uses a newer format. The required product release is unknown to \
            this build; keep the data unchanged and use its producing build or a newer \
            supported build.",
    )
}
