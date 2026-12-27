use super::*;

pub(in crate::store::ladybug::tests) fn check_module_path_components(
    path: &std::path::Path,
) -> Result<(), String> {
    let manifest_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let temp_root = std::env::temp_dir();
    let current = std::env::current_dir().ok();
    let mut anchors = vec![
        manifest_root.to_path_buf(),
        temp_root,
        std::path::PathBuf::from("/tmp"),
        std::path::PathBuf::from("/private/tmp"),
    ];
    if let Some(cwd) = current {
        anchors.push(cwd);
    }
    let mut anchor_rel = None;
    for anchor in anchors {
        let Ok(canonical_anchor) = std::fs::canonicalize(&anchor) else {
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
            let canonical_current = std::fs::canonicalize(&current).map_err(|e| {
                format!(
                    "module path anchor {} is unreadable: {e}",
                    current.display()
                )
            })?;
            (canonical_current, path.to_path_buf())
        }
    };
    let mut anchor_cur = std::path::PathBuf::new();
    for component in anchor.components() {
        anchor_cur.push(component.as_os_str());
        // A Windows drive prefix such as `\\?\C:` is not a file; the check
        // starts at the root that follows it.
        if matches!(component, std::path::Component::Prefix(_)) {
            continue;
        }
        let meta = std::fs::symlink_metadata(&anchor_cur).map_err(|e| {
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
        let meta = std::fs::symlink_metadata(&cur)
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

/// Reads the active Ladybug module tree: root `ladybug.rs` plus every
/// regular `.rs` file beneath sibling `ladybug/` recursively. Symlinks are
/// never followed.
pub(in crate::store::ladybug::tests) fn read_ladybug_module_tree(
    root_file: &std::path::Path,
) -> Result<Vec<(String, String)>, String> {
    let root_meta = std::fs::symlink_metadata(root_file).map_err(|e| {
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
    let parent = root_file
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."));
    let root_name = root_file
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("module root has no UTF-8 name: {}", root_file.display()))?
        .to_string();
    let root_text = std::fs::read_to_string(root_file)
        .map_err(|e| format!("module root {} is unreadable: {e}", root_file.display()))?;
    let mut out = vec![(root_name, root_text)];
    let module_dir = root_file.with_extension("");
    match std::fs::symlink_metadata(&module_dir) {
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
            walk_ladybug_module_dir(&module_dir, parent, &mut out)?;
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

pub(in crate::store::ladybug::tests) fn walk_ladybug_module_dir(
    dir: &std::path::Path,
    base_parent: &std::path::Path,
    out: &mut Vec<(String, String)>,
) -> Result<(), String> {
    let mut entries: Vec<std::path::PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| format!("module directory {} is unreadable: {e}", dir.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("module directory {} is unreadable: {e}", dir.display()))?
        .into_iter()
        .map(|entry| entry.path())
        .collect();
    entries.sort();
    for path in entries {
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|e| format!("module entry {} is unreadable: {e}", path.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!(
                "module entry is a symlink and will not be followed: {}",
                path.display()
            ));
        }
        if meta.is_dir() {
            walk_ladybug_module_dir(&path, base_parent, out)?;
        } else if meta.is_file() {
            if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                let rel = path
                    .strip_prefix(base_parent)
                    .map_err(|e| format!("module path {} escapes its tree: {e}", path.display()))?
                    .to_string_lossy()
                    .replace('\\', "/");
                let text = std::fs::read_to_string(&path)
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
