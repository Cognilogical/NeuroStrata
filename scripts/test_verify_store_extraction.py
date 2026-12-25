#!/usr/bin/env python3
"""Fixture tests for scripts/verify-store-extraction.py (TDD red-first)."""
import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("verify-store-extraction.py")

SOURCE = "src/store/ladybug/vector_store.rs"
MUTATE = "src/store/ladybug/vector_store/mutate.rs"
INIT = "src/store/ladybug/vector_store/init.rs"
MAP = "docs/superpowers/plans/2026-12-24-ladybug-test-extraction-map.json"

ROOT = """\
pub struct LadybugStore {
    count: u32,
}

impl LadybugStore {
    fn check(&self) {}
}

fn escape(value: &str) -> String {
    value.to_string()
}

mod vector_store;
"""

TRAITS = """\
pub trait VectorStore {
    async fn init(&self, namespace: &str) -> Result<()>;
    async fn relocate(&self, id: &str, from: &str, to: &str) -> Result<u32>;
    async fn list(&self) -> Result<u32>;
    fn is_dirty(&self) -> bool {
        false
    }
}
"""

USES = """\
#[cfg(test)]
use super::pause_if_armed;
use super::{async_trait, escape, LadybugStore, VectorStore};
use anyhow::Result;
"""

INIT_BODY = """\
    {
        // identity first
        self.check();
        Ok(())
    }
"""

RELOCATE_BODY = """\
    {
        /* pick the row */
        let query = format!("MATCH (m) WHERE m.id = '{}' AND m.ns = '{}'", escape(id), from);
        #[cfg(test)]
        pause_if_armed("relocate").await;
        Ok((query.len() + to.len()) as u32) // trailing note
    }
"""

INIT_SIG = "async fn init(&self, namespace: &str) -> Result<()>"
RELOCATE_SIG = "async fn relocate(&self, id: &str, from: &str, to: &str) -> Result<u32>"


def method(signature, body, doc=""):
    return f"{doc}    {signature} {body.lstrip()}"


INIT_METHOD = method(INIT_SIG, INIT_BODY, "    /// Prepare the schema.\n")
RELOCATE_METHOD = method(RELOCATE_SIG, RELOCATE_BODY, "    /// Move one row.\n")
LIST_METHOD = method("async fn list(&self) -> Result<u32>", "{\n        Ok(1)\n    }\n")

INIT_DELEGATION = method(
    INIT_SIG,
    "{\n        self.init_body(namespace).await\n    }\n",
    "    /// Prepare the schema.\n",
)
RELOCATE_DELEGATION = method(
    RELOCATE_SIG,
    "{\n        self.relocate_body(id, from, to).await\n    }\n",
    "    /// Move one row.\n",
)


def source(mods, *methods, uses=USES):
    declarations = "".join(f"mod {name};\n" for name in mods)
    if declarations:
        declarations += "\n"
    impl = "\n".join(methods)
    return f"{uses}\n{declarations}#[async_trait]\nimpl VectorStore for LadybugStore {{\n{impl}}}\n"


def child(uses, *methods):
    return f"{uses}\nimpl LadybugStore {{\n" + "\n".join(methods) + "}\n"


MUTATE_USES = """\
#[cfg(test)]
use crate::store::ladybug::pause_if_armed;
use crate::store::ladybug::{escape, LadybugStore};
use anyhow::Result;
"""

INIT_USES = """\
use crate::store::ladybug::LadybugStore;
use anyhow::Result;
"""


def helper(signature, body, name, visibility="pub(super) "):
    old = signature.split("(")[0].split()[-1]
    renamed = signature.replace(f"fn {old}(", f"fn {name}(", 1)
    return method(visibility + renamed, body)


RELOCATE_HELPER = helper(RELOCATE_SIG, RELOCATE_BODY, "relocate_body")
INIT_HELPER = helper(INIT_SIG, INIT_BODY, "init_body")


