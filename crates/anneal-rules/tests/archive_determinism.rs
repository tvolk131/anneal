//! Cross-input and metamorphic determinism tests for `tar_pkg` and `oci_image`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anneal_action::{action_digest, ArtifactKind};
use anneal_core::{AxisValues, Configuration, Digest, Label, Platform};
use anneal_exec::{Executor, LocalExecutor};
use anneal_rules::{
    Artifact, ArtifactSource, AttrValue, Attrs, FileSet, GenRule, OciImage, ProviderSet,
    ResolvedDep, Rule, TarPkg, TestContext,
};

fn host_config() -> Configuration {
    Configuration::new(Platform::new("host", "host"), AxisValues::default())
}

struct Fixture {
    _tmp: tempfile::TempDir,
    package_dir: PathBuf,
    exec: LocalExecutor,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let package_dir = tmp.path().join("pkg");
        std::fs::create_dir_all(&package_dir).unwrap();
        let exec = LocalExecutor::new(tmp.path().join(".anneal")).unwrap();
        Fixture {
            _tmp: tmp,
            package_dir,
            exec,
        }
    }

    fn write_source(&self, name: &str, contents: &[u8]) -> PathBuf {
        let path = self.package_dir.join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, contents).unwrap();
        path
    }
}

/// Inspect tar header fields (path, typeflag, mode, uid, gid, mtime) from a raw
/// uncompressed tar stream.
#[derive(Debug, PartialEq, Eq)]
struct TarHeaderInfo {
    name: String,
    typeflag: u8,
    mode: u32,
    uid: u64,
    gid: u64,
    mtime: u64,
}

fn parse_octal(field: &[u8]) -> u64 {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    let s = std::str::from_utf8(&field[..end]).unwrap_or("").trim();
    if s.is_empty() {
        0
    } else {
        u64::from_str_radix(s, 8).unwrap_or(0)
    }
}

fn inspect_tar_headers(tar: &[u8]) -> Vec<TarHeaderInfo> {
    let mut entries = Vec::new();
    let mut offset = 0usize;
    let mut pax_path: Option<String> = None;
    let mut gnu_long_name: Option<String> = None;

    while offset + 512 <= tar.len() {
        let hdr = &tar[offset..offset + 512];
        offset += 512;
        if hdr.iter().all(|&b| b == 0) {
            break;
        }
        let typeflag = hdr[156];
        let size = parse_octal(&hdr[124..136]) as usize;
        let padded = (size + 511) & !511;
        let data = &tar[offset..offset + size];
        offset = (offset + padded).min(tar.len());

        match typeflag {
            b'x' => {
                if let Ok(text) = std::str::from_utf8(data) {
                    for line in text.lines() {
                        if let Some((_, rest)) = line.split_once(' ') {
                            if let Some(val) = rest.strip_prefix("path=") {
                                pax_path = Some(val.to_owned());
                            }
                        }
                    }
                }
            }
            b'L' => {
                gnu_long_name = Some(
                    String::from_utf8_lossy(data)
                        .trim_end_matches('\0')
                        .to_owned(),
                );
            }
            _ => {
                let raw_name = pax_path
                    .take()
                    .or_else(|| gnu_long_name.take())
                    .unwrap_or_else(|| {
                        let name_end = hdr[..100].iter().position(|&b| b == 0).unwrap_or(100);
                        let name = String::from_utf8_lossy(&hdr[..name_end]).into_owned();
                        let pref_end = hdr[345..500].iter().position(|&b| b == 0).unwrap_or(155);
                        let prefix =
                            String::from_utf8_lossy(&hdr[345..345 + pref_end]).into_owned();
                        if prefix.is_empty() {
                            name
                        } else {
                            format!("{prefix}/{name}")
                        }
                    });
                entries.push(TarHeaderInfo {
                    name: raw_name,
                    typeflag,
                    mode: (parse_octal(&hdr[100..108]) as u32) & 0o7777,
                    uid: parse_octal(&hdr[108..116]),
                    gid: parse_octal(&hdr[116..124]),
                    mtime: parse_octal(&hdr[136..148]),
                });
            }
        }
    }
    entries
}

