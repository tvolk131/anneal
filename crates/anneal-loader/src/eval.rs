//! Starlark evaluation, isolated here so the rest of the crate never sees a Starlark
//! type. Rule primitives are registered as globals; each call records a [`RawTarget`]
//! — name, kind, raw attribute values, and source location — into a collector.
//!
//! Attribute values are converted to a schema-agnostic [`RawValue`] here (mirroring
//! the Starlark types written in the file). Schema application — required/unknown
//! checks and string→label coercion — happens later in `validate`, where the rule
//! registry is in hand.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use starlark::any::ProvidesStaticType;
use starlark::collections::SmallMap;
use starlark::environment::{FrozenModule, Globals, GlobalsBuilder, Module};
use starlark::eval::{Evaluator, FileLoader};
use starlark::starlark_module;
use starlark::syntax::{AstModule, Dialect};
use starlark::values::dict::DictRef;
use starlark::values::list::ListRef;
use starlark::values::none::NoneType;
use starlark::values::Value;

use crate::libraries::{self, External};

/// A raw attribute value, mirroring the Starlark types a `BUILD` file can write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RawValue {
    String(String),
    Int(i64),
    Bool(bool),
    StringList(Vec<String>),
    /// A table written `{ "key": value, … }`. Values may themselves be any
    /// `RawValue` (including nested tables), so a rule can take structured attributes
    /// like `scripts = { "test": { "kind": "test" } }`. Keys must be strings.
    Dict(BTreeMap<String, RawValue>),
}

/// A target as recorded during evaluation, before schema validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawTarget {
    pub kind: String,
    pub name: String,
    pub attrs: BTreeMap<String, RawValue>,
    pub location: Option<String>,
}

/// Output of evaluating one `BUILD` file, including every `.bzl` file transitively
/// loaded during evaluation (as clean workspace-relative paths).
#[derive(Debug)]
pub(crate) struct EvalOutput {
    pub targets: Vec<RawTarget>,
    pub bzl_deps: Vec<PathBuf>,
}

#[derive(Clone)]
struct CachedBzl {
    module: FrozenModule,
    /// Clean workspace-relative paths of all `.bzl` files transitively loaded
    /// by this module (including the module itself).
    deps: BTreeSet<PathBuf>,
}

/// Shared Starlark globals (standard library + Anneal rule primitives), built once
/// per process instead of once per `BUILD` file.
fn shared_globals() -> &'static Globals {
    static GLOBALS: OnceLock<Globals> = OnceLock::new();
    GLOBALS.get_or_init(|| GlobalsBuilder::standard().with(build_globals).build())
}

/// Reusable Starlark evaluation session for loading one or more `BUILD` files in
/// a workspace, sharing immutable globals and evaluated `.bzl` [`FrozenModule`]s.
pub(crate) struct EvalSession {
    workspace_root: Option<PathBuf>,
    bzl_cache: RefCell<HashMap<PathBuf, CachedBzl>>,
    bzl_evals: Cell<usize>,
    /// `anneal.libraries.lock`, read on the first `@alias//` load only.
    external: OnceCell<Result<Option<External>, String>>,
}

impl EvalSession {
    pub(crate) fn new(workspace_root: Option<&Path>) -> Self {
        EvalSession {
            workspace_root: workspace_root.map(Path::to_path_buf),
            bzl_cache: RefCell::new(HashMap::new()),
            bzl_evals: Cell::new(0),
            external: OnceCell::new(),
        }
    }

    /// The workspace's locked libraries (never fetches; reads only the lock).
    fn external(&self, load_path: &str) -> anyhow::Result<&External> {
        let Some(root) = &self.workspace_root else {
            return Err(anyhow::anyhow!(
                "cannot load {load_path:?} without a workspace root on disk"
            ));
        };
        match self.external.get_or_init(|| External::open(root)) {
            Ok(Some(external)) => Ok(external),
            Ok(None) => Err(anyhow::anyhow!(
                "cannot load {load_path:?}: this workspace has no {}; declare libraries in {} \
                 and run `anneal libraries sync` (loads never fetch)",
                libraries::LOCK_FILE,
                libraries::MANIFEST_FILE
            )),
            Err(e) => Err(anyhow::anyhow!("cannot load {load_path:?}: {e}")),
        }
    }