def entry(name, file):
    return {name: {"helper": f"{name}_body", "file": file}}


def extraction_map(methods):
    return json.dumps(
        {"source": SOURCE, "impl": "VectorStore for LadybugStore", "methods": methods},
        indent=2,
    )


RELOCATE_MAP = extraction_map(entry("relocate", MUTATE))
BOTH_MAP = extraction_map({**entry("relocate", MUTATE), **entry("init", INIT)})

BASE = {
    "src/store/ladybug.rs": ROOT,
    "src/traits.rs": TRAITS,
    "tests/smoke.rs": "#[test]\nfn smoke() {}\n",
    SOURCE: source([], INIT_METHOD, RELOCATE_METHOD, LIST_METHOD),
}

STAGE_ONE = {
    SOURCE: source(["mutate"], INIT_METHOD, RELOCATE_DELEGATION, LIST_METHOD),
    MUTATE: child(MUTATE_USES, RELOCATE_HELPER),
}

STAGE_TWO = {
    SOURCE: source(["init", "mutate"], INIT_DELEGATION, RELOCATE_DELEGATION, LIST_METHOD),
    INIT: child(INIT_USES, INIT_HELPER),
}


def write(root, files):
    for rel, text in files.items():
        path = root / rel
        if text is None:
            path.unlink()
            continue
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")


def git(repo, *args):
    subprocess.run(
        [
            "git",
            "-C",
            str(repo),
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=fixture@invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
            *args,
        ],
        check=True,
        capture_output=True,
    )


def run(args):
    result = subprocess.run(
        [sys.executable, "-I", str(SCRIPT), *args], capture_output=True, text=True
    )
    return result.returncode, result.stdout + result.stderr


class GateCase(unittest.TestCase):
    def setUp(self):
        self.assertTrue(SCRIPT.is_file(), f"the gate is missing: {SCRIPT}")
        self.tmp = Path(tempfile.mkdtemp(prefix="store-extraction-"))
        self.addCleanup(shutil.rmtree, self.tmp, True)

    def gate(self, head=None, map_text=RELOCATE_MAP, base=None):
        """`verify` over a base tree and a head tree that overlays it."""
        base_files = {**BASE, **(base or {})}
        head_files = {**base_files, **STAGE_ONE, **(head or {})}
        for name, files in (("base", base_files), ("head", head_files)):
            root = self.tmp / name
            shutil.rmtree(root, True)
            write(root, {rel: text for rel, text in files.items() if text is not None})
        map_path = self.tmp / "map.json"
        map_path.write_text(map_text, encoding="utf-8")
        return run(
            [
                "verify",
                "--base",
                str(self.tmp / "base"),
                "--root",
                str(self.tmp / "head"),
                "--map",
                str(map_path),
            ]
        )

    def assertPasses(self, result, needle="extraction conserved"):
        code, output = result
        self.assertEqual(code, 0, output)
        self.assertIn(needle, output)

    def assertFails(self, result, *needles):
        code, output = result
        self.assertEqual(code, 1, f"gate did not reject:\n{output}")
        self.assertIn("FAIL:", output)
        self.assertNotIn("Traceback", output)
        for needle in needles:
            self.assertIn(needle, output)

    def source_with(self, delegation=RELOCATE_DELEGATION, list_method=LIST_METHOD, **kwargs):
        return source(["mutate"], INIT_METHOD, delegation, list_method, **kwargs)

    def mutate_with(self, old, new):
        text = STAGE_ONE[MUTATE]
        self.assertIn(old, text)
        return {MUTATE: text.replace(old, new, 1)}

    def delegation_with(self, old, new):
        self.assertIn(old, RELOCATE_DELEGATION)
        return {SOURCE: self.source_with(RELOCATE_DELEGATION.replace(old, new, 1))}


