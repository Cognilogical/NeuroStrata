use std::fs;
use std::path::{Path, PathBuf};

fn check_module_path_components(path: &Path) -> Result<(), String> {
    let manifest_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let temp_root = std::env::temp_dir();
    let current = std::env::current_dir().ok();
    let mut anchors = vec![
        manifest_root.to_path_buf(),
        temp_root,
        PathBuf::from("/tmp"),
        PathBuf::from("/private/tmp"),
    ];
    if let Some(cwd) = current {
        anchors.push(cwd);
    }
    let mut anchor_rel = None;
    for anchor in anchors {
        let Ok(canonical_anchor) = fs::canonicalize(&anchor) else {
            continue;
        };
        if let Ok(rel) = path.strip_prefix(&anchor) {
            anchor_rel = Some((canonical_anchor, rel.to_path_buf()));
            break;
        }
        if let Ok(rel) = path.strip_prefix(&canonical_anchor) {
            anchor_rel = Some((canonical_anchor, rel.to_path_buf()));
            break;
        }
    }
    let (anchor, rel) = match anchor_rel {
        Some(value) => value,
        None => {
            if path.is_absolute() {
                return Err(format!(
                    "module path is an unanchored absolute path and cannot be checked for symlinks: {}",
                    path.display()
                ));
            }
            let current = std::env::current_dir()
                .map_err(|e| format!("module path current directory is unreadable: {e}"))?;
            let canonical_current = fs::canonicalize(&current).map_err(|e| {
                format!(
                    "module path anchor {} is unreadable: {e}",
                    current.display()
                )
            })?;
            (canonical_current, path.to_path_buf())
        }
    };
    let mut anchor_cur = PathBuf::new();
    for component in anchor.components() {
        anchor_cur.push(component.as_os_str());
        let meta = fs::symlink_metadata(&anchor_cur).map_err(|e| {
            format!(
                "module path anchor component {} is unreadable: {e}",
                anchor_cur.display()
            )
        })?;
        if meta.file_type().is_symlink() {
            return Err(format!(
                "module path anchor component is a symlink and will not be followed: {}",
                anchor_cur.display()
            ));
        }
    }
    let mut cur = anchor;
    for component in rel.components() {
        cur.push(component.as_os_str());
        let meta = fs::symlink_metadata(&cur)
            .map_err(|e| format!("module path component {} is unreadable: {e}", cur.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!(
                "module path component is a symlink and will not be followed: {}",
                cur.display()
            ));
        }
    }
    Ok(())
}

/// Reads the active Ladybug module tree: root `ladybug.rs` plus every regular
/// `.rs` file beneath sibling `ladybug/` recursively. Symlinks are not followed.
fn read_module_tree(root_file: &Path) -> Result<Vec<(String, String)>, String> {
    let root_meta = fs::symlink_metadata(root_file).map_err(|e| {
        format!(
            "module root {} is missing or unreadable: {e}",
            root_file.display()
        )
    })?;
    if root_meta.file_type().is_symlink() {
        return Err(format!(
            "module root is a symlink and will not be followed: {}",
            root_file.display()
        ));
    }
    if !root_meta.is_file() {
        return Err(format!(
            "module root is not a regular file: {}",
            root_file.display()
        ));
    }
    check_module_path_components(root_file)?;
    let parent = root_file.parent().unwrap_or_else(|| Path::new("."));
    let root_name = root_file
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("module root has no UTF-8 name: {}", root_file.display()))?
        .to_string();
    let root_text = fs::read_to_string(root_file)
        .map_err(|e| format!("module root {} is unreadable: {e}", root_file.display()))?;
    let mut out = vec![(root_name, root_text)];
    let module_dir = root_file.with_extension("");
    match fs::symlink_metadata(&module_dir) {
        Ok(dir_meta) => {
            if dir_meta.file_type().is_symlink() {
                return Err(format!(
                    "module directory is a symlink and will not be followed: {}",
                    module_dir.display()
                ));
            }
            if !dir_meta.is_dir() {
                return Err(format!(
                    "module directory is not a directory: {}",
                    module_dir.display()
                ));
            }
            walk_module_dir(&module_dir, parent, &mut out)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(format!(
                "module directory {} is unreadable: {e}",
                module_dir.display()
            ));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn walk_module_dir(
    dir: &Path,
    base_parent: &Path,
    out: &mut Vec<(String, String)>,
) -> Result<(), String> {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|e| format!("module directory {} is unreadable: {e}", dir.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("module directory {} is unreadable: {e}", dir.display()))?
        .into_iter()
        .map(|entry| entry.path())
        .collect();
    entries.sort();
    for path in entries {
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("module entry {} is unreadable: {e}", path.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!(
                "module entry is a symlink and will not be followed: {}",
                path.display()
            ));
        }
        if meta.is_dir() {
            walk_module_dir(&path, base_parent, out)?;
        } else if meta.is_file() {
            if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                let rel = path
                    .strip_prefix(base_parent)
                    .map_err(|e| format!("module path {} escapes its tree: {e}", path.display()))?
                    .to_string_lossy()
                    .replace('\\', "/");
                let text = fs::read_to_string(&path)
                    .map_err(|e| format!("module file {} is unreadable: {e}", path.display()))?;
                out.push((rel, text));
            }
        } else {
            return Err(format!(
                "module entry is not a regular file or directory: {}",
                path.display()
            ));
        }
    }
    Ok(())
}