    pub(crate) fn bzl_evals(&self) -> usize {
        self.bzl_evals.get()
    }

    /// Parse and evaluate one `BUILD` file, returning its raw target declarations
    /// and every transitive `.bzl` file loaded during evaluation.
    pub(crate) fn evaluate(
        &self,
        filename: &str,
        package: &str,
        source: &str,
    ) -> Result<EvalOutput, starlark::Error> {
        let ast = AstModule::parse(filename, source.to_owned(), &Dialect::Standard)?;
        let globals = shared_globals();
        let loading = RefCell::new(Vec::new());
        let recorded_deps = RefCell::new(BTreeSet::new());
        let loader = WorkspaceBzlLoader {
            session: self,
            current_package: package.to_owned(),
            library: None,
            loading: &loading,
            recorded_deps: &recorded_deps,
        };
        let collector = Collector {
            targets: RefCell::new(Vec::new()),
            seen: RefCell::new(BTreeSet::new()),
        };
        Module::with_temp_heap(|module| {
            let mut eval = Evaluator::new(&module);
            eval.extra = Some(&collector);
            eval.set_loader(&loader);
            eval.eval_module(ast, globals)?;
            starlark::Result::Ok(())
        })?;
        Ok(EvalOutput {
            targets: collector.targets.into_inner(),
            bzl_deps: recorded_deps.into_inner().into_iter().collect(),
        })
    }
}

/// Per-evaluation collector, reached by rule primitives via `eval.extra`.
#[derive(ProvidesStaticType)]
struct Collector {
    targets: RefCell<Vec<RawTarget>>,
    /// Target names already declared in this package (duplicate detection).
    seen: RefCell<BTreeSet<String>>,
}

/// Record one rule invocation. Shared by every rule-primitive global.
fn record<'v>(
    eval: &mut Evaluator<'v, '_, '_>,
    kind: &'static str,
    name: String,
    kwargs: SmallMap<String, Value<'v>>,
) -> anyhow::Result<NoneType> {
    let location = eval.call_stack_top_location().map(|span| span.to_string());

    let collector = eval
        .extra
        .ok_or_else(|| {
            anyhow::anyhow!(
                "rule `{kind}` cannot be called at top level of a `.bzl` file; \
                 call it from a `BUILD` file or inside a macro invoked by `BUILD`"
            )
        })?
        .downcast_ref::<Collector>()
        .expect("eval.extra is a Collector");

    if !collector.seen.borrow_mut().insert(name.clone()) {
        return Err(anyhow::anyhow!(
            "duplicate target name {name:?} in this package"
        ));
    }

    let mut attrs = BTreeMap::new();
    for (key, value) in kwargs {
        attrs.insert(key, raw_from_value(value)?);
    }

    collector.targets.borrow_mut().push(RawTarget {
        kind: kind.to_owned(),
        name,
        attrs,
        location,
    });
    Ok(NoneType)
}

/// Convert a Starlark value into a [`RawValue`]. Errors (with a source span, since we
/// are inside the rule call) on unsupported shapes.
fn raw_from_value(value: Value) -> anyhow::Result<RawValue> {
    if let Some(s) = value.unpack_str() {
        return Ok(RawValue::String(s.to_owned()));
    }
    if let Some(b) = value.unpack_bool() {
        return Ok(RawValue::Bool(b));
    }
    if let Some(i) = value.unpack_i32() {
        return Ok(RawValue::Int(i as i64));
    }
    if let Some(list) = ListRef::from_value(value) {
        let mut items = Vec::with_capacity(list.len());
        for item in list.iter() {
            match item.unpack_str() {
                Some(s) => items.push(s.to_owned()),
                None => {
                    return Err(anyhow::anyhow!(
                        "list attributes may only contain strings, found `{}`",
                        item.get_type()
                    ))
                }
            }
        }
        return Ok(RawValue::StringList(items));
    }
    if let Some(dict) = DictRef::from_value(value) {
        let mut map = BTreeMap::new();
        for (key, val) in dict.iter() {
            let key = key.unpack_str().ok_or_else(|| {
                anyhow::anyhow!("dict keys must be strings, found `{}`", key.get_type())
            })?;
            map.insert(key.to_owned(), raw_from_value(val)?);
        }
        return Ok(RawValue::Dict(map));
    }
    Err(anyhow::anyhow!(
        "unsupported attribute value of type `{}`",
        value.get_type()
    ))
}

