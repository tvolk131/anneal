//! Integration tests for the public `anneal_exec::hermit` API surface.

use std::path::PathBuf;

use anneal_exec::hermit::{self, Backend};

#[test]
fn pin_env_matches_rust_constants() {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let pin_path = manifest_dir.join("../../scripts/hermit/pin.env");
    let contents = std::fs::read_to_string(&pin_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", pin_path.display()));

    let lookup = |key: &str| -> String {
        contents
            .lines()
            .find_map(|line| {
                let line = line.trim();
                let rest = line.strip_prefix(key)?.strip_prefix('=')?;
                Some(rest.trim_matches('"').to_owned())
            })
            .unwrap_or_else(|| panic!("missing key {key} in {}", pin_path.display()))
    };

    assert_eq!(lookup("HERMIT_VERSION"), hermit::PINNED_VERSION);
    assert_eq!(lookup("HERMIT_UPSTREAM_COMMIT"), hermit::PINNED_COMMIT);
    assert_eq!(lookup("HERMIT_EPOCH"), hermit::DEFAULT_EPOCH);
    assert_eq!(lookup("HERMIT_SEED"), hermit::DEFAULT_SEED.to_string());
    assert_eq!(
        lookup("HERMIT_SCHED_SEED"),
        hermit::DEFAULT_SCHED_SEED.to_string()
    );
    assert_eq!(lookup("HERMIT_CPU_PROFILE"), hermit::DEFAULT_CPU_PROFILE);
}

#[test]
fn public_api_signature_and_traits_match_contract() {
    fn assert_backend_surface<T: Clone + std::fmt::Debug>() {}
    assert_backend_surface::<Backend>();

    // Compile-time check of the exact public method signatures.
    let _discover: fn() -> Result<Backend, String> = hermit::discover;
    let _identity: fn(&Backend) -> String = Backend::identity;
    let _roots: fn(&Backend) -> Vec<PathBuf> = Backend::roots;
    let _wrap: fn(&Backend, &[String]) -> Vec<String> = Backend::wrap;
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
#[test]
fn discover_fails_closed_on_unsupported_host_platform() {
    let err = hermit::discover().unwrap_err();
    assert!(
        err.contains("Linux x86_64"),
        "expected fail-closed Linux x86_64 refusal, got: {err}"
    );
    assert!(
        err.contains(std::env::consts::OS) && err.contains(std::env::consts::ARCH),
        "expected host os/arch in refusal, got: {err}"
    );
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn discover_matches_host_configuration_on_linux_x86_64() {
    let has_bin = std::env::var_os(hermit::ENV_BIN).is_some_and(|v| !v.is_empty());
    let has_sha = std::env::var_os(hermit::ENV_SHA256).is_some_and(|v| !v.is_empty());

    if !(has_bin && has_sha) {
        let err = hermit::discover().unwrap_err();
        assert!(
            err.contains(hermit::ENV_BIN) || err.contains(hermit::ENV_SHA256),
            "expected missing env refusal when unconfigured, got: {err}"
        );
        return;
    }

    let backend =
        hermit::discover().expect("configured Linux x86_64 Hermit host must pass discovery");
    assert!(!backend.identity().is_empty());
    assert!(!backend.identity().starts_with("host:"));
    assert!(!backend.roots().is_empty());
    for root in backend.roots() {
        assert!(
            root.starts_with("/nix/store"),
            "all Hermit roots must be confined to /nix/store, got {}",
            root.display()
        );
    }
    let wrapped = backend.wrap(&["/bin/true".to_owned()]);
    assert!(wrapped.iter().any(|a| a == "--strict"));
    assert!(wrapped.iter().any(|a| a == "--backend=ptrace"));
    assert_eq!(wrapped.last().map(String::as_str), Some("/bin/true"));
}