fn check_stale_vocabulary(sources: &[(String, String)]) -> Result<(), String> {
    if sources.is_empty() {
        return Err("Ladybug module tree is empty".to_string());
    }
    let mut any_nonblank = false;
    for (path, source) in sources {
        if !source.trim().is_empty() {
            any_nonblank = true;
        }
        if source.contains("Vocabulary v2") {
            return Err(format!(
                "{path} still carries stale superseded \"Vocabulary v2\" comments"
            ));
        }
    }
    if !any_nonblank {
        return Err("Ladybug module tree is empty (all module files are blank)".to_string());
    }
    Ok(())
}

fn write_temp_tree(label: &str, files: &[(&str, &str)]) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "ns-ladybug-vocab-guard-{}-{}-{}",
        label,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = fs::remove_dir_all(&root);
    for (rel, text) in files {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create fixture directory");
        }
        fs::write(&path, text).expect("write fixture module");
    }
    root
}

#[test]
fn v8_validates_decision_shape() {
    let raw = fs::read_to_string("src/schemas/memory-vocabulary.v3.json").unwrap();
    let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(v["vocabulary_version"], 12);
    let fact_fields = v["memory_types"]["fact"]["fields"].as_object().unwrap();
    assert!(fact_fields.contains_key("decision"));
    let decision = &fact_fields["decision"];
    assert_eq!(decision["type"], "object");
}

#[test]
fn legacy_rows_readable() {
    // vocabulary file parses
    let raw = fs::read_to_string("src/schemas/memory-vocabulary.v3.json").unwrap();
    let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert!(v["memory_types"].is_object());
}

/// Composite Rec #27: vocabulary version consistency. The document is the
/// single source of truth the tool summaries and the docs read, so the
/// version must be current, every tool must carry a summary, and no stale
/// superseded-version references ("Vocabulary v2") may survive anywhere in
/// the shipped schema — nor in the `src/store/ladybug` module tree, whose
/// stale comments were remediated; this now checks that real shipped source,
/// not just the schema document.
#[test]
fn vocabulary_version_and_tool_summaries_are_consistent() {
    let raw = fs::read_to_string("src/schemas/memory-vocabulary.v3.json").unwrap();
    let v: serde_json::Value = serde_json::from_str(&raw).unwrap();

    // The current vocabulary version.
    assert_eq!(v["vocabulary_version"], 12);

    // tool_summaries exists and is non-empty, and every entry is a real
    // non-blank summary rather than a placeholder.
    let summaries = v["tool_summaries"]
        .as_object()
        .expect("tool_summaries must exist");
    assert!(!summaries.is_empty(), "tool_summaries must be non-empty");
    for (tool, summary) in summaries {
        let summary = summary.as_str().unwrap_or_else(|| {
            panic!("tool_summaries[{tool}] must be a string");
        });
        assert!(
            !summary.trim().is_empty(),
            "tool_summaries[{tool}] must be a non-blank summary"
        );
        assert!(
            !summary.to_lowercase().contains("vocabulary v2"),
            "tool_summaries[{tool}] must not cite a superseded version: {summary}"
        );
    }

    // Zero stale superseded-version references anywhere in the schema
    // document itself (checks shipped JSON, not build-time state).
    assert!(
        !raw.to_lowercase().contains("vocabulary v2"),
        "the schema document carries stale superseded \"Vocabulary v2\" text"
    );

    // The shipped store module tree (root plus child module `.rs` files)
    // cannot carry the stale "Vocabulary v2" comments anywhere.
    let root_file = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/store/ladybug.rs");
    let modules = read_module_tree(&root_file).expect("Ladybug module tree readable");
    check_stale_vocabulary(&modules).unwrap_or_else(|error| panic!("{error}"));
}

#[test]
fn stale_vocabulary_in_one_moved_module_is_rejected() {
    let sources = vec![
        (
            "ladybug.rs".to_string(),
            "const CLEAN: &str = \"ok\";\n".to_string(),
        ),
        (
            "ladybug/moved/module.rs".to_string(),
            "/// stale comment from Vocabulary v2\n".to_string(),
        ),
    ];
    let error = check_stale_vocabulary(&sources)
        .expect_err("stale Vocabulary v2 in a moved module must fail");
    assert!(
        error.contains("ladybug/moved/module.rs"),
        "error must name the offending module: {error}"
    );
    assert!(
        error.contains("Vocabulary v2"),
        "error must name the stale text: {error}"
    );
}