#[starlark_module]
fn build_globals(builder: &mut GlobalsBuilder) {
    fn genrule<'v>(
        #[starlark(require = named)] name: String,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        record(eval, "genrule", name, kwargs)
    }

    fn command_test<'v>(
        #[starlark(require = named)] name: String,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        record(eval, "command_test", name, kwargs)
    }

    fn browser_test<'v>(
        #[starlark(require = named)] name: String,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        record(eval, "browser_test", name, kwargs)
    }

    fn http_file<'v>(
        #[starlark(require = named)] name: String,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        record(eval, "http_file", name, kwargs)
    }

    fn http_archive<'v>(
        #[starlark(require = named)] name: String,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        record(eval, "http_archive", name, kwargs)
    }

    fn service<'v>(
        #[starlark(require = named)] name: String,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        record(eval, "service", name, kwargs)
    }

    fn subtree<'v>(
        #[starlark(require = named)] name: String,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        record(eval, "subtree", name, kwargs)
    }

    fn overlay_tree<'v>(
        #[starlark(require = named)] name: String,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        record(eval, "overlay_tree", name, kwargs)
    }

    fn patch_tree<'v>(
        #[starlark(require = named)] name: String,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        record(eval, "patch_tree", name, kwargs)
    }

    fn git_repository<'v>(
        #[starlark(require = named)] name: String,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        record(eval, "git_repository", name, kwargs)
    }

    fn github_repository<'v>(
        #[starlark(require = named)] name: String,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        record(eval, "github_repository", name, kwargs)
    }

    fn tar_pkg<'v>(
        #[starlark(require = named)] name: String,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        record(eval, "tar_pkg", name, kwargs)
    }

    fn oci_image<'v>(
        #[starlark(require = named)] name: String,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        record(eval, "oci_image", name, kwargs)
    }

    fn filegroup<'v>(
        #[starlark(require = named)] name: String,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        record(eval, "filegroup", name, kwargs)
    }

    fn alias<'v>(
        #[starlark(require = named)] name: String,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        record(eval, "alias", name, kwargs)
    }

    fn cargo_workspace<'v>(
        #[starlark(require = named)] name: String,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        record(eval, "cargo_workspace", name, kwargs)
    }

    fn nickel_eval<'v>(
        #[starlark(require = named)] name: String,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        record(eval, "nickel_eval", name, kwargs)
    }

    fn npm_workspace<'v>(
        #[starlark(require = named)] name: String,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        record(eval, "npm_workspace", name, kwargs)
    }

    fn pnpm_workspace<'v>(
        #[starlark(require = named)] name: String,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        record(eval, "pnpm_workspace", name, kwargs)
    }

    fn python_workspace<'v>(
        #[starlark(require = named)] name: String,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        record(eval, "python_workspace", name, kwargs)
    }
}

/// Starlark [`FileLoader`] resolving `.bzl` macro files inside a workspace.
/// Supports `//pkg:file.bzl`, `//:file.bzl`, and package-relative `:file.bzl`,
/// including transitive `.bzl` loads, with cycle detection and workspace-escape
/// rejection. `@alias//pkg:file.bzl` loads a locked external library (see
/// [`crate::libraries`]); inside a library, `//` and `:` stay within it.
struct WorkspaceBzlLoader<'a> {
    session: &'a EvalSession,
    current_package: String,
    /// The locked library the loading file belongs to (`None`: the workspace).
    library: Option<String>,
    loading: &'a RefCell<Vec<PathBuf>>,
    recorded_deps: &'a RefCell<BTreeSet<PathBuf>>,
}

