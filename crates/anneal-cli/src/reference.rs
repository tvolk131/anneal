//! Offline BUILD reference. The loader's schema is authoritative.
use crate::rule_notes::notes;
use anneal_rules::{builtin_rules, AttrSchema, AttrType};
use serde_json::json;

fn type_name(ty: AttrType) -> &'static str {
    use AttrType::*;
    match ty {
        String => "string",
        StringList => "list[string]",
        Label => "label",
        LabelList => "list[label]",
        Int => "int",
        Bool => "bool",
        Dict => "dict",
        LabelKeyedStringDict => "dict[label, string]",
        LabelOrMap => "list[label] or dict[label, string]",
    }
}

pub fn show(kind: Option<&str>, examples: bool, json: bool) -> Result<i32, String> {
    let registry = builtin_rules();
    let mut rules = Vec::new();
    if let Some(k) = kind {
        if registry.get(k).is_none() {
            return Err(format!(
                "unknown rule {k:?}. Run anneal rules to list built-ins"
            ));
        }
    }
    for name in registry
        .kinds()
        .filter(|&k| kind.is_none_or(|wanted| k == wanted))
    {
        let rule = registry.get(name).unwrap();
        let info = notes(name).ok_or_else(|| format!("missing notes for {name}"))?;
        let mut row = json!({"kind":name,"summary":info.summary});
        if !json {
            println!("{name:<18} {}", info.summary);
        }
        if kind.is_some() {
            row["toolchains"] = json!(info.toolchains);
            row["outputs"] = json!(info.outputs);
            if !json {
                println!(
                    "Tools    {}\nOutputs  {}\n\nAttributes",
                    info.toolchains, info.outputs
                );
            }
            let mut attrs = Vec::new();
            for attr in std::iter::once(&AttrSchema::required("name", AttrType::String))
                .chain(rule.schema())
            {
                let desc = if attr.name == "name" {
                    "Unique target name in this package."
                } else {
                    info.attrs
                        .iter()
                        .find(|a| a.0 == attr.name)
                        .map_or("", |a| a.1)
                };
                let ty = type_name(attr.ty);
                attrs.push(
                    json!({"name":attr.name,"type":ty,"required":attr.required,"description":desc}),
                );
                if !json {
                    println!(
                        "  {}  ({ty}, {})\n    {desc}",
                        attr.name,
                        if attr.required {
                            "required"
                        } else {
                            "optional"
                        }
                    );
                }
            }
            row["attributes"] = json!(attrs);
        }
        if examples || kind.is_some() {
            row["example"] = json!(info.example);
        }
        if examples && !json {
            println!("\n{}\n", info.example.trim());
        }
        rules.push(row);
    }
    if json {
        println!("{}", json!({"version":1,"ok":true,"rules":rules}));
    } else if !examples {
        println!(
            "\nRun anneal rules {} --examples for BUILD syntax.",
            kind.unwrap_or("RULE")
        );
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn examples_load_and_notes_cover_the_live_schema() {
        let registry = builtin_rules();
        let tmp = tempfile::tempdir().unwrap();
        for kind in registry.kinds() {
            let doc = notes(kind).unwrap_or_else(|| panic!("missing notes for {kind}"));
            let mut expected: Vec<_> = registry
                .get(kind)
                .unwrap()
                .schema()
                .iter()
                .map(|a| a.name)
                .collect();
            let mut actual: Vec<_> = doc
                .attrs
                .iter()
                .map(|a| {
                    assert!(!a.1.is_empty());
                    a.0
                })
                .collect();
            expected.sort();
            actual.sort();
            assert_eq!(expected, actual, "{kind}");
            std::fs::write(tmp.path().join("BUILD"), doc.example).unwrap();
            let graph = anneal_loader::load_package(tmp.path(), "", &registry)
                .unwrap_or_else(|e| panic!("{kind}: {e}"));
            assert!(graph.targets().any(|t| t.kind == kind));
        }
    }
}