class PassingTest(GateCase):
    def test_one_extraction_passes(self):
        self.assertPasses(self.gate())

    def test_formatter_wrapping_with_trailing_commas_passes(self):
        wrapped = self.mutate_with(
            "(&self, id: &str, from: &str, to: &str)",
            "(\n        &self,\n        id: &str,\n        from: &str,\n        to: &str,\n    )",
        )
        wrapped.update(
            self.delegation_with(
                "self.relocate_body(id, from, to).await",
                "self.relocate_body(\n            id,\n            from,\n            to,\n        )\n        .await",
            )
        )
        self.assertPasses(self.gate(wrapped))

    def test_next_stage_over_an_extracted_parent_passes(self):
        self.assertPasses(self.gate(STAGE_TWO, BOTH_MAP, base=STAGE_ONE))

    def test_two_stages_over_the_original_base_pass(self):
        self.assertPasses(self.gate(STAGE_TWO, BOTH_MAP))

    def test_cfg_on_the_method_is_carried_by_the_helper(self):
        gated = "    /// Move one row.\n", "    /// Move one row.\n    #[cfg(unix)]\n"
        base = {SOURCE: BASE[SOURCE].replace(*gated)}
        head = {
            SOURCE: STAGE_ONE[SOURCE].replace(*gated),
            **self.mutate_with("    pub(super)", "    #[cfg(unix)]\n    pub(super)"),
        }
        self.assertPasses(self.gate(head, base=base))


class BodyTest(GateCase):
    def test_changed_sql_literal_fails(self):
        self.assertFails(
            self.gate(self.mutate_with("m.ns = '{}'", "m.namespace = '{}'")), "body", "relocate"
        )

    def test_dropped_cfg_test_barrier_fails(self):
        dropped = self.mutate_with(
            '        #[cfg(test)]\n        pause_if_armed("relocate").await;\n', ""
        )
        self.assertFails(self.gate(dropped), "body", "relocate")

    def test_changed_line_comment_fails(self):
        self.assertFails(
            self.gate(self.mutate_with("// trailing note", "// another note")), "body"
        )

    def test_dropped_block_comment_fails(self):
        self.assertFails(self.gate(self.mutate_with("        /* pick the row */\n", "")), "body")

    def test_moved_comment_fails(self):
        moved = STAGE_ONE[MUTATE].replace("        /* pick the row */\n", "")
        moved = moved.replace("        #[cfg(test)]\n        pause", "        /* pick the row */\n        #[cfg(test)]\n        pause")
        self.assertFails(self.gate({MUTATE: moved}), "body")

    def test_relative_path_in_a_moved_body_fails(self):
        change = ("escape(id)", "super::escape(id)")
        base = {SOURCE: BASE[SOURCE].replace(*change)}
        self.assertFails(self.gate(self.mutate_with(*change), base=base), "super::")

    def test_location_macro_in_a_moved_body_fails(self):
        change = ("to.len()", "line!() as usize")
        base = {SOURCE: BASE[SOURCE].replace(*change)}
        self.assertFails(self.gate(self.mutate_with(*change), base=base), "line!")


class SignatureTest(GateCase):
    def test_narrower_helper_fails(self):
        self.assertFails(self.gate(self.mutate_with("pub(super) ", "")), "pub(super)")

    def test_wider_helper_fails(self):
        self.assertFails(self.gate(self.mutate_with("pub(super)", "pub(crate)")), "pub(super)")

    def test_changed_parameter_type_fails(self):
        self.assertFails(self.gate(self.mutate_with("from: &str", "from: &String")), "signature")

    def test_changed_return_type_fails(self):
        self.assertFails(
            self.gate(self.mutate_with("-> Result<u32>", "-> Result<u64>")), "signature"
        )

    def test_reordered_parameters_fail(self):
        self.assertFails(
            self.gate(self.mutate_with("from: &str, to: &str", "to: &str, from: &str")),
            "signature",
        )

    def test_extra_attribute_on_helper_fails(self):
        extra = self.mutate_with("    pub(super)", "    #[inline]\n    pub(super)")
        self.assertFails(self.gate(extra), "attribute")

    def test_missing_cfg_on_helper_fails(self):
        gated = "    /// Move one row.\n", "    /// Move one row.\n    #[cfg(unix)]\n"
        base = {SOURCE: BASE[SOURCE].replace(*gated)}
        head = {SOURCE: STAGE_ONE[SOURCE].replace(*gated)}
        self.assertFails(self.gate(head, base=base), "attribute")

    def test_attribute_on_the_helper_impl_fails(self):
        gated = self.mutate_with("impl LadybugStore {", "#[cfg(test)]\nimpl LadybugStore {")
        self.assertFails(self.gate(gated), "impl")


