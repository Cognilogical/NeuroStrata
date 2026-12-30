use super::{git_stdout_in, hook_bash, write_exec_hook, SCAFFOLDED_PRE_PUSH_HOOK};

const STUB: &str = r#"#!/bin/sh
echo "$*" >> "$STUB_LOG"
if [ "$1 $2" = "namespace resolve" ]; then
case "$3" in
--pushed)
    if [ -n "$STUB_OLD" ]; then
        echo "error: unexpected argument '--pushed' found" >&2
        exit 2
    fi
    cat > "$STUB_STDIN"
    [ -n "$STUB_PUSHED_EXIT" ] && exit "$STUB_PUSHED_EXIT"
    printf '%s\n' $STUB_PRINT
    exit 0
    ;;
--help)
    [ -n "$STUB_OLD" ] || echo "      --pushed  Read the pre-push hook's stdin"
    exit 0
    ;;
esac
echo example-project
exit 0
fi
exit 0
"#;

struct Run {
    code: Option<i32>,
    stderr: String,
    /// `task gate` arguments, in call order.
    gates: Vec<String>,
    pushed_calls: usize,
    stdin_seen: String,
    folder: String,
}

fn run_hook(stdin: &str, envs: &[(&str, &str)]) -> Option<Run> {
    let Some(bash) = hook_bash() else {
        eprintln!("skipped: no bash to run the hook with");
        return None;
    };
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = dunce::canonicalize(tmp.path()).unwrap();
    git_stdout_in(&root, &["init", "-q"]);
    let folder = root.file_name().unwrap().to_string_lossy().into_owned();
    let hook = root.join("pre-push");
    std::fs::write(&hook, SCAFFOLDED_PRE_PUSH_HOOK).unwrap();
    let stub_dir = root.join("stub-bin");
    std::fs::create_dir_all(&stub_dir).unwrap();
    write_exec_hook(&stub_dir.join("neurostrata-mcp"), STUB);
    let slash = |p: std::path::PathBuf| p.to_string_lossy().replace('\\', "/");
    let log = root.join("stub.log");
    let seen = root.join("stub.stdin");
    let mut dirs = vec![stub_dir.clone()];
    if let Some(bin) = bash.parent() {
        dirs.push(bin.to_path_buf());
    }
    dirs.extend(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).filter(|d| {
            !d.join("neurostrata-mcp").is_file() && !d.join("neurostrata-mcp.exe").is_file()
        }),
    );
    let mut cmd = std::process::Command::new(&bash);
    cmd.arg(&hook)
        .current_dir(&root)
        .env("PATH", std::env::join_paths(dirs).expect("join PATH"))
        .env("STUB_LOG", slash(log.clone()))
        .env("STUB_STDIN", slash(seen.clone()))
        .env_remove("NEUROSTRATA_SKIP_GATE")
        .env_remove("STUB_OLD")
        .env_remove("STUB_PUSHED_EXIT")
        .env_remove("STUB_PRINT")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    for (key, value) in envs {
        cmd.env(key, value);
    }
    let mut child = cmd.spawn().expect("the hook runs");
    {
        use std::io::Write as _;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
    }
    let out = child.wait_with_output().unwrap();
    let log = std::fs::read_to_string(&log).unwrap_or_default();
    Some(Run {
        code: out.status.code(),
        stderr: String::from_utf8_lossy(&out.stderr).to_string(),
        gates: log
            .lines()
            .filter_map(|l| l.strip_prefix("task gate "))
            .map(str::to_string)
            .collect(),
        pushed_calls: log
            .lines()
            .filter(|l| *l == "namespace resolve --pushed")
            .count(),
        stdin_seen: std::fs::read_to_string(&seen).unwrap_or_default(),
        folder,
    })
}

const REFS: &str = "refs/heads/main 1111111111111111111111111111111111111111 refs/heads/main 0000000000000000000000000000000000000000\n";
/// How the hook names REFS' one pushed ref to `task gate` (#1076).
const REF_ARGS: &str = "--rev 1111111111111111111111111111111111111111 --ref refs/heads/main";

#[test]
fn hook_gates_each_printed_namespace_strict() {
    let Some(run) = run_hook(REFS, &[("STUB_PRINT", "alpha beta alpha")]) else {
        return;
    };
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(run.pushed_calls, 1, "one --pushed call per push");
    assert_eq!(
        run.stdin_seen, REFS,
        "the hook's stdin reaches --pushed unchanged"
    );
    let want: Vec<String> = [run.folder.as_str(), "alpha", "beta"]
        .iter()
        .map(|ns| format!("{ns} {REF_ARGS} --strict"))
        .collect();
    assert_eq!(
        run.gates, want,
        "the folder name, then each printed namespace once"
    );
}

#[test]
fn hook_blocks_on_pushed_failure() {
    let Some(run) = run_hook(REFS, &[("STUB_PUSHED_EXIT", "1")]) else {
        return;
    };
    assert_eq!(run.code, Some(1), "a failed --pushed blocks the push");
    assert!(
        run.stderr.contains(
            "error: neurostrata-mcp namespace resolve --pushed failed — gate NOT run for this push"
        ) && !run.stderr.contains("too old"),
        "{}",
        run.stderr
    );
    assert!(
        run.gates.is_empty(),
        "no gate runs on namespaces it could not work out"
    );
}

#[test]
fn old_cli_without_pushed_blocks_with_upgrade_message() {
    let Some(run) = run_hook(REFS, &[("STUB_OLD", "1")]) else {
        return;
    };
    assert_eq!(run.code, Some(1), "an old CLI blocks the push");
    assert!(
        run.stderr
            .contains("neurostrata-mcp is too old for this hook; upgrade it"),
        "{}",
        run.stderr
    );
    assert!(run.gates.is_empty());
}

#[test]
fn no_marker_gates_exactly_folder_name_and_resolved_namespace() {
    // With no marker, --pushed prints the folder name and the
    // resolved namespace and nothing else.
    let folder_probe = run_hook(REFS, &[("STUB_PRINT", "example-project")]);
    let Some(run) = folder_probe else {
        return;
    };
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(
        run.gates,
        vec![
            format!("{} {REF_ARGS} --strict", run.folder),
            format!("example-project {REF_ARGS} --strict")
        ]
    );
}
