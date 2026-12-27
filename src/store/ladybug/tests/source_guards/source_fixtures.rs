use super::source_contracts::WAL_RECOVERY_NEEDLES;
use super::*;

pub(in crate::store::ladybug::tests) fn write_temp_ladybug_tree(
    label: &str,
    files: &[(&str, &str)],
) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!(
        "ns-ladybug-inline-guard-{}-{}-{}",
        label,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    for (rel, text) in files {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create fixture directory");
        }
        std::fs::write(&path, text).expect("write fixture module");
    }
    root
}

pub(in crate::store::ladybug::tests) fn wal_recovery_source_fixture() -> String {
    let mut src = String::from(
            "fn open_in_mode(mode: ArmMode, request: &ArmRequest) -> Result<Database> {\n    Ok(Database::new(request.local_path, config)?)\n}\n",
        );
    for arm in RECOVERY_ARMS.iter() {
        let path = format!("RecoveryArmId::{:?}", arm.id);
        src.push_str(&format!(
            "const _: () = |arm| {{ let _ = {path}; let _ = {path}; }};\n"
        ));
    }
    for needle in WAL_RECOVERY_NEEDLES {
        match *needle {
            "enableChecksums" => src.push_str("let _ = err_msg.contains(\"enableChecksums\");\n"),
            "CHECKPOINT;" => {
                src.push_str("let _ = conn.query(\"CHECKPOINT;\");\n");
            }
            "force_checkpoint_on_close=false" => {
                src.push_str("let _ = conn.query(\"CALL force_checkpoint_on_close=false\");\n")
            }
            _ => src.push_str(&format!("let _ = {needle};\n")),
        }
    }
    src
}