class DelegationTest(GateCase):
    def test_swapped_same_type_arguments_fail(self):
        self.assertFails(
            self.gate(self.delegation_with("(id, from, to)", "(id, to, from)")), "delegation"
        )

    def test_extra_statement_in_delegation_fails(self):
        extra = self.delegation_with(
            "self.relocate_body", "self.check();\n        self.relocate_body"
        )
        self.assertFails(self.gate(extra), "delegation")

    def test_comment_in_delegation_fails(self):
        extra = self.delegation_with("self.relocate_body", "// moved\n        self.relocate_body")
        self.assertFails(self.gate(extra), "delegation")

    def test_changed_trait_doc_comment_fails(self):
        self.assertFails(
            self.gate(self.delegation_with("Move one row", "Move a row")), "doc", "relocate"
        )

    def test_changed_trait_signature_fails(self):
        self.assertFails(
            self.gate(self.delegation_with("from: &str", "from: &String")), "signature"
        )

    def test_changed_impl_attribute_fails(self):
        changed = self.source_with().replace("#[async_trait]", "#[async_trait(?Send)]")
        self.assertFails(self.gate({SOURCE: changed}), "impl")


class CompletenessTest(GateCase):
    def test_unlisted_changed_method_fails(self):
        changed = LIST_METHOD.replace("Ok(1)", "Ok(2)")
        self.assertFails(
            self.gate({SOURCE: self.source_with(list_method=changed)}), "list", "not listed"
        )

    def test_unlisted_changed_comment_fails(self):
        changed = LIST_METHOD.replace("Ok(1)", "// one\n        Ok(1)")
        self.assertFails(
            self.gate({SOURCE: self.source_with(list_method=changed)}), "list", "not listed"
        )

    def test_listed_method_left_in_place_fails(self):
        self.assertFails(
            self.gate({SOURCE: BASE[SOURCE], MUTATE: None}), "relocate", "delegation"
        )

    def test_listed_method_with_no_helper_fails(self):
        self.assertFails(self.gate(map_text=BOTH_MAP), "init")

    def test_method_removed_from_the_impl_fails(self):
        self.assertFails(
            self.gate({SOURCE: source(["mutate"], INIT_METHOD, RELOCATE_DELEGATION)}), "list"
        )

    def test_listed_name_outside_the_trait_fails(self):
        both = extraction_map({**entry("relocate", MUTATE), **entry("vanish", MUTATE)})
        self.assertFails(self.gate(map_text=both), "vanish")

    def test_extracted_helper_edited_in_a_later_stage_fails(self):
        head = {**STAGE_TWO, **self.mutate_with("m.ns = '{}'", "m.namespace = '{}'")}
        self.assertFails(self.gate(head, BOTH_MAP, base=STAGE_ONE), "relocate")


class NameTest(GateCase):
    def renamed(self, name):
        head = self.mutate_with("fn relocate_body(", f"fn {name}(")
        head.update(self.delegation_with("self.relocate_body", f"self.{name}"))
        return self.gate(
            head, extraction_map({"relocate": {"helper": name, "file": MUTATE}})
        )

    def test_helper_reusing_a_trait_method_name_fails(self):
        self.assertFails(self.renamed("list"), "list", "already")

    def test_helper_reusing_a_default_trait_method_name_fails(self):
        self.assertFails(self.renamed("is_dirty"), "is_dirty", "already")

    def test_helper_reusing_an_inherent_method_name_fails(self):
        self.assertFails(self.renamed("check"), "check", "already")


