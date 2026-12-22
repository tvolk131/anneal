//! Opt-in execution policy. Keep sandbox enforcement and cache eligibility
//! independent of cooperative normalization.
use crate::{hermit, normalize, ExecError};
use anneal_action::{Action, CachePolicy, ExecutionMode, LocalIpc, Toolchain};
use anneal_core::Digest;
use std::borrow::Cow;

#[derive(Clone, Debug, Default)]
pub enum ExecutionPolicy {
    #[default]
    Standard,
    Normalized,
    Hermit(hermit::Backend),
}

impl ExecutionPolicy {
    pub fn resolve(name: &str) -> Result<Self, String> {
        match name {
            "standard" => Ok(Self::Standard),
            "normalized" => Ok(Self::Normalized),
            "hermit" => hermit::discover().map(Self::Hermit),
            _ => Err(format!(
                "unknown execution policy {name:?}, expected standard, normalized or hermit"
            )),
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Normalized => "normalized",
            Self::Hermit(_) => "hermit",
        }
    }

    pub fn identity(&self) -> String {
        match self {
            Self::Standard => String::new(),
            Self::Normalized => format!("normalized:{}", normalize::VERSION),
            Self::Hermit(backend) => {
                format!("hermit:{}:{}", normalize::VERSION, backend.identity())
            }
        }
    }

    pub fn is_hermit(&self) -> bool {
        matches!(self, Self::Hermit(_))
    }

    pub(crate) fn prepare<'a>(&self, action: &'a Action) -> Result<Cow<'a, Action>, ExecError> {
        // Pinned fetches and built-in pure transforms never launch a guest.
        if matches!(self, Self::Standard)
            || action.fetch_url().is_some()
            || action.oci_spec().is_some()
            || action.zip_extract_spec().is_some()
        {
            return Ok(Cow::Borrowed(action));
        }
        let reject = |reason: &str| ExecError::VerificationFailed {
            action: action.name().to_owned(),
            reason: format!("{} execution policy requires {reason}", self.name()),
        };
        if action.execution_mode() != ExecutionMode::Sealed {
            return Err(reject("a sealed action"));
        }
        let wrapper = if let Self::Hermit(backend) = self {
            if matches!(action.cache_policy(), CachePolicy::FixedOutput { .. }) {
                return Err(reject("native digest-pinned downloads for fixed outputs"));
            }
            if action.allows_network()
                || action.local_ipc() != LocalIpc::None
                || !action.states().is_empty()
                || action.toolchains().values().any(Toolchain::is_host_probed)
            {
                return Err(reject(
                    "pinned toolchains and stateless actions without network or IPC",
                ));
            }
            if action
                .env()
                .keys()
                .any(|k| k.starts_with("LD_") || k.starts_with("HERMIT_"))
            {
                return Err(reject("an environment without LD_* or HERMIT_* overrides"));
            }
            let tool = Toolchain::new("anneal-hermit", backend.identity(), vec![], backend.roots())
                .map_err(ExecError::InvalidAction)?;
            Some((tool, backend.wrap(action.command())))
        } else {
            None
        };
        action
            .with_execution_profile(
                Digest::of(self.identity().as_bytes()),
                normalize::environment(action.env()),
                wrapper,
            )
            .map(Cow::Owned)
            .map_err(ExecError::InvalidAction)
    }
}