/// A resolved `load()` target.
struct ResolvedBzl {
    abs: PathBuf,
    /// Workspace-relative path recorded for cache invalidation.
    rel: PathBuf,
    package: String,
    library: Option<String>,
    /// Display name used in diagnostics and spans.
    display: String,
}

impl WorkspaceBzlLoader<'_> {
    fn resolve_bzl(&self, load_path: &str) -> anyhow::Result<ResolvedBzl> {
        let Some(ws_root) = &self.session.workspace_root else {
            return Err(anyhow::anyhow!(
                "cannot load {load_path:?} without a workspace root on disk"
            ));
        };
        let invalid = || {
            anyhow::anyhow!(
                "invalid load path {load_path:?}: expected `//pkg:file.bzl`, `:file.bzl` \
                 or `@library//pkg:file.bzl`"
            )
        };
        // Which tree the path is relative to: a locked library or the workspace.
        let (library, local) = if let Some(after_at) = load_path.strip_prefix('@') {
            let (alias, rest) = after_at.split_once("//").ok_or_else(invalid)?;
            libraries::validate_alias(alias)
                .map_err(|e| anyhow::anyhow!("{e} in {load_path:?}"))?;
            let external = self.session.external(load_path)?;
            let lib = external
                .lookup(self.library.as_deref(), alias)
                .map_err(|e| anyhow::anyhow!("cannot load {load_path:?}: {e}"))?;
            (Some(lib), &load_path[load_path.len() - rest.len() - 2..])
        } else if let Some(name) = &self.library {
            let lib = self
                .session
                .external(load_path)?
                .library(name)
                .map_err(|e| anyhow::anyhow!("cannot load {load_path:?}: {e}"))?;
            (Some(lib), load_path)
        } else {
            (None, load_path)
        };

        let (pkg, file) = if let Some(rest) = local.strip_prefix("//") {
            let Some((pkg, file)) = rest.split_once(':') else {
                return Err(invalid());
            };
            (pkg.to_owned(), file)
        } else if let Some(file) = local.strip_prefix(':') {
            (self.current_package.clone(), file)
        } else {
            return Err(invalid());
        };

        if !file.ends_with(".bzl") {
            return Err(anyhow::anyhow!(
                "load path {load_path:?} must reference a `.bzl` file"
            ));
        }

        let mut rel = PathBuf::new();
        if !pkg.is_empty() {
            for comp in Path::new(&pkg).components() {
                match comp {
                    Component::Normal(seg) => rel.push(seg),
                    _ => {
                        return Err(anyhow::anyhow!(
                            "load path {load_path:?} contains invalid package segment"
                        ))
                    }
                }
            }
        }
        let file_path = Path::new(file);
        if file_path.is_absolute() || file.is_empty() {
            return Err(anyhow::anyhow!(
                "load path {load_path:?} contains invalid file name"
            ));
        }
        for comp in file_path.components() {
            match comp {
                Component::Normal(seg) => rel.push(seg),
                _ => {
                    return Err(anyhow::anyhow!(
                        "load path {load_path:?} may not escape the workspace"
                    ))
                }
            }
        }

        match library {
            None => Ok(ResolvedBzl {
                abs: ws_root.join(&rel),
                display: String::new(),
                rel,
                package: pkg,
                library: None,
            }),
            Some(lib) => {
                let rel_str = rel.to_string_lossy().into_owned();
                libraries::tree::validate_path(&rel_str)
                    .map_err(|e| anyhow::anyhow!("cannot load {load_path:?}: {e}"))?;
                let dir = self
                    .session
                    .external(load_path)?
                    .dir(lib)
                    .map_err(|e| anyhow::anyhow!("cannot load {load_path:?}: {e}"))?;
                Ok(ResolvedBzl {
                    abs: dir.join(&rel),
                    rel: Path::new(&libraries::store::store_rel(&lib.tree)).join(&rel),
                    display: format!("@{}@{}//{rel_str}", lib.name, lib.version),
                    package: pkg,
                    library: Some(lib.name.clone()),
                })
            }
        }
    }
}