class NothingElseTest(GateCase):
    def test_extra_method_in_the_helper_impl_fails(self):
        extra = child(MUTATE_USES, RELOCATE_HELPER, "    fn spare(&self) {}\n")
        self.assertFails(self.gate({MUTATE: extra}), "spare")

    def test_extra_item_in_the_helper_file_fails(self):
        self.assertFails(
            self.gate({MUTATE: STAGE_ONE[MUTATE] + "\nfn escape(v: &str) -> String {\n    v.into()\n}\n"}),
            "escape",
        )

    def test_changed_root_item_fails(self):
        changed = ROOT.replace("value.to_string()", "value.replace('\\'', \"\")")
        self.assertFails(self.gate({"src/store/ladybug.rs": changed}), "escape")

    def test_changed_test_file_fails(self):
        self.assertFails(
            self.gate({"tests/smoke.rs": "#[test]\nfn smoke_two() {}\n"}), "tests/smoke.rs"
        )

    def test_unlisted_new_store_file_fails(self):
        self.assertFails(
            self.gate({"src/store/ladybug/vector_store/spare.rs": "use anyhow::Result;\n"}),
            "spare.rs",
        )

    def test_public_mod_declaration_fails(self):
        widened = self.source_with().replace("mod mutate;", "pub(crate) mod mutate;")
        self.assertFails(self.gate({SOURCE: widened}), "mod mutate;")

    def test_glob_import_in_helper_file_fails(self):
        glob = self.mutate_with("{escape, LadybugStore}", "*")
        self.assertFails(self.gate(glob), "use")

    def test_aliased_import_in_helper_file_fails(self):
        alias = self.mutate_with("{escape, LadybugStore}", "{other as escape, LadybugStore}")
        self.assertFails(self.gate(alias), "use")

    def test_sibling_path_import_fails(self):
        sibling = self.mutate_with(
            "use anyhow::Result;", "use anyhow::Result;\nuse super::init::escape;"
        )
        self.assertFails(self.gate(sibling), "use")

    def test_import_of_another_item_with_the_same_name_fails(self):
        other = self.mutate_with(
            "{escape, LadybugStore}", "{lexical::escape, LadybugStore}"
        )
        self.assertFails(self.gate(other), "use")

    def test_ungated_import_of_a_gated_name_fails(self):
        ungated = self.mutate_with("#[cfg(test)]\nuse", "use")
        self.assertFails(self.gate(ungated), "use")

    def test_new_import_in_the_source_file_fails(self):
        added = self.source_with(uses=USES + "use other::Result as Ok;\n")
        self.assertFails(self.gate({SOURCE: added}), "use")

    def test_repointed_root_import_fails(self):
        base = {"src/store/ladybug.rs": ROOT + "\nuse crate::one::helper;\n"}
        head = {"src/store/ladybug.rs": ROOT + "\nuse crate::two::helper;\n"}
        self.assertFails(self.gate(head, base=base), "use")


class MapTest(GateCase):
    def test_duplicate_key_fails(self):
        doubled = RELOCATE_MAP.replace('"source"', '"impl": "x", "source"', 1)
        self.assertFails(self.gate(map_text=doubled), "duplicate")

    def test_unknown_field_fails(self):
        extra = json.loads(RELOCATE_MAP)
        extra["skip"] = ["list"]
        self.assertFails(self.gate(map_text=json.dumps(extra)), "map")

    def test_helper_file_outside_the_child_directory_fails(self):
        elsewhere = extraction_map(entry("relocate", "src/store/ladybug/mutate.rs"))
        self.assertFails(self.gate(map_text=elsewhere), "file")

    def test_empty_methods_fails(self):
        self.assertFails(self.gate(map_text=extraction_map({})), "methods")


