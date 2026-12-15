//! Starlark evaluation, isolated here so the rest of the crate never sees a Starlark
//! type. Rule primitives are registered as globals; each call records a [`RawTarget`]
//! — name, kind, raw attribute values, and source location — into a collector.
//!
//! Attribute values are converted to a schema-agnostic [`RawValue`] here (mirroring
//! the Starlark types written in the file). Schema application — required/unknown
//! checks and string→label coercion — happens later in `validate`, where the rule
//! registry is in hand.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};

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

/// A raw attribute value, mirroring the Starlark types a `BUILD` file can write.
#[derive(Debug, Clone)]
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
#[derive(Debug)]
pub(crate) struct RawTarget {
    pub kind: &'static str,
    pub name: String,
    pub attrs: BTreeMap<String, RawValue>,
    pub location: Option<String>,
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
        kind,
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
/// rejection.
struct WorkspaceBzlLoader {
    workspace_root: Option<PathBuf>,
    current_package: String,
    globals: Globals,
    cache: RefCell<HashMap<PathBuf, FrozenModule>>,
    loading: RefCell<Vec<PathBuf>>,
}

impl WorkspaceBzlLoader {
    fn resolve_bzl(&self, load_path: &str) -> anyhow::Result<(PathBuf, String)> {
        let Some(ws_root) = &self.workspace_root else {
            return Err(anyhow::anyhow!(
                "cannot load {load_path:?} without a workspace root on disk"
            ));
        };
        let (pkg, file) = if let Some(rest) = load_path.strip_prefix("//") {
            let Some((pkg, file)) = rest.split_once(':') else {
                return Err(anyhow::anyhow!(
                    "invalid load path {load_path:?}: expected `//pkg:file.bzl` or `:file.bzl`"
                ));
            };
            (pkg.to_owned(), file)
        } else if let Some(file) = load_path.strip_prefix(':') {
            (self.current_package.clone(), file)
        } else {
            return Err(anyhow::anyhow!(
                "invalid load path {load_path:?}: expected `//pkg:file.bzl` or `:file.bzl`"
            ));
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

        let abs = ws_root.join(&rel);
        Ok((abs, pkg))
    }
}

impl FileLoader for WorkspaceBzlLoader {
    fn load(&self, path: &str) -> starlark::Result<FrozenModule> {
        let (abs, pkg) = self.resolve_bzl(path).map_err(starlark::Error::new_other)?;

        if let Some(cached) = self.cache.borrow().get(&abs) {
            return Ok(cached.clone());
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
            starlark::Error::new_other(anyhow::anyhow!(
                "loading {path:?} (`{}`): {e}",
                abs.display()
            ))
        })?;

        self.loading.borrow_mut().push(abs.clone());
        let eval_result = (|| -> starlark::Result<FrozenModule> {
            let ast = AstModule::parse(&abs.to_string_lossy(), source, &Dialect::Standard)?;
            let child_loader = WorkspaceBzlLoader {
                workspace_root: self.workspace_root.clone(),
                current_package: pkg,
                globals: self.globals.clone(),
                cache: RefCell::new(self.cache.borrow().clone()),
                loading: RefCell::new(self.loading.borrow().clone()),
            };
            let frozen = Module::with_temp_heap(|module| -> starlark::Result<FrozenModule> {
                {
                    let mut eval = Evaluator::new(&module);
                    eval.set_loader(&child_loader);
                    // Deliberately no `Collector` in `eval.extra`: `.bzl` files define
                    // functions/constants, never top-level targets.
                    eval.eval_module(ast, &self.globals)?;
                }
                module.freeze().map_err(starlark::Error::from)
            })?;
            // Merge any newly cached transitive loads back up.
            for (k, v) in child_loader.cache.into_inner() {
                self.cache.borrow_mut().insert(k, v);
            }
            Ok(frozen)
        })();
        self.loading.borrow_mut().pop();

        let frozen = eval_result?;
        self.cache.borrow_mut().insert(abs, frozen.clone());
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
    let ast = AstModule::parse(filename, source.to_owned(), &Dialect::Standard)?;
    let globals = GlobalsBuilder::standard().with(build_globals).build();
    let loader = WorkspaceBzlLoader {
        workspace_root: workspace_root.map(Path::to_path_buf),
        current_package: package.to_owned(),
        globals: globals.clone(),
        cache: RefCell::new(HashMap::new()),
        loading: RefCell::new(Vec::new()),
    };
    let collector = Collector {
        targets: RefCell::new(Vec::new()),
        seen: RefCell::new(BTreeSet::new()),
    };
    Module::with_temp_heap(|module| {
        let mut eval = Evaluator::new(&module);
        eval.extra = Some(&collector);
        eval.set_loader(&loader);
        eval.eval_module(ast, &globals)?;
        starlark::Result::Ok(())
    })?;
    Ok(collector.targets.into_inner())
}
