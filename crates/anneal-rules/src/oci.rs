//! `oci_image`: daemonless, deterministic OCI image layout + Docker-loadable
//! tarball assembly rule.
//!
//! Collects `srcs`, upstream `deps` (list or dict path-remapped `File`,
//! `Executable`, and `Tree` providers), and an optional `base` OCI tarball into
//! a reproducible `.oci.tar` archive containing `oci-layout`, `index.json`,
//! `blobs/sha256/*`, and Docker `manifest.json`. Runs purely in-process over
//! CAS blobs — zero Docker daemon, zero external tools, byte-identical across
//! macOS and Linux.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anneal_action::{Action, ArtifactKind, OciImageSpec};

use crate::attrs::AttrValue;
use crate::context::RuleContext;
use crate::providers::{
    resolve_routed_deps, route_data_inputs, Artifact, ArtifactSource, FileSet, ProviderSet,
};
use crate::rule::{Analysis, Rule, RuleError};
use crate::schema::{AttrSchema, AttrType};

const OCI_IMAGE_SCHEMA: &[AttrSchema] = &[
    AttrSchema::optional("srcs", AttrType::StringList),
    AttrSchema::optional("deps", AttrType::LabelOrMap),
    AttrSchema::optional("base", AttrType::Label),
    AttrSchema::optional("entrypoint", AttrType::StringList),
    AttrSchema::optional("cmd", AttrType::StringList),
    AttrSchema::optional("env", AttrType::Dict),
    AttrSchema::optional("workdir", AttrType::String),
    AttrSchema::optional("user", AttrType::String),
    AttrSchema::optional("labels", AttrType::Dict),
    AttrSchema::optional("exposed_ports", AttrType::StringList),
    AttrSchema::optional("os", AttrType::String),
    AttrSchema::optional("arch", AttrType::String),
    AttrSchema::optional("tag", AttrType::String),
    AttrSchema::optional("out", AttrType::String),
];

fn extract_string_dict(
    ctx: &RuleContext,
    attr: &str,
) -> Result<BTreeMap<String, String>, RuleError> {
    let Some(dict) = ctx.attrs().dict_opt(attr)? else {
        return Ok(BTreeMap::new());
    };
    let mut out = BTreeMap::new();
    for (k, v) in dict {
        match v {
            AttrValue::String(s) => {
                out.insert(k.clone(), s.clone());
            }
            _ => {
                return Err(RuleError::Message(format!(
                    "oci_image: `{attr}[{k:?}]` must be a string"
                )));
            }
        }
    }
    Ok(out)
}

/// `oci_image(name, srcs?, deps?, base?, entrypoint?, cmd?, env?, workdir?, user?, labels?, exposed_ports?, os?, arch?, tag?, out?)`
pub struct OciImage;

impl Rule for OciImage {
    fn kind(&self) -> &'static str {
        "oci_image"
    }

    fn schema(&self) -> &'static [AttrSchema] {
        OCI_IMAGE_SCHEMA
    }

    fn analyze(&self, ctx: &RuleContext) -> Result<Analysis, RuleError> {
        let direct_srcs = ctx.attrs().string_list_opt("srcs")?;
        let entrypoint: Vec<String> = ctx.attrs().string_list_opt("entrypoint")?.to_vec();
        let cmd: Vec<String> = ctx.attrs().string_list_opt("cmd")?.to_vec();
        let env = extract_string_dict(ctx, "env")?;
        let workdir = ctx.attrs().string_opt("workdir")?.map(str::to_owned);
        let user = ctx.attrs().string_opt("user")?.map(str::to_owned);
        let labels = extract_string_dict(ctx, "labels")?;
        let mut exposed_ports: Vec<String> = ctx.attrs().string_list_opt("exposed_ports")?.to_vec();
        exposed_ports.sort();
        exposed_ports.dedup();
        let os = ctx.attrs().string_opt("os")?.unwrap_or("linux").to_owned();
        let arch = ctx
            .attrs()
            .string_opt("arch")?
            .unwrap_or("amd64")
            .to_owned();
        let tag = ctx.attrs().string_opt("tag")?.map(str::to_owned);
        let out = ctx
            .attrs()
            .string_opt("out")?
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{}.oci.tar", ctx.label().target()));

        let mut inputs: Vec<Artifact> = Vec::new();
        for src in direct_srcs {
            inputs.push(ctx.source_artifact(Path::new(src))?);
        }
        inputs.extend(resolve_routed_deps(ctx, "deps", "oci_image")?);
        let inputs = crate::pkg::canonicalize_archive_inputs("oci_image", inputs)?;

        let base_label = match ctx.attrs().get("base") {
            Some(AttrValue::Label(l)) => Some(l),
            Some(_) => {
                return Err(RuleError::Message(
                    "oci_image: `base` must be a target label".to_owned(),
                ));
            }
            None => None,
        };
        let base_artifact = match base_label {
            Some(label) => {
                let dep = ctx
                    .deps()
                    .iter()
                    .find(|d| d.label == *label)
                    .ok_or_else(|| {
                        RuleError::Message(format!(
                            "oci_image: base target `{label}` was not resolved"
                        ))
                    })?;
                let files = dep.providers.files.as_ref().ok_or_else(|| {
                    RuleError::Message(format!(
                        "oci_image: base target `{label}` does not provide any file"
                    ))
                })?;
                if files.files.len() != 1 || files.files[0].kind != ArtifactKind::File {
                    return Err(RuleError::Message(format!(
                        "oci_image: base target `{label}` must provide exactly one OCI tarball file"
                    )));
                }
                Some(files.files[0].clone())
            }
            None => None,
        };

        if inputs.is_empty() && base_artifact.is_none() {
            return Err(RuleError::Message(
                "oci_image: must declare at least one input via `srcs`, `deps`, or `base`"
                    .to_owned(),
            ));
        }

        let action_id = format!("oci_image {}", ctx.label());
        let mut builder = Action::builder(action_id.clone(), Vec::<String>::new());
        builder = route_data_inputs(builder, &inputs);

        let base_input = if let Some(base) = base_artifact {
            let base_key = "__anneal_oci_base__".to_owned();
            let base_path = PathBuf::from(".anneal-oci-base/base.oci.tar");
            if inputs
                .iter()
                .any(|a| a.path == base_path || a.path.to_string_lossy() == base_key)
            {
                return Err(RuleError::Message(
                    "oci_image: layer input collides with reserved base image staging path"
                        .to_owned(),
                ));
            }
            builder = match base.source {
                ArtifactSource::Source(d) => builder.source_input(base_key.clone(), base_path, d),
                ArtifactSource::Output { action, name } => {
                    builder.dependency_input(base_key.clone(), base_path, action, name)
                }
            };
            Some(base_key)
        } else {
            None
        };

        let spec = OciImageSpec {
            os,
            arch,
            tag,
            base_input,
            entrypoint,
            cmd,
            env,
            workdir,
            user,
            labels,
            exposed_ports,
        };

        let action = builder
            .output(out.clone(), PathBuf::from(&out))
            .oci_image(spec)
            .configured(ctx.config().clone(), Vec::new())
            .try_build()?;

        Ok(Analysis {
            actions: vec![action],
            providers: ProviderSet {
                files: Some(FileSet {
                    files: vec![Artifact {
                        path: PathBuf::from(&out),
                        source: ArtifactSource::Output {
                            action: action_id,
                            name: out,
                        },
                        kind: ArtifactKind::File,
                    }],
                }),
                ..Default::default()
            },
        })
    }
}
