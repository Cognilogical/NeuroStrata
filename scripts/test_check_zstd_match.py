#!/usr/bin/env python3
"""Self-test for scripts/check-zstd-match.py on fixture crate trees."""

import pathlib
import subprocess
import sys
import tempfile
import unittest

CHECK = pathlib.Path(__file__).resolve().parent / "check-zstd-match.py"


def header(major: int, minor: int, release: int) -> str:
    return (
        f"#define ZSTD_VERSION_MAJOR    {major}\n"
        f"#define ZSTD_VERSION_MINOR    {minor}\n"
        f"#define ZSTD_VERSION_RELEASE  {release}\n"
    )


class CheckZstdMatchTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = pathlib.Path(self.tmp.name)
        self.lbug = self.root / "lbug"
        self.zsys = self.root / "zstd-sys"
        self.repo = self.root / "repo"
        self.write(self.lbug / "Cargo.toml", '[package]\nname = "lbug"\nversion = "0.24.1"\n\n[dependencies]\nversion_check = "0.9"\n')
        self.cargo_config('{ value = "0.24.1", force = true }')
        self.write(self.repo / ".github/workflows/ci.yml", "jobs:\n  build:\n    steps:\n      - run: cargo build --locked\n")

    def tearDown(self):
        self.tmp.cleanup()

    def write(self, path: pathlib.Path, text: str):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")

    def lbug_versions(self, zstd: str):
        self.write(
            self.lbug / "lbug-src/third_party/versions.txt",
            f"lz4=1.10.0\nzstd={zstd}\nre2=2024\n",
        )

    def cargo_config(self, entry: str):
        self.write(self.repo / ".cargo/config.toml", f"[build]\njobs = 2\n\n[env]\nLBUG_VERSION = {entry}\n")

    def zstd_sys(self, major, minor, release):
        self.write(self.zsys / "zstd/lib/zstd.h", header(major, minor, release))

    def run_check(self):
        return subprocess.run(
            [sys.executable, "-I", str(CHECK), "--root", str(self.repo), "--lbug-dir", str(self.lbug), "--zstd-sys-dir", str(self.zsys)],
            capture_output=True,
            text=True,
        )

    def test_matching_versions_pass(self):
        self.lbug_versions("1.5.7")
        self.zstd_sys(1, 5, 7)
        r = self.run_check()
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn("1.5.7", r.stdout)

    def test_newer_zstd_sys_fails(self):
        self.lbug_versions("1.5.7")
        self.zstd_sys(1, 6, 0)
        r = self.run_check()
        self.assertEqual(r.returncode, 1)
        self.assertIn("lbug bundles zstd 1.5.7 but zstd-sys builds zstd 1.6.0", r.stdout)

    def test_newer_lbug_bundle_fails(self):
        self.lbug_versions("1.6.0")
        self.zstd_sys(1, 5, 7)
        self.assertEqual(self.run_check().returncode, 1)

    def test_lbug_header_is_the_fallback(self):
        self.write(self.lbug / "lbug-src/third_party/zstd/include/zstd.h", header(1, 5, 7))
        self.zstd_sys(1, 5, 7)
        self.assertEqual(self.run_check().returncode, 0)

    def test_manifest_and_header_must_agree(self):
        self.lbug_versions("1.5.7")
        self.write(self.lbug / "lbug-src/third_party/zstd/include/zstd.h", header(1, 6, 0))
        self.zstd_sys(1, 5, 7)
        r = self.run_check()
        self.assertEqual(r.returncode, 1)
        self.assertIn("versions.txt says zstd 1.5.7 but its zstd.h says 1.6.0", r.stdout)

    def test_engine_pin_must_match_the_locked_lbug(self):
        self.lbug_versions("1.5.7")
        self.zstd_sys(1, 5, 7)
        self.cargo_config('{ value = "0.25.0", force = true }')
        r = self.run_check()
        self.assertEqual(r.returncode, 1)
        self.assertIn("pins the engine to lbug 0.25.0, but Cargo.lock has lbug 0.24.1", r.stdout)

    def test_engine_pin_must_be_forced(self):
        self.lbug_versions("1.5.7")
        self.zstd_sys(1, 5, 7)
        for entry in ['"0.24.1"', '{ value = "0.24.1" }']:
            self.cargo_config(entry)
            r = self.run_check()
            self.assertEqual(r.returncode, 1, entry)
            self.assertIn("force = true", r.stdout)

    def test_missing_cargo_config_fails(self):
        self.lbug_versions("1.5.7")
        self.zstd_sys(1, 5, 7)
        (self.repo / ".cargo/config.toml").unlink()
        self.assertEqual(self.run_check().returncode, 1)

    def test_a_precompiled_run_id_fails(self):
        self.lbug_versions("1.5.7")
        self.zstd_sys(1, 5, 7)
        self.write(self.repo / ".github/workflows/ci.yml", "env:\n  LBUG_VERSION: '0.24.1'\n  LBUG_PRECOMPILED_RUN_ID: '123'\n")
        r = self.run_check()
        self.assertEqual(r.returncode, 1)
        self.assertIn("LBUG_PRECOMPILED_RUN_ID", r.stdout)

    def test_spaced_define_header_is_read(self):
        self.lbug_versions("1.5.7")
        self.write(
            self.lbug / "lbug-src/third_party/zstd/include/zstd.h",
            "#  define ZSTD_VERSION_MAJOR 1\n# define ZSTD_VERSION_MINOR 6\n#define ZSTD_VERSION_RELEASE 0\n",
        )
        self.zstd_sys(1, 5, 7)
        self.assertIn("its zstd.h says 1.6.0", self.run_check().stdout)

    def test_a_version_expression_is_not_a_version(self):
        self.lbug_versions("1.5.7")
        self.zstd_sys(1, 5, 7)
        self.write(
            self.zsys / "zstd/lib/zstd.h",
            "#define ZSTD_VERSION_MAJOR 1\n#define ZSTD_VERSION_MINOR 5 /* minor */\n#define ZSTD_VERSION_RELEASE 7+1\n",
        )
        r = self.run_check()
        self.assertEqual(r.returncode, 1)
        self.assertIn("cannot read the zstd version zstd-sys builds", r.stdout)
        self.write(self.zsys / "zstd/lib/zstd.h", "#define ZSTD_VERSION_MAJOR 1\n#define ZSTD_VERSION_MINOR 5\n#define ZSTD_VERSION_RELEASE 7 /* base */ + 1\n")
        self.assertIn("cannot read the zstd version zstd-sys builds", self.run_check().stdout)
        self.write(self.zsys / "zstd/lib/zstd.h", "#define ZSTD_VERSION_MAJOR 1\n#define ZSTD_VERSION_MINOR 5\n#define ZSTD_VERSION_RELEASE 7 /* a */ + 1 /* b */\n")
        self.assertIn("cannot read the zstd version zstd-sys builds", self.run_check().stdout)
        self.write(self.zsys / "zstd/lib/zstd.h", "#define ZSTD_VERSION_MAJOR 1\n#define ZSTD_VERSION_MINOR 5\n#define ZSTD_VERSION_RELEASE 8\n/*\n#define ZSTD_VERSION_RELEASE 7\n*/\n")
        self.assertIn("builds zstd 1.5.8", self.run_check().stdout, "a commented-out define is ignored")
        self.write(self.zsys / "zstd/lib/zstd.h", "#define ZSTD_VERSION_MAJOR 1\n#define ZSTD_VERSION_MINOR 5\n#define ZSTD_VERSION_RELEASE 8 // /*\n#define ZSTD_VERSION_RELEASE 7\n// */\n")
        self.assertIn("cannot read the zstd version zstd-sys builds", self.run_check().stdout, "a define given twice is refused")
        self.write(self.zsys / "zstd/lib/zstd.h", "#define ZSTD_VERSION_MAJOR 1 /* a */ // b\n#define ZSTD_VERSION_MINOR 5\n#define ZSTD_VERSION_RELEASE 7\n")
        self.assertEqual(self.run_check().returncode, 0, "comments alone are fine")

    def test_unparseable_present_header_fails(self):
        self.lbug_versions("1.5.7")
        self.write(self.lbug / "lbug-src/third_party/zstd/include/zstd.h", "/* no version defines */\n")
        self.zstd_sys(1, 5, 7)
        r = self.run_check()
        self.assertEqual(r.returncode, 1)
        self.assertIn("no ZSTD_VERSION defines", r.stdout)

    def test_a_run_id_in_cargo_config_fails(self):
        self.lbug_versions("1.5.7")
        self.zstd_sys(1, 5, 7)
        self.write(
            self.repo / ".cargo/config.toml",
            '[env]\nLBUG_VERSION = { value = "0.24.1", force = true }\nLBUG_PRECOMPILED_RUN_ID = "123"\n',
        )
        r = self.run_check()
        self.assertEqual(r.returncode, 1)
        self.assertIn("config.toml sets LBUG_PRECOMPILED_RUN_ID", r.stdout)

    def test_any_engine_variable_outside_the_config_fails(self):
        self.lbug_versions("1.5.7")
        self.zstd_sys(1, 5, 7)
        cases = {
            ".github/workflows/w.yml": [
                "    env:\n      LBUG_VERSION: '0.24.1'\n",
                "    env: {LBUG_VERSION: '0.25.0'}\n",
                "    env:\n      lbug_version: '0.25.0'\n",
                "      - run: cargo build --config 'env.LBUG_VERSION={value=\"0.25.0\",force=true}'\n",
                "      - run: cargo build --config env.LBUG_VERSION.value=0.25.0 --config env.LBUG_VERSION.force=true\n",
                "      - run: echo 'a#b'; export LBUG_PRECOMPILED_RUN_ID=1\n",
                "      LBUG_SOURCE_DIR: /src/lbug\n",
                "      LBUG_GITHUB_REPOSITORY: someone/fork\n",
            ],
            "scripts/build.sh": ["export LBUG_LIBRARY_DIR=/opt/lbug\n", "LBUG_VERSION=0.25.0 cargo build\n"],
            "scripts/build.ps1": [
                "$env:LBUG_PRECOMPILED_RUN_ID = '1'\n",
                "Set-Item Env:LBUG_VERSION '0.25.0'\n",
                "[Environment]::SetEnvironmentVariable('LBUG_VERSION', '0.25.0')\n",
            ],
        }
        for rel, texts in cases.items():
            for text in texts:
                self.write(self.repo / rel, text)
                r = self.run_check()
                self.assertEqual(r.returncode, 1, text)
                self.assertIn(pathlib.Path(rel).name, r.stdout)
                (self.repo / rel).unlink()

    def test_quoting_cannot_hide_an_override(self):
        self.lbug_versions("1.5.7")
        self.zstd_sys(1, 5, 7)
        for text in [
            '      - run: echo "a\\"#"; export LBUG_VERSION=0.25.0\n',
            "      - run: echo 'it''s #'; $env:LBUG_VERSION = '0.25.0'\n",
            '      - run: echo "`"#"; $env:LBUG_VERSION = "0.25.0"\n',
        ]:
            self.write(self.repo / ".github/workflows/w.yml", text)
            self.assertEqual(self.run_check().returncode, 1, text)

    def test_a_system_zstd_is_rejected(self):
        self.lbug_versions("1.5.7")
        self.zstd_sys(1, 5, 7)
        self.write(self.repo / ".github/workflows/w.yml", "    env:\n      ZSTD_SYS_USE_PKG_CONFIG: '1'\n")
        self.assertEqual(self.run_check().returncode, 1)
        (self.repo / ".github/workflows/w.yml").unlink()
        self.write(
            self.repo / ".cargo/config.toml",
            '[env]\nLBUG_VERSION = { value = "0.24.1", force = true }\nZSTD_SYS_USE_PKG_CONFIG = "1"\n',
        )
        self.assertEqual(self.run_check().returncode, 1)

    def test_non_vendored_zstd_sys_features(self):
        self.lbug_versions("1.5.7")
        self.zstd_sys(1, 5, 7)
        def run(features):
            return subprocess.run(
                [sys.executable, "-I", str(CHECK), "--root", str(self.repo), "--lbug-dir", str(self.lbug),
                 "--zstd-sys-dir", str(self.zsys), "--zstd-sys-features", features],
                capture_output=True, text=True,
            ).returncode
        self.assertEqual(run("legacy,zdict_builder"), 0)
        self.assertEqual(run("legacy,pkg-config"), 1)
        self.assertEqual(run("rust-backend"), 1)
        self.assertEqual(run("pkg-config,vendored"), 0, "vendored wins over pkg-config")

    def test_a_name_inside_an_escaped_newline_counts(self):
        self.lbug_versions("1.5.7")
        self.zstd_sys(1, 5, 7)
        self.write(
            self.repo / ".github/workflows/w.yml",
            "      - run: printf 'OTHER=1\\nZSTD_SYS_USE_PKG_CONFIG=1\\n' >> \"$GITHUB_ENV\"\n",
        )
        self.assertEqual(self.run_check().returncode, 1)

    def test_features_come_from_windows_metadata(self):
        import importlib.util
        spec = importlib.util.spec_from_file_location("check_zstd_match", CHECK)
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        cmd = " ".join(mod.CARGO_METADATA)
        self.assertIn("--filter-platform x86_64-pc-windows-msvc", cmd)
        self.assertIn("--locked", cmd)
        meta = {
            "packages": [
                {"name": "zstd-sys", "id": "registry+zstd-sys@2.1.3"},
                {"name": "lbug", "id": "registry+lbug@0.24.1"},
            ],
            "resolve": {"nodes": [
                {"id": "registry+zstd-sys@2.1.3", "features": ["legacy", "pkg-config"]},
                {"id": "registry+lbug@0.24.1", "features": ["vendored"]},
            ]},
        }
        self.assertEqual(mod.zstd_sys_features(meta), {"legacy", "pkg-config"})

    def test_a_lowercase_or_duplicate_config_key_fails(self):
        self.lbug_versions("1.5.7")
        self.zstd_sys(1, 5, 7)
        for extra in ['lbug_precompiled_run_id = "1"', 'lbug_version = "0.25.0"']:
            self.write(
                self.repo / ".cargo/config.toml",
                f'[env]\nLBUG_VERSION = {{ value = "0.24.1", force = true }}\n{extra}\n',
            )
            self.assertEqual(self.run_check().returncode, 1, extra)

    def test_a_mention_in_a_comment_also_fails(self):
        self.lbug_versions("1.5.7")
        self.zstd_sys(1, 5, 7)
        self.write(self.repo / ".github/workflows/ci.yml", "      - run: cargo build  # LBUG_VERSION comes from .cargo/config.toml\n")
        self.assertEqual(self.run_check().returncode, 1)

    def test_failure_names_the_full_repin_order(self):
        self.lbug_versions("1.5.7")
        self.zstd_sys(1, 6, 0)
        out = self.run_check().stdout
        self.assertIn("cargo update -p zstd --precise", out)
        self.assertIn("cargo update -p zstd-safe --precise", out)
        self.assertIn("cargo update -p zstd-sys --precise <v>+zstd.1.5.7", out)

    def test_unreadable_versions_fail(self):
        # lbug holds only its Cargo.toml: no versions.txt, no zstd.h
        self.zstd_sys(1, 5, 7)
        r = self.run_check()
        self.assertEqual(r.returncode, 1)
        self.assertIn("cannot read the zstd version lbug bundles", r.stdout)

        self.lbug_versions("1.5.7")
        (self.zsys / "zstd/lib/zstd.h").unlink()
        r = self.run_check()
        self.assertEqual(r.returncode, 1)
        self.assertIn("cannot read the zstd version zstd-sys builds", r.stdout)


if __name__ == "__main__":
    unittest.main()