class CiModeTest(GateCase):
    def setUp(self):
        super().setUp()
        self.repo = self.tmp / "repo"
        self.repo.mkdir()
        write(self.repo, BASE)
        git(self.repo, "init", "-b", "main", ".")
        self.commit("base")
        git(self.repo, "checkout", "-b", "slice")

    def commit(self, message):
        git(self.repo, "add", "-A")
        git(self.repo, "commit", "-m", message)

    def ci(self):
        return run(["ci", "--base-ref", "main", "--root", str(self.repo)])

    def land_on_main(self, files):
        git(self.repo, "checkout", "main")
        write(self.repo, files)
        self.commit("landed")
        git(self.repo, "checkout", "-B", "slice")

    def test_without_a_map_is_a_no_op(self):
        write(self.repo, {SOURCE: BASE[SOURCE].replace("Ok(1)", "Ok(2)")})
        self.commit("edit")
        self.assertPasses(self.ci(), "no store extraction in this change")

    def test_unchanged_map_is_a_no_op(self):
        self.land_on_main({**STAGE_ONE, MAP: RELOCATE_MAP})
        write(self.repo, self.mutate_with("m.ns = '{}'", "m.namespace = '{}'"))
        self.commit("later edit")
        self.assertPasses(self.ci(), "no store extraction in this change")

    def test_added_map_with_a_correct_extraction_passes(self):
        write(self.repo, {**STAGE_ONE, MAP: RELOCATE_MAP})
        self.commit("stage one")
        self.assertPasses(self.ci())

    def test_added_map_with_no_helper_fails(self):
        write(self.repo, {MAP: RELOCATE_MAP})
        self.commit("map first")
        self.assertFails(self.ci(), "relocate")

    def test_changed_map_with_a_correct_next_stage_passes(self):
        self.land_on_main({**STAGE_ONE, MAP: RELOCATE_MAP})
        write(self.repo, {**STAGE_TWO, MAP: BOTH_MAP})
        self.commit("stage two")
        self.assertPasses(self.ci())

    def test_entry_removed_from_the_map_fails(self):
        self.land_on_main({**STAGE_ONE, MAP: RELOCATE_MAP})
        write(self.repo, {**STAGE_TWO, MAP: extraction_map(entry("init", INIT))})
        self.commit("forget relocate")
        self.assertFails(self.ci(), "relocate", "removed")

    def test_deleted_map_fails(self):
        self.land_on_main({**STAGE_ONE, MAP: RELOCATE_MAP})
        write(self.repo, {MAP: None})
        self.commit("drop the map")
        self.assertFails(self.ci(), "deleted")

    def test_renamed_map_fails(self):
        self.land_on_main({**STAGE_ONE, MAP: RELOCATE_MAP})
        git(self.repo, "mv", MAP, MAP.replace("-test-", "-other-"))
        self.commit("rename the map")
        self.assertFails(self.ci(), "deleted")

    def test_two_changed_maps_fail(self):
        write(self.repo, {**STAGE_ONE, MAP: RELOCATE_MAP, MAP.replace("-test-", "-b-"): RELOCATE_MAP})
        self.commit("two maps")
        self.assertFails(self.ci(), "more than one")

    def test_the_committed_tree_is_judged_not_the_worktree(self):
        write(self.repo, {**STAGE_ONE, MAP: RELOCATE_MAP})
        self.commit("stage one")
        write(self.repo, self.mutate_with("m.ns = '{}'", "m.namespace = '{}'"))
        self.assertPasses(self.ci())

    def test_unknown_base_ref_fails(self):
        self.assertFails(run(["ci", "--base-ref", "nowhere", "--root", str(self.repo)]))


if __name__ == "__main__":
    unittest.main()
