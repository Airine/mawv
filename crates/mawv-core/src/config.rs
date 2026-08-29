use crate::{ErrorCode, MawvError, Result};
use globset::{GlobBuilder, GlobMatcher};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, path::Path};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectConfig {
    pub control: ControlConfig,
    pub runtime: RuntimeConfig,
    pub validation: Vec<ValidationStep>,
    pub sandbox: SandboxConfig,
    pub scope: ScopeConfig,
    pub derived: DerivedConfig,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ControlConfig {
    pub role_auth: RoleAuthMode,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoleAuthMode {
    #[default]
    TrustedLocal,
    Required,
}

impl ProjectConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let bytes = fs::read(path).map_err(|error| {
            MawvError::new(
                ErrorCode::InvalidRequest,
                format!("cannot read {}: {error}", path.display()),
            )
        })?;
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| MawvError::new(ErrorCode::InvalidRequest, ".mawv.toml must be UTF-8"))?;
        let config: Self = toml::from_str(text)?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        for pattern in self
            .scope
            .reserved_paths
            .iter()
            .chain(self.derived.lockfiles.iter())
            .chain(self.derived.migrations.iter())
            .chain(self.runtime.restart_on.iter())
            .chain(self.scope.shared_owners.keys())
        {
            compile_glob(pattern)?;
        }
        for step in &self.validation {
            if step.name.trim().is_empty() || step.command.trim().is_empty() {
                return Err(MawvError::new(
                    ErrorCode::InvalidRequest,
                    "validation names and commands cannot be empty",
                ));
            }
        }
        for endpoint in &self.runtime.endpoints {
            if endpoint.name.trim().is_empty()
                || endpoint.port == 0
                || !matches!(endpoint.scheme.as_str(), "http" | "https")
                || !endpoint.path.starts_with('/')
            {
                return Err(MawvError::new(
                    ErrorCode::InvalidRequest,
                    "runtime endpoints require a name, non-zero port, http(s) scheme, and absolute path",
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RuntimeConfig {
    pub start: Option<String>,
    pub stop: Option<String>,
    pub health: Option<String>,
    pub restart_on: Vec<String>,
    pub endpoints: Vec<RuntimeEndpoint>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RuntimeEndpoint {
    pub name: String,
    pub scheme: String,
    pub port: u16,
    pub path: String,
}

impl Default for RuntimeEndpoint {
    fn default() -> Self {
        Self {
            name: String::new(),
            scheme: "http".into(),
            port: 0,
            path: "/".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ValidationStep {
    pub name: String,
    pub kind: ValidationKind,
    pub command: String,
    pub timeout_seconds: u64,
    pub writable_cache_mounts: Vec<String>,
}

impl Default for ValidationStep {
    fn default() -> Self {
        Self {
            name: String::new(),
            kind: ValidationKind::Build,
            command: String::new(),
            timeout_seconds: 300,
            writable_cache_mounts: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValidationKind {
    #[default]
    Build,
    Typecheck,
    Contract,
    Smoke,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SandboxConfig {
    pub network: NetworkPolicy,
    pub memory_mb: u64,
    pub cpu_percent: u16,
    pub credentials: Vec<CredentialMount>,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            network: NetworkPolicy::Shared,
            memory_mb: 4096,
            cpu_percent: 200,
            credentials: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkPolicy {
    #[default]
    Shared,
    None,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialMount {
    pub source: String,
    pub target: String,
    #[serde(default = "default_true")]
    pub read_only: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScopeConfig {
    pub reserved_paths: Vec<String>,
    pub shared_owners: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DerivedConfig {
    pub lockfiles: Vec<String>,
    pub migrations: Vec<String>,
}

impl Default for DerivedConfig {
    fn default() -> Self {
        Self {
            lockfiles: vec![
                "pnpm-lock.yaml".into(),
                "package-lock.json".into(),
                "yarn.lock".into(),
                "Cargo.lock".into(),
            ],
            migrations: vec!["**/migrations/**".into()],
        }
    }
}

pub(crate) fn compile_glob(pattern: &str) -> Result<GlobMatcher> {
    GlobBuilder::new(pattern)
        .literal_separator(true)
        .case_insensitive(false)
        .backslash_escape(false)
        .build()
        .map(|glob| glob.compile_matcher())
        .map_err(|error| {
            MawvError::new(
                ErrorCode::InvalidRequest,
                format!("invalid scope glob {pattern:?}: {error}"),
            )
        })
}
