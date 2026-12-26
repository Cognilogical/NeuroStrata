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
MAP = "docs/superpowers/plans/2026-12-24-ladybug-m41-extraction-map.json"
OTHER_MAP = "docs/superpowers/plans/2026-12-24-ladybug-other-extraction-map.json"

# The spec's layout table.
LAYOUT = {
    "export": ("export_graph",),
    "relink": ("relink_edges", "rebind_declared_edges"),
    "generation": (
        "begin_generation",
        "publish_generation",
        "publish_generation_cas_versioned",
        "abort_generation",
    ),
    "mutate": ("delete", "relocate"),
    "init": ("init",),
    "upsert": ("upsert",),
}
PINNED = [name for names in LAYOUT.values() for name in names]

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

const LIMIT: usize = 4;

impl Intake for LadybugStore {
    fn intake_now(&self) {}
}

mod vector_store;
"""

TRAITS = (
    "pub trait VectorStore {\n"
    + "".join(f"    async fn {name}(&self);\n" for name in [*PINNED, "list"])
    + "    fn is_dirty(&self) -> bool {\n        false\n    }\n}\n"
)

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


LIST_METHOD = method("async fn list(&self) -> Result<u32>", "{\n        Ok(1)\n    }\n")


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

PLAIN_USES = """\
use crate::store::ladybug::LadybugStore;
use anyhow::Result;
"""


def helper(signature, body, name, visibility="pub(super) "):
    old = signature.split("(")[0].split()[-1]
    renamed = signature.replace(f"fn {old}(", f"fn {name}(", 1)
    return method(visibility + renamed, body)


def plain_signature(name):
    return f"async fn {name}(&self, namespace: &str) -> Result<()>"


def plain_body(name):
    return f'{{\n        let _ = ("{name}", namespace);\n        Ok(())\n    }}\n'


SIGNATURES = {name: plain_signature(name) for name in PINNED}
BODIES = {name: plain_body(name) for name in PINNED}
DOCS = {name: "" for name in PINNED}
SIGNATURES.update(init=INIT_SIG, relocate=RELOCATE_SIG)
BODIES.update(init=INIT_BODY, relocate=RELOCATE_BODY)
DOCS.update(init="    /// Prepare the schema.\n", relocate="    /// Move one row.\n")
PARAMETERS = {name: "namespace" for name in PINNED}
PARAMETERS["relocate"] = "id, from, to"


def original(name):
    return method(SIGNATURES[name], BODIES[name], DOCS[name])


def delegation(name):
    call = f"{{\n        self.{name}_body({PARAMETERS[name]}).await\n    }}\n"
    return method(SIGNATURES[name], call, DOCS[name])


RELOCATE_DELEGATION = delegation("relocate")
RELOCATE_HELPER = helper(RELOCATE_SIG, RELOCATE_BODY, "relocate_body")


def child_path(stem):
    return f"src/store/ladybug/vector_store/{stem}.rs"


def extracted(*names):
    """The source and child files after extracting *names*."""
    mods = [stem for stem, members in LAYOUT.items() if set(members) & set(names)]
    methods = [delegation(n) if n in names else original(n) for n in PINNED]
    files = {SOURCE: source(mods, *methods, LIST_METHOD)}
    for stem in mods:
        members = [n for n in LAYOUT[stem] if n in names]
        uses = MUTATE_USES if "relocate" in members else PLAIN_USES
        helpers = [helper(SIGNATURES[n], BODIES[n], f"{n}_body") for n in members]
        files[child_path(stem)] = child(uses, *helpers)
    return files


def entry(name, stem=None):
    stem = stem or next(s for s, members in LAYOUT.items() if name in members)
    return {name: {"helper": f"{name}_body", "file": child_path(stem)}}


def extraction_map(methods):
    return json.dumps(
        {"source": SOURCE, "impl": "VectorStore for LadybugStore", "methods": methods},
        indent=2,
    )


def map_of(*names):
    methods = {}
    for name in names:
        methods.update(entry(name))
    return extraction_map(methods)


RELOCATE_MAP = map_of("relocate")
BOTH_MAP = map_of("relocate", "init")
FULL_MAP = map_of(*PINNED)

BASE = {
    "src/store/ladybug.rs": ROOT,
    "src/store/ladybug/tests.rs": "#[test]\nfn inner() {}\n",
    "src/traits.rs": TRAITS,
    "tests/smoke.rs": "#[test]\nfn smoke() {}\n",
    SOURCE: source([], *[original(n) for n in PINNED], LIST_METHOD),
}

STAGE_ONE = extracted("relocate")
STAGE_TWO = extracted("relocate", "init")
FULL = extracted(*PINNED)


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

    def gate(self, head=None, map_text=RELOCATE_MAP, base=None, partial=True, stage=None):
        """`verify` over a base tree and a head tree that overlays it."""
        base_files = {**BASE, **(base or {})}
        head_files = {**base_files, **(STAGE_ONE if stage is None else stage), **(head or {})}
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
                *(["--partial"] if partial else []),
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
        methods = [delegation if n == "relocate" else original(n) for n in PINNED]
        return source(["mutate"], *methods, list_method, **kwargs)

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

    def test_cumulative_stage_over_the_original_base_passes(self):
        self.assertPasses(self.gate(map_text=BOTH_MAP, stage=STAGE_TWO))

    def test_all_eleven_pass_without_partial(self):
        self.assertPasses(self.gate(map_text=FULL_MAP, stage=FULL, partial=False), "11 listed")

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

    def test_added_comment_fails(self):
        self.assertFails(
            self.gate(self.mutate_with("        Ok((", "        // new\n        Ok((")), "body"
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
        dropped = self.source_with(list_method="")
        self.assertFails(self.gate({SOURCE: dropped}), "list", "removed")

    def test_partial_map_without_partial_fails(self):
        self.assertFails(self.gate(partial=False), "all eleven", "upsert")

    def test_unknown_method_fails(self):
        both = extraction_map({**entry("relocate"), **entry("list", "mutate")})
        self.assertFails(self.gate(map_text=both), "list", "layout")

    def test_wrong_target_file_fails(self):
        moved = extraction_map(entry("relocate", "init"))
        self.assertFails(self.gate(map_text=moved), "relocate", "mutate.rs")

    def test_parent_stage_as_base_fails(self):
        self.assertFails(
            self.gate(map_text=BOTH_MAP, base=STAGE_ONE, stage=STAGE_TWO), "pre-M4.1"
        )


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

    def test_helper_reusing_another_trait_impl_method_name_fails(self):
        self.assertFails(self.renamed("intake_now"), "intake_now", "already")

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

    def test_changed_const_fails(self):
        changed = ROOT.replace("usize = 4", "usize = 5")
        self.assertFails(self.gate({"src/store/ladybug.rs": changed}), "LIMIT")

    def test_changed_other_impl_fails(self):
        changed = ROOT.replace("fn check(&self) {}", "fn check(&self) { loop {} }")
        self.assertFails(self.gate({"src/store/ladybug.rs": changed}), "LadybugStore")

    def test_comment_change_in_store_tests_fails(self):
        changed = "// weakened\n#[test]\nfn inner() {}\n"
        self.assertFails(
            self.gate({"src/store/ladybug/tests.rs": changed}), "src/store/ladybug/tests.rs"
        )

    def test_second_impl_in_a_child_file_fails(self):
        second = STAGE_ONE[MUTATE] + "\nimpl LadybugStore {}\n"
        self.assertFails(self.gate({MUTATE: second}), "one", "impl")

    def test_local_const_in_a_child_file_fails(self):
        shadow = STAGE_ONE[MUTATE] + "\nconst LIMIT: usize = 9;\n"
        self.assertFails(self.gate({MUTATE: shadow}), "LIMIT")

    def test_module_in_a_child_file_fails(self):
        nested = STAGE_ONE[MUTATE] + "\nmod escape {}\n"
        self.assertFails(self.gate({MUTATE: nested}), "escape")

    def test_gated_super_import_in_a_child_file_fails(self):
        relative = self.mutate_with(
            "use crate::store::ladybug::pause_if_armed;", "use super::super::pause_if_armed;"
        )
        self.assertFails(self.gate(relative), "use")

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
        elsewhere = RELOCATE_MAP.replace("vector_store/mutate.rs", "mutate.rs")
        self.assertFails(self.gate(map_text=elsewhere), "file")

    def test_empty_methods_fails(self):
        self.assertFails(self.gate(map_text=extraction_map({})), "methods")


class OutsideTheStoreTest(GateCase):
    def test_changed_source_outside_the_store_fails(self):
        self.assertFails(
            self.gate({"src/traits.rs": TRAITS + "// later\n"}), "src/traits.rs", "outside the store"
        )

    def test_changed_manifest_fails(self):
        self.assertFails(self.gate({"Cargo.toml": "[package]\n"}), "Cargo.toml")

    def test_helper_not_named_after_its_method_fails(self):
        head = self.mutate_with("fn relocate_body(", "fn clone(")
        head.update(self.delegation_with("self.relocate_body", "self.clone"))
        renamed = extraction_map({"relocate": {"helper": "clone", "file": MUTATE}})
        self.assertFails(self.gate(head, renamed), "relocate_body")

    def test_trait_with_two_generics_is_still_read(self):
        clash = TRAITS + "trait Two<T, U> {\n    fn relocate_body(&self);\n}\n"
        self.assertFails(
            self.gate(base={"src/traits.rs": clash}), "relocate_body", "already"
        )

    def test_removing_a_use_that_is_still_named_fails(self):
        changed = self.source_with()
        self.assertIn("use anyhow::Result;\n", changed)
        self.assertFails(
            self.gate({SOURCE: changed.replace("use anyhow::Result;\n", "")}), "removed use"
        )


    def test_removing_a_use_only_written_as_a_full_path_passes(self):
        full = LIST_METHOD.replace("Ok(1)", "std::sync::Arc::new(1);\n        Ok(1)")
        head = self.source_with(list_method=full)
        base = source([], *[original(n) for n in PINNED], full, uses=USES + "use std::sync::Arc;\n")
        self.assertPasses(self.gate({SOURCE: head}, base={SOURCE: base}))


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
        self.land_on_main({**FULL, MAP: FULL_MAP})
        write(self.repo, {MUTATE: FULL[MUTATE].replace("m.ns = '{}'", "m.namespace = '{}'")})
        self.commit("later edit")
        self.assertPasses(self.ci(), "no store extraction in this change")

    def test_new_child_file_without_a_map_fails(self):
        write(self.repo, FULL)
        self.commit("no map")
        self.assertFails(self.ci(), "no extraction map")

    def test_map_under_a_name_the_pattern_misses_fails(self):
        write(self.repo, {**FULL, "docs/superpowers/plans/m41-map.json": FULL_MAP})
        self.commit("renamed map")
        self.assertFails(self.ci(), "no extraction map")

    def test_all_eleven_extracted_passes(self):
        write(self.repo, {**FULL, MAP: FULL_MAP})
        self.commit("all stages")
        self.assertPasses(self.ci())

    def test_partial_map_fails(self):
        write(self.repo, {**STAGE_ONE, MAP: RELOCATE_MAP})
        self.commit("one stage")
        self.assertFails(self.ci(), "all eleven")

    def test_added_map_with_no_helper_fails(self):
        write(self.repo, {MAP: FULL_MAP})
        self.commit("map first")
        self.assertFails(self.ci(), "relocate_body does not exist")

    def test_map_already_at_the_base_fails(self):
        self.land_on_main({**STAGE_ONE, MAP: RELOCATE_MAP})
        write(self.repo, {**FULL, MAP: FULL_MAP})
        self.commit("rest")
        self.assertFails(self.ci(), "pre-M4.1")

    def test_map_under_another_name_fails(self):
        write(self.repo, {**FULL, OTHER_MAP: FULL_MAP})
        self.commit("misnamed")
        self.assertFails(self.ci(), "m41-extraction-map.json")

    def test_deleted_map_fails(self):
        self.land_on_main({**STAGE_ONE, MAP: RELOCATE_MAP})
        write(self.repo, {MAP: None})
        self.commit("drop the map")
        self.assertFails(self.ci(), "deleted")

    def test_renamed_map_fails(self):
        self.land_on_main({**STAGE_ONE, MAP: RELOCATE_MAP})
        git(self.repo, "mv", MAP, OTHER_MAP)
        self.commit("rename the map")
        self.assertFails(self.ci(), "deleted")

    def test_two_changed_maps_fail(self):
        write(self.repo, {**FULL, MAP: FULL_MAP, OTHER_MAP: FULL_MAP})
        self.commit("two maps")
        self.assertFails(self.ci(), "more than one")

    def test_the_committed_tree_is_judged_not_the_worktree(self):
        write(self.repo, {**FULL, MAP: FULL_MAP})
        self.commit("all stages")
        write(self.repo, {MUTATE: FULL[MUTATE].replace("m.ns = '{}'", "m.namespace = '{}'")})
        self.assertPasses(self.ci())

    def test_unknown_base_ref_fails(self):
        self.assertFails(run(["ci", "--base-ref", "nowhere", "--root", str(self.repo)]))


if __name__ == "__main__":
    unittest.main()