fn str_dict(pairs: &[(&str, &str)]) -> AttrValue {
    let mut map = BTreeMap::new();
    for &(k, v) in pairs {
        map.insert(k.to_owned(), AttrValue::String(v.to_owned()));
    }
    AttrValue::Dict(map)
}

#[test]
fn tar_pkg_is_invariant_to_input_order_duplicates_and_prefix_slashes() {
    let fx1 = Fixture::new();
    let fx2 = Fixture::new();
    for fx in [&fx1, &fx2] {
        fx.write_source("b.txt", b"beta\n");
        fx.write_source("sub/a.txt", b"alpha\n");
    }

    let config = host_config();
    let label = Label::parse("//pkg:bundle").unwrap();

    let attrs1 = Attrs::builder()
        .strings("srcs", ["b.txt", "sub/a.txt", "b.txt"])
        .string("prefix", "/release/v1/")
        .string("compression", "none")
        .build();
    let attrs2 = Attrs::builder()
        .strings("srcs", ["sub/a.txt", "b.txt"])
        .string("prefix", "release/v1")
        .string("compression", "none")
        .build();

    let tc1 = TestContext::new();
    let ctx1 = tc1.context(
        label.clone(),
        &attrs1,
        &config,
        &fx1.package_dir,
        fx1.exec.cas(),
        &[],
    );
    let a1 = TarPkg.analyze(&ctx1).unwrap();

    let tc2 = TestContext::new();
    let ctx2 = tc2.context(
        label,
        &attrs2,
        &config,
        &fx2.package_dir,
        fx2.exec.cas(),
        &[],
    );
    let a2 = TarPkg.analyze(&ctx2).unwrap();

    assert_eq!(
        action_digest(&a1.actions[0]),
        action_digest(&a2.actions[0]),
        "reordered/duplicate srcs and prefix slashes must produce identical action digest"
    );

    let r1 = fx1.exec.execute(&a1.actions[0]).unwrap();
    let r2 = fx2.exec.execute(&a2.actions[0]).unwrap();
    assert!(r1.success() && r2.success());
    let d1 = r1.outputs["bundle.tar"];
    let d2 = r2.outputs["bundle.tar"];
    assert_eq!(d1, d2, "tar_pkg outputs must be byte-identical");

    let tar_bytes = fx1.exec.cas().get(&d1).unwrap().unwrap();
    let headers = inspect_tar_headers(&tar_bytes);
    assert!(!headers.is_empty());
    for h in &headers {
        assert_eq!(h.uid, 0, "uid must be 0 for {}", h.name);
        assert_eq!(h.gid, 0, "gid must be 0 for {}", h.name);
        assert_eq!(h.mtime, 0, "mtime must be epoch 0 for {}", h.name);
        if h.typeflag == b'5' {
            assert_eq!(h.mode, 0o755, "dir mode must be 0755 for {}", h.name);
        } else if h.typeflag == b'0' || h.typeflag == 0 {
            assert_eq!(
                h.mode, 0o644,
                "regular file mode must be 0644 for {}",
                h.name
            );
        }
    }
}