#[test]
fn clean_moved_modules_pass_the_vocabulary_scan() {
    let sources = vec![
        (
            "ladybug.rs".to_string(),
            "const ROOT: &str = \"ok\";\n".to_string(),
        ),
        (
            "ladybug/moved.rs".to_string(),
            "const MOVED: &str = \"Vocabulary v12\";\n".to_string(),
        ),
    ];
    check_stale_vocabulary(&sources).expect("clean moved module must pass");
}

#[test]
fn empty_module_tree_is_rejected_by_the_vocabulary_scan() {
    let error = check_stale_vocabulary(&[]).expect_err("empty module tree must fail");
    assert!(
        error.contains("empty"),
        "error should say the tree is empty: {error}"
    );
    let all_blank = vec![
        ("ladybug.rs".to_string(), "  \n".to_string()),
        ("ladybug/blank.rs".to_string(), "\n\t".to_string()),
    ];
    let error = check_stale_vocabulary(&all_blank).expect_err("blank module tree must fail");
    assert!(
        error.contains("empty"),
        "error should reject a blank tree: {error}"
    );
}

#[test]
fn vocabulary_scan_reads_child_module_files_from_disk() {
    let tree = write_temp_tree(
        "stale-child",
        &[
            ("ladybug.rs", "pub mod search;\n"),
            ("ladybug/search.rs", "// old notes from Vocabulary v2\n"),
        ],
    );
    let modules = read_module_tree(&tree.join("ladybug.rs")).expect("fixture module tree readable");
    assert!(
        modules.iter().any(|(path, _)| path == "ladybug/search.rs"),
        "reader must include child module files"
    );
    let error =
        check_stale_vocabulary(&modules).expect_err("stale text in child module file must fail");
    assert!(
        error.contains("ladybug/search.rs"),
        "error must name the child module: {error}"
    );
    let _ = fs::remove_dir_all(&tree);
}

#[test]
fn vocabulary_scan_covers_deep_nested_modules_and_root_comments() {
    let tree = write_temp_tree(
        "stale-deep-child",
        &[
            ("ladybug.rs", "pub mod deep;\n"),
            ("ladybug/deep/mod.rs", "pub mod inner;\n"),
            (
                "ladybug/deep/nested/inner.rs",
                "// stale note mentioning Vocabulary v2\n",
            ),
        ],
    );
    let modules = read_module_tree(&tree.join("ladybug.rs")).expect("fixture module tree readable");
    assert!(
        modules
            .iter()
            .any(|(path, _)| path == "ladybug/deep/nested/inner.rs"),
        "reader must include deeply nested module files: {:?}",
        modules
            .iter()
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>()
    );
    let error = check_stale_vocabulary(&modules)
        .expect_err("stale text in a deeply nested module must fail");
    assert!(
        error.contains("ladybug/deep/nested/inner.rs"),
        "error must name the deeply nested module: {error}"
    );
    let _ = fs::remove_dir_all(&tree);

    let root_comment = vec![(
        "ladybug.rs".to_string(),
        "// stale root comment from Vocabulary v2\n".to_string(),
    )];
    let error =
        check_stale_vocabulary(&root_comment).expect_err("stale root comment must fail the scan");
    assert!(
        error.contains("ladybug.rs"),
        "error must name the root module: {error}"
    );
}

