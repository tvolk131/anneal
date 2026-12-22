//! Read-only packages for selected tests on macOS. A validated package
//! set can serve concurrent readers. No test ever owns the template.
use anneal_action::{Action, ArtifactKind};
use std::path::Path;

pub(crate) fn enabled(action: &Action) -> bool {
    cfg!(target_os = "macos")
        && action.is_test()
        && crate::rustc_cache::is_eligible(action)
        && action.env().contains_key("ANNEAL_TEST_VENDOR")
        && action.env().contains_key("ANNEAL_CARGO_BUILD_EPOCH")
        && action.config().axes().exec_mode == anneal_core::ExecMode::Incremental
        && action.states().is_empty()
        && action.working_directory() == Path::new(".")
        && action
            .inputs()
            .values()
            .any(|i| i.path.starts_with("vendor"))
        && action
            .inputs()
            .values()
            .filter(|i| i.path.starts_with("vendor"))
            .all(|i| {
                i.path.parent() == Some(Path::new("vendor"))
                    && i.kind == ArtifactKind::Tree
                    && !i.writable
                    && !i.mirror_to_tree
            })
}

/// Clone a complete package set in one operation, or let ordinary staging
/// materialize each input privately if the volume cannot clone it.
pub(crate) fn stage(
    guard: &anneal_store::WorkspaceGuard,
    action: &Action,
    cwd: &Path,
) -> std::io::Result<bool> {
    #[cfg(target_os = "macos")]
    {
        use anneal_action::InputSource;
        let mut packages = std::collections::BTreeMap::new();
        for input in action
            .inputs()
            .values()
            .filter(|i| i.path.starts_with("vendor"))
        {
            let (Some(name), InputSource::Blob(digest)) = (input.path.file_name(), &input.source)
            else {
                return Ok(false);
            };
            if packages.insert(name.into(), *digest).is_some() {
                return Ok(false);
            }
        }
        let Ok(view) = guard.tree_set_mount(&packages) else {
            return Ok(false);
        };
        crate::warm::clone_path(&view, &cwd.join("vendor"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (guard, action, cwd);
        Ok(false)
    }
}