#[test]
fn tar_pkg_normalizes_host_permissions_mtimes_and_tree_modes_for_tar_and_gzip() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    let fx1 = Fixture::new();
    let fx2 = Fixture::new();

    // Variant 1: restrictive host permissions (0600) on source files.
    let p1 = fx1.write_source("README.txt", b"hello release\n");
    #[cfg(unix)]
    std::fs::set_permissions(&p1, std::fs::Permissions::from_mode(0o600)).unwrap();

    // Variant 2: permissive host permissions (0664) on identical source file.
    let p2 = fx2.write_source("README.txt", b"hello release\n");
    #[cfg(unix)]
    std::fs::set_permissions(&p2, std::fs::Permissions::from_mode(0o664)).unwrap();

    let config = host_config();
    let tree_label = Label::parse("//pkg:tree").unwrap();
    let pkg_label = Label::parse("//pkg:release").unwrap();

    // Variant 1 tree: restrictive modes (0700 dir, 0600 file, 0700 exec) + symlink.
    // Variant 2 tree: group-writable modes (0775 dir, 0664 file, 0775 exec) + symlink,
    // created in reverse file creation order.
    let run_variant = |fx: &Fixture, tree_cmd: &str, compression: &str| -> Digest {
        let gen_attrs = Attrs::builder()
            .strings("out_dirs", ["dist"])
            .string("cmd", tree_cmd)
            .value("deterministic", AttrValue::Bool(true))
            .build();
        let tc_gen = TestContext::new();
        let ctx_gen = tc_gen.context(
            tree_label.clone(),
            &gen_attrs,
            &config,
            &fx.package_dir,
            fx.exec.cas(),
            &[],
        );
        let gen_analysis = GenRule.analyze(&ctx_gen).unwrap();
        let gen_res = fx.exec.execute(&gen_analysis.actions[0]).unwrap();
        assert!(gen_res.success(), "genrule failed: {gen_res:?}");
        let tree_digest = gen_res.outputs["dist"];

        let dep = ResolvedDep {
            label: tree_label.clone(),
            providers: ProviderSet {
                files: Some(FileSet {
                    files: vec![Artifact {
                        path: PathBuf::from("dist"),
                        source: ArtifactSource::Source(tree_digest),
                        kind: ArtifactKind::Tree,
                    }],
                }),
                ..Default::default()
            },
        };
        let pkg_attrs = Attrs::builder()
            .strings("srcs", ["README.txt"])
            .value("deps", AttrValue::LabelList(vec![tree_label.clone()]))
            .string("prefix", "app-1.0")
            .string("compression", compression)
            .build();
        let tc_pkg = TestContext::new();
        let deps = [dep];
        let ctx_pkg = tc_pkg.context(
            pkg_label.clone(),
            &pkg_attrs,
            &config,
            &fx.package_dir,
            fx.exec.cas(),
            &deps,
        );
        let pkg_analysis = TarPkg.analyze(&ctx_pkg).unwrap();
        let pkg_res = fx.exec.execute(&pkg_analysis.actions[0]).unwrap();
        assert!(pkg_res.success(), "tar_pkg failed: {pkg_res:?}");
        let out_name = if compression == "gzip" {
            "release.tar.gz"
        } else {
            "release.tar"
        };
        pkg_res.outputs[out_name]
    };

    let cmd1 = "\
        umask 0077; \
        mkdir -p dist/bin dist/share; \
        printf 'data\\n' > dist/share/info.txt; chmod 0600 dist/share/info.txt; \
        printf '#!/bin/sh\\nexit 0\\n' > dist/bin/run; chmod 0700 dist/bin/run; \
        ln -s share/info.txt dist/latest.txt; \
        chmod 0700 dist/bin dist/share";
    let cmd2 = "\
        umask 0002; \
        mkdir -p dist/share dist/bin; \
        ln -s share/info.txt dist/latest.txt; \
        printf '#!/bin/sh\\nexit 0\\n' > dist/bin/run; chmod 0775 dist/bin/run; \
        printf 'data\\n' > dist/share/info.txt; chmod 0664 dist/share/info.txt; \
        chmod 0775 dist/bin dist/share";

    let tar1 = run_variant(&fx1, cmd1, "none");
    let tar2 = run_variant(&fx2, cmd2, "none");
    assert_eq!(
        tar1, tar2,
        "uncompressed tar_pkg must normalize host umask, file/dir modes, creation order, and mtimes"
    );

    let tar_bytes = fx1.exec.cas().get(&tar1).unwrap().unwrap();
    let headers = inspect_tar_headers(&tar_bytes);
    let by_name: BTreeMap<String, &TarHeaderInfo> = headers
        .iter()
        .map(|h| (h.name.trim_end_matches('/').to_owned(), h))
        .collect();
    assert_eq!(by_name["app-1.0/README.txt"].mode, 0o644);
    assert_eq!(by_name["app-1.0/dist/share/info.txt"].mode, 0o644);
    assert_eq!(by_name["app-1.0/dist/bin/run"].mode, 0o755);
    assert_eq!(by_name["app-1.0/dist/bin"].mode, 0o755);
    assert_eq!(by_name["app-1.0/dist/latest.txt"].typeflag, b'2');
    for h in &headers {
        assert_eq!(h.uid, 0);
        assert_eq!(h.gid, 0);
        assert_eq!(h.mtime, 0);
    }

    // Also verify gzipped archives are byte-identical and carry zeroed gzip mtime/no FNAME.
    let gz1 = run_variant(&fx1, cmd1, "gzip");
    let gz2 = run_variant(&fx2, cmd2, "gzip");
    assert_eq!(
        gz1, gz2,
        "gzipped tar_pkg must be byte-identical across variants"
    );
    let gz_bytes = fx1.exec.cas().get(&gz1).unwrap().unwrap();
    assert!(gz_bytes.len() > 10);
    assert_eq!(&gz_bytes[0..2], &[0x1f, 0x8b], "valid gzip magic");
    assert_eq!(
        gz_bytes[3] & 0x08,
        0,
        "gzip FNAME flag must be cleared (`gzip -n`)"
    );
    assert_eq!(
        &gz_bytes[4..8],
        &[0, 0, 0, 0],
        "gzip mtime header must be 0 (`gzip -n`)"
    );
}