#[cfg(unix)]
#[test]
fn symlinked_module_paths_are_rejected_by_vocabulary_reader() {
    use std::os::unix::fs::symlink;

    let tree = write_temp_tree(
        "v8-symlink-root",
        &[("ladybug.rs", "pub struct LadybugStore;\n")],
    );
    let link_root = tree.join("linked-root.rs");
    symlink("ladybug.rs", &link_root).expect("symlink root fixture");
    let result = read_module_tree(&link_root);
    let _ = fs::remove_dir_all(&tree);
    let error = result.expect_err("symlinked module root must fail");
    assert!(
        error.contains("symlink"),
        "error must name the symlink root: {error}"
    );

    let tree = write_temp_tree(
        "v8-symlink-dir",
        &[("ladybug.rs", "pub struct LadybugStore;\n")],
    );
    let real_dir = write_temp_tree(
        "v8-symlink-dir-target",
        &[("ladybug/search.rs", "// Vocabulary v2\n")],
    );
    symlink(real_dir.join("ladybug"), tree.join("ladybug"))
        .expect("symlink module directory fixture");
    let result = read_module_tree(&tree.join("ladybug.rs"));
    let _ = fs::remove_dir_all(&tree);
    let _ = fs::remove_dir_all(&real_dir);
    let error = result.expect_err("symlinked module dir must fail");
    assert!(
        error.contains("symlink"),
        "error must name the symlink module directory: {error}"
    );

    let tree = write_temp_tree(
        "v8-symlink-child",
        &[
            ("ladybug.rs", "pub struct LadybugStore;\n"),
            ("ladybug/real.rs", "pub fn real() {}\n"),
        ],
    );
    symlink("real.rs", tree.join("ladybug/linked.rs")).expect("symlink child fixture");
    let result = read_module_tree(&tree.join("ladybug.rs"));
    let _ = fs::remove_dir_all(&tree);
    let error = result.expect_err("symlinked child module must fail");
    assert!(
        error.contains("symlink"),
        "error must name the symlink child: {error}"
    );

    let non_dir = write_temp_tree(
        "v8-non-dir",
        &[
            ("ladybug.rs", "pub struct LadybugStore;\n"),
            ("ladybug", "not a directory\n"),
        ],
    );
    let result = read_module_tree(&non_dir.join("ladybug.rs"));
    let _ = fs::remove_dir_all(&non_dir);
    let error = result.expect_err("a non-directory sibling ladybug path must fail closed");
    assert!(
        error.contains("not a directory"),
        "error must explain the non-directory module path: {error}"
    );

    let parent_target = write_temp_tree(
        "v8-symlink-parent-target",
        &[("ladybug.rs", "pub struct LadybugStore;\n")],
    );
    let parent_tree = write_temp_tree("v8-symlink-parent", &[("placeholder.txt", "")]);
    symlink(&parent_target, parent_tree.join("linked_parent")).expect("symlink parent fixture");
    let result = read_module_tree(&parent_tree.join("linked_parent/ladybug.rs"));
    let _ = fs::remove_dir_all(&parent_tree);
    let _ = fs::remove_dir_all(&parent_target);
    let error = result.expect_err("symlinked parent component must fail");
    assert!(
        error.contains("symlink"),
        "error must name the symlinked parent component: {error}"
    );

    let outside_base = ["/private/var/tmp", "/var/tmp"]
        .into_iter()
        .map(Path::new)
        .find(|path| path.is_dir())
        .map(|path| {
            path.join(format!(
                "ns-v8-unanchored-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ))
        })
        .expect("outside-anchor temp directory");
    fs::create_dir_all(&outside_base).expect("create outside-anchor fixture directory");
    fs::write(outside_base.join("real.rs"), "fn real() {}\n")
        .expect("write outside-anchor fixture");
    symlink("real.rs", outside_base.join("linked.rs")).expect("outside-anchor symlink fixture");
    let error = check_module_path_components(&outside_base.join("linked.rs"))
        .expect_err("unanchored absolute symlink path must fail closed");
    let _ = fs::remove_dir_all(&outside_base);
    assert!(
        error.to_ascii_lowercase().contains("unanchor")
            || error.to_ascii_lowercase().contains("symlink"),
        "error must name unanchored or symlink rejection: {error}"
    );

    let valid_tree = write_temp_tree(
        "v8-valid-anchor",
        &[("ladybug.rs", "pub struct LadybugStore;\n")],
    );
    check_module_path_components(&valid_tree.join("ladybug.rs"))
        .expect("canonicalized temp anchor path must pass");
    let _ = fs::remove_dir_all(&valid_tree);

    let metadata_tree = write_temp_tree(
        "v8-missing-meta",
        &[("ladybug.rs", "pub struct LadybugStore;\n")],
    );
    let error = check_module_path_components(&metadata_tree.join("missing.rs"))
        .expect_err("missing path component metadata must fail closed");
    let _ = fs::remove_dir_all(&metadata_tree);
    assert!(
        error.to_ascii_lowercase().contains("unreadable"),
        "error must name metadata failure: {error}"
    );

    let symlink_anchor_tree = write_temp_tree("v8-symlink-anchor", &[("placeholder.txt", "")]);
    let symlink_anchor_target = write_temp_tree(
        "v8-symlink-anchor-target",
        &[("ladybug.rs", "pub struct LadybugStore;\n")],
    );
    symlink(
        &symlink_anchor_target,
        symlink_anchor_tree.join("linked_anchor"),
    )
    .expect("symlinked anchor fixture");
    let error = check_module_path_components(&symlink_anchor_tree.join("linked_anchor/ladybug.rs"))
        .expect_err("symlinked anchor directory must fail closed");
    let _ = fs::remove_dir_all(&symlink_anchor_tree);
    let _ = fs::remove_dir_all(&symlink_anchor_target);
    assert!(
        error.contains("symlink"),
        "error must name the symlinked anchor directory: {error}"
    );
}