impl FileLoader for WorkspaceBzlLoader<'_> {
    fn load(&self, path: &str) -> starlark::Result<FrozenModule> {
        let resolved = self.resolve_bzl(path).map_err(starlark::Error::new_other)?;
        let ResolvedBzl {
            abs,
            rel,
            package: pkg,
            library,
            display,
        } = resolved;
        // Any library resolution depends on the lock: record it so a lock
        // change (upgrade, downgrade, revert) re-evaluates this package.
        if library.is_some() {
            self.recorded_deps
                .borrow_mut()
                .insert(PathBuf::from(libraries::LOCK_FILE));
        }

        if let Some(cached) = self.session.bzl_cache.borrow().get(&abs) {
            self.recorded_deps
                .borrow_mut()
                .extend(cached.deps.iter().cloned());
            return Ok(cached.module.clone());
        }

        {
            let stack = self.loading.borrow();
            if stack.contains(&abs) {
                return Err(starlark::Error::new_other(anyhow::anyhow!(
                    "cyclic `.bzl` load involving {path:?}"
                )));
            }
        }

        let source = std::fs::read_to_string(&abs).map_err(|e| {
            starlark::Error::new_other(if display.is_empty() {
                anyhow::anyhow!("loading {path:?} (`{}`): {e}", abs.display())
            } else {
                // Inside a library, `//` and `:` resolve within the library only.
                anyhow::anyhow!("loading {path:?} (`{display}`): {e}")
            })
        })?;

        self.loading.borrow_mut().push(abs.clone());
        let child_deps = RefCell::new(BTreeSet::new());
        let eval_result = (|| -> starlark::Result<FrozenModule> {
            let name = if display.is_empty() {
                abs.to_string_lossy().into_owned()
            } else {
                display
            };
            let ast = AstModule::parse(&name, source, &Dialect::Standard)?;
            let child_loader = WorkspaceBzlLoader {
                session: self.session,
                current_package: pkg,
                library: library.clone(),
                loading: self.loading,
                recorded_deps: &child_deps,
            };
            let globals = shared_globals();
            let frozen = Module::with_temp_heap(|module| -> starlark::Result<FrozenModule> {
                {
                    let mut eval = Evaluator::new(&module);
                    eval.set_loader(&child_loader);
                    // Deliberately no `Collector` in `eval.extra`: `.bzl` files define
                    // functions/constants, never top-level targets.
                    eval.eval_module(ast, globals)?;
                }
                module.freeze().map_err(starlark::Error::from)
            })?;
            self.session
                .bzl_evals
                .set(self.session.bzl_evals.get().saturating_add(1));
            Ok(frozen)
        })();
        self.loading.borrow_mut().pop();

        let frozen = eval_result?;
        let mut deps = child_deps.into_inner();
        deps.insert(rel);
        if library.is_some() {
            deps.insert(PathBuf::from(libraries::LOCK_FILE));
        }
        self.recorded_deps.borrow_mut().extend(deps.iter().cloned());
        self.session.bzl_cache.borrow_mut().insert(
            abs,
            CachedBzl {
                module: frozen.clone(),
                deps,
            },
        );
        Ok(frozen)
    }
}

/// Parse and evaluate one `BUILD` file, returning the raw target declarations.
/// When `workspace_root` is `Some`, `load("//pkg:file.bzl", ...)` and
/// `load(":file.bzl", ...)` resolve `.bzl` macro files inside the workspace.
pub(crate) fn evaluate(
    workspace_root: Option<&Path>,
    filename: &str,
    package: &str,
    source: &str,
) -> Result<Vec<RawTarget>, starlark::Error> {
    EvalSession::new(workspace_root)
        .evaluate(filename, package, source)
        .map(|out| out.targets)
}