#[test]
fn tar_pkg_bsdtar_path_is_deterministic_across_umasks_and_mtimes() {
    // Only exercise when system `/usr/bin/tar` is bsdtar/libarchive (e.g. macOS).
    let version = std::process::Command::new("/usr/bin/tar")
        .arg("--version")
        .output();
    let Ok(out) = version else {
        return;
    };
    let ver_str = String::from_utf8_lossy(&out.stdout).to_lowercase();
    if !ver_str.contains("bsdtar") && !ver_str.contains("libarchive") {
        return;
    }

    let fx = Fixture::new();
    fx.write_source("b.txt", b"beta\n");
    fx.write_source("sub/a.txt", b"alpha\n");

    let config = host_config();
    let label = Label::parse("//pkg:bsd_test").unwrap();
    let attrs = Attrs::builder()
        .strings("srcs", ["b.txt", "sub/a.txt"])
        .string("prefix", "rel")
        .string("compression", "gzip")
        .build();
    let tc = TestContext::new();
    let ctx = tc.context(label, &attrs, &config, &fx.package_dir, fx.exec.cas(), &[]);
    let analysis = TarPkg.analyze(&ctx).unwrap();
    let script = &analysis.actions[0].command()[2];

    // Run the generated tar_pkg script directly in two isolated workdirs with
    // `/usr/bin:/bin` (forcing bsdtar), different umasks, different source
    // permissions, and a real timestamp difference.
    let run_bsd = |umask_val: &str, mode: u32, touch_stamp: &str| -> Vec<u8> {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        let p_a = dir.path().join("sub/a.txt");
        let p_b = dir.path().join("b.txt");
        std::fs::write(&p_a, b"alpha\n").unwrap();
        std::fs::write(&p_b, b"beta\n").unwrap();
        #[cfg(unix)]
        {
            std::fs::set_permissions(&p_a, std::fs::Permissions::from_mode(mode)).unwrap();
            std::fs::set_permissions(&p_b, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        assert!(std::process::Command::new("/usr/bin/touch")
            .args(["-t", touch_stamp])
            .arg(&p_a)
            .arg(&p_b)
            .status()
            .unwrap()
            .success());

        let status = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("umask {umask_val}\n{script}"))
            .current_dir(dir.path())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("TZ", "America/New_York")
            .status()
            .unwrap();
        assert!(status.success(), "bsdtar tar_pkg script failed");
        std::fs::read(dir.path().join("bsd_test.tar.gz")).unwrap()
    };

    let bytes1 = run_bsd("0077", 0o600, "201001010101");
    let bytes2 = run_bsd("0002", 0o664, "202405050505");
    assert_eq!(
        bytes1, bytes2,
        "bsdtar path of tar_pkg must produce byte-identical .tar.gz across umask/mode/mtime/TZ variance"
    );
    assert_eq!(&bytes1[4..8], &[0, 0, 0, 0], "gzip mtime header must be 0");
}

#[test]
fn tar_pkg_and_oci_image_reject_conflicting_paths_and_file_dir_collisions() {
    let fx = Fixture::new();
    fx.write_source("cfg.json", b"{\"from\":\"src\"}\n");
    fx.write_source("app", b"binary-file");
    fx.write_source("app_dir/child.txt", b"child");

    let config = host_config();
    let dep_label = Label::parse("//pkg:other").unwrap();
    let other_digest = fx.exec.cas().put(b"{\"from\":\"dep\"}\n").unwrap();
    let dep_conflict = ResolvedDep {
        label: dep_label.clone(),
        providers: ProviderSet {
            files: Some(FileSet {
                files: vec![Artifact {
                    path: PathBuf::from("cfg.json"),
                    source: ArtifactSource::Source(other_digest),
                    kind: ArtifactKind::File,
                }],
            }),
            ..Default::default()
        },
    };

    // 1. Same-path conflict with different content -> rejected for both tar_pkg and oci_image.
    let attrs_conflict = Attrs::builder()
        .strings("srcs", ["cfg.json"])
        .value("deps", AttrValue::LabelList(vec![dep_label.clone()]))
        .build();
    for (rule_name, res) in [
        ("tar_pkg", {
            let tc = TestContext::new();
            let ctx = tc.context(
                Label::parse("//pkg:t1").unwrap(),
                &attrs_conflict,
                &config,
                &fx.package_dir,
                fx.exec.cas(),
                std::slice::from_ref(&dep_conflict),
            );
            TarPkg.analyze(&ctx)
        }),
        ("oci_image", {
            let tc = TestContext::new();
            let ctx = tc.context(
                Label::parse("//pkg:i1").unwrap(),
                &attrs_conflict,
                &config,
                &fx.package_dir,
                fx.exec.cas(),
                std::slice::from_ref(&dep_conflict),
            );
            OciImage.analyze(&ctx)
        }),
    ] {
        let err = res.expect_err(&format!(
            "{rule_name} must reject conflicting destination path"
        ));
        assert!(
            err.to_string().contains("conflicting inputs"),
            "unexpected error for {rule_name}: {err}"
        );
    }

    // 2. File-as-directory collision (`app` file + `app/child.txt`) -> rejected for both.
    let child_digest = fx.exec.cas().put(b"child").unwrap();
    let dep_nested = ResolvedDep {
        label: dep_label.clone(),
        providers: ProviderSet {
            files: Some(FileSet {
                files: vec![Artifact {
                    path: PathBuf::from("app/child.txt"),
                    source: ArtifactSource::Source(child_digest),
                    kind: ArtifactKind::File,
                }],
            }),
            ..Default::default()
        },
    };
    let attrs_nested = Attrs::builder()
        .strings("srcs", ["app"])
        .value("deps", AttrValue::LabelList(vec![dep_label]))
        .build();
    for (rule_name, res) in [
        ("tar_pkg", {
            let tc = TestContext::new();
            let ctx = tc.context(
                Label::parse("//pkg:t2").unwrap(),
                &attrs_nested,
                &config,
                &fx.package_dir,
                fx.exec.cas(),
                std::slice::from_ref(&dep_nested),
            );
            TarPkg.analyze(&ctx)
        }),
        ("oci_image", {
            let tc = TestContext::new();
            let ctx = tc.context(
                Label::parse("//pkg:i2").unwrap(),
                &attrs_nested,
                &config,
                &fx.package_dir,
                fx.exec.cas(),
                std::slice::from_ref(&dep_nested),
            );
            OciImage.analyze(&ctx)
        }),
    ] {
        let err = res.expect_err(&format!("{rule_name} must reject file/directory collision"));
        assert!(
            err.to_string().contains("conflicts with nested path"),
            "unexpected error for {rule_name}: {err}"
        );
    }
}

#[test]
fn oci_image_is_metamorphic_invariant_across_input_ports_env_labels_order_and_base_layering() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    let fx1 = Fixture::new();
    let fx2 = Fixture::new();

    // Write identical bytes with different host permissions across two workspaces.
    let f1a = fx1.write_source("etc/a.conf", b"a=1\n");
    let f1b = fx1.write_source("etc/b.conf", b"b=2\n");
    let f2a = fx2.write_source("etc/a.conf", b"a=1\n");
    let f2b = fx2.write_source("etc/b.conf", b"b=2\n");
    #[cfg(unix)]
    {
        std::fs::set_permissions(&f1a, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::set_permissions(&f1b, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::set_permissions(&f2a, std::fs::Permissions::from_mode(0o664)).unwrap();
        std::fs::set_permissions(&f2b, std::fs::Permissions::from_mode(0o664)).unwrap();
    }

    let config = host_config();
    let base_label = Label::parse("//pkg:base").unwrap();
    let app_label = Label::parse("//pkg:app").unwrap();

    // Build identical base image in both fixtures.
    let build_base = |fx: &Fixture, srcs: &[&str]| -> Digest {
        let attrs = Attrs::builder()
            .strings("srcs", srcs.iter().copied())
            .string("tag", "base:v1")
            .value("env", str_dict(&[("BASE_Z", "1"), ("BASE_A", "2")]))
            .build();
        let tc = TestContext::new();
        let ctx = tc.context(
            base_label.clone(),
            &attrs,
            &config,
            &fx.package_dir,
            fx.exec.cas(),
            &[],
        );
        let analysis = OciImage.analyze(&ctx).unwrap();
        let res = fx.exec.execute(&analysis.actions[0]).unwrap();
        assert!(res.success(), "base oci_image failed: {res:?}");
        res.outputs["base.oci.tar"]
    };

    let base1 = build_base(&fx1, &["etc/b.conf", "etc/a.conf"]);
    let base2 = build_base(&fx2, &["etc/a.conf", "etc/b.conf", "etc/a.conf"]);
    assert_eq!(
        base1, base2,
        "base OCI image must be byte-identical regardless of src order/dups"
    );

    // Build app image on top of base with permuted deps, exposed_ports (+dup), env, and labels.
    let dep_bin_label = Label::parse("//pkg:bin").unwrap();
    let dep_cfg_label = Label::parse("//pkg:cfg").unwrap();

    let build_app = |fx: &Fixture,
                     base_digest: Digest,
                     dep_routes: Vec<(Label, String)>,
                     ports: &[&str],
                     env_pairs: &[(&str, &str)],
                     label_pairs: &[(&str, &str)]|
     -> (Digest, Digest) {
        let bin_blob = fx.exec.cas().put(b"#!/bin/sh\necho ok\n").unwrap();
        let cfg_blob = fx.exec.cas().put(b"mode=prod\n").unwrap();

        let deps = vec![
            ResolvedDep {
                label: base_label.clone(),
                providers: ProviderSet {
                    files: Some(FileSet {
                        files: vec![Artifact {
                            path: PathBuf::from("base.oci.tar"),
                            source: ArtifactSource::Source(base_digest),
                            kind: ArtifactKind::File,
                        }],
                    }),
                    ..Default::default()
                },
            },
            ResolvedDep {
                label: dep_bin_label.clone(),
                providers: ProviderSet {
                    files: Some(FileSet {
                        files: vec![Artifact {
                            path: PathBuf::from("app"),
                            source: ArtifactSource::Source(bin_blob),
                            kind: ArtifactKind::Executable,
                        }],
                    }),
                    ..Default::default()
                },
            },
            ResolvedDep {
                label: dep_cfg_label.clone(),
                providers: ProviderSet {
                    files: Some(FileSet {
                        files: vec![Artifact {
                            path: PathBuf::from("prod.cfg"),
                            source: ArtifactSource::Source(cfg_blob),
                            kind: ArtifactKind::File,
                        }],
                    }),
                    ..Default::default()
                },
            },
        ];

        let attrs = Attrs::builder()
            .value("base", AttrValue::Label(base_label.clone()))
            .value("deps", AttrValue::LabelKeyedStringDict(dep_routes))
            .strings("entrypoint", ["/usr/local/bin/app"])
            .strings("exposed_ports", ports.iter().copied())
            .value("env", str_dict(env_pairs))
            .value("labels", str_dict(label_pairs))
            .string("tag", "app:v1")
            .build();

        let tc = TestContext::new();
        let ctx = tc.context(
            app_label.clone(),
            &attrs,
            &config,
            &fx.package_dir,
            fx.exec.cas(),
            &deps,
        );
        let analysis = OciImage.analyze(&ctx).unwrap();
        let action_key = action_digest(&analysis.actions[0]);
        let res = fx.exec.execute(&analysis.actions[0]).unwrap();
        assert!(res.success(), "app oci_image failed: {res:?}");
        (action_key, res.outputs["app.oci.tar"])
    };

    let (key1, img1) = build_app(
        &fx1,
        base1,
        vec![
            (dep_cfg_label.clone(), "etc/app/prod.cfg".to_owned()),
            (dep_bin_label.clone(), "usr/local/bin/app".to_owned()),
        ],
        &["9090/tcp", "8080/tcp", "8080/tcp"],
        &[("PORT", "8080"), ("APP_ENV", "prod")],
        &[("org.z", "2"), ("org.a", "1")],
    );
    let (key2, img2) = build_app(
        &fx2,
        base2,
        vec![
            (dep_bin_label.clone(), "usr/local/bin/app".to_owned()),
            (dep_cfg_label.clone(), "etc/app/prod.cfg".to_owned()),
        ],
        &["8080/tcp", "9090/tcp"],
        &[("APP_ENV", "prod"), ("PORT", "8080")],
        &[("org.a", "1"), ("org.z", "2")],
    );

    assert_eq!(
        key1, key2,
        "oci_image action digest must be invariant to deps, exposed_ports (with duplicates), env, and labels order"
    );
    assert_eq!(
        img1, img2,
        "oci_image output tarball must be byte-identical across metamorphic permutations"
    );
}

#[test]
fn oci_image_rejects_input_colliding_with_reserved_base_path() {
    let fx = Fixture::new();
    let base_label = Label::parse("//pkg:base").unwrap();
    let app_label = Label::parse("//pkg:app").unwrap();
    let base_blob = fx.exec.cas().put(b"fake-base").unwrap();
    let clash_label = Label::parse("//pkg:clash").unwrap();
    let clash_blob = fx.exec.cas().put(b"clash").unwrap();

    let deps = vec![
        ResolvedDep {
            label: base_label.clone(),
            providers: ProviderSet {
                files: Some(FileSet {
                    files: vec![Artifact {
                        path: PathBuf::from("base.oci.tar"),
                        source: ArtifactSource::Source(base_blob),
                        kind: ArtifactKind::File,
                    }],
                }),
                ..Default::default()
            },
        },
        ResolvedDep {
            label: clash_label.clone(),
            providers: ProviderSet {
                files: Some(FileSet {
                    files: vec![Artifact {
                        path: PathBuf::from(".anneal-oci-base/base.oci.tar"),
                        source: ArtifactSource::Source(clash_blob),
                        kind: ArtifactKind::File,
                    }],
                }),
                ..Default::default()
            },
        },
    ];

    let attrs = Attrs::builder()
        .value("base", AttrValue::Label(base_label))
        .value("deps", AttrValue::LabelList(vec![clash_label]))
        .build();
    let tc = TestContext::new();
    let config = host_config();
    let ctx = tc.context(
        app_label,
        &attrs,
        &config,
        &fx.package_dir,
        fx.exec.cas(),
        &deps,
    );
    let err = OciImage
        .analyze(&ctx)
        .expect_err("must reject input colliding with reserved base staging path");
    assert!(err.to_string().contains("reserved base image staging path"));
}
