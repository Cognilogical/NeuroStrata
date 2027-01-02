#!/usr/bin/env python3
"""Guard tests for Linux release-floor workflow wiring."""
import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
WORKFLOWS = ROOT / ".github" / "workflows"


def job_block(text, job):
    match = re.search(
        rf"^  {re.escape(job)}:\n(.*?)(?=^  [a-z][a-z0-9-]*:\n|\Z)",
        text,
        re.MULTILINE | re.DOTALL,
    )
    if not match:
        raise AssertionError(f"job {job} not found")
    return match.group(0)


class ReleaseLinuxFloorWorkflowTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.release = (WORKFLOWS / "release.yml").read_text()
        cls.nightly = (WORKFLOWS / "nightly.yml").read_text()
        cls.ci = (WORKFLOWS / "ci.yml").read_text()
        cls.release_build = job_block(cls.release, "build")
        cls.nightly_build = job_block(cls.nightly, "build")
        cls.release_release = job_block(cls.release, "release")
        cls.nightly_publish = job_block(cls.nightly, "publish")
        cls.release_verify = job_block(cls.release, "verify")

    def test_release_build_pins_24_04_and_runs_elf_gate(self):
        self.assertIn("os: ubuntu-24.04\n", self.release_build)
        self.assertIn("os: ubuntu-24.04-arm\n", self.release_build)
        self.assertNotIn("os: ubuntu-latest\n", self.release_build)
        self.assertIn(".release-tools/scripts/check-linux-elf-floor.py", self.release_build)
        self.assertIn("ref: ${{ github.workflow_sha }}", self.release_build)
        self.assertIn("runs-on: ubuntu-24.04\n", self.release_verify)

    def test_nightly_build_pins_24_04_and_runs_elf_gate(self):
        self.assertIn("os: ubuntu-24.04\n", self.nightly_build)
        self.assertNotIn("os: ubuntu-latest\n", self.nightly_build)
        self.assertIn("scripts/check-linux-elf-floor.py", self.nightly_build)

    def test_both_linux_builds_run_podman_container_matrix(self):
        images = (
            "docker.io/library/ubuntu:24.04",
            "docker.io/library/debian:13",
            "docker.io/rockylinux/rockylinux:10",
        )
        for label, block in (
            ("release", self.release_build),
            ("nightly", self.nightly_build),
        ):
            with self.subTest(workflow=label):
                self.assertIn("podman --version", block)
                self.assertIn("podman run --rm --network none", block)
                for image in images:
                    self.assertIn(image, block)
                self.assertIn('expected="$(sed -n ', block)
                self.assertIn('[ "$reported" != "$expected" ]', block)

    def test_release_dry_run_inputs_and_publish_guards(self):
        self.assertIn("dry_run:", self.release)
        self.assertIn("dry_run cannot be combined with tag", self.release)
        self.assertIn("tag is required when dry_run is false", self.release)
        self.assertEqual(
            self.release.count(
                "ref: ${{ inputs.dry_run && github.sha || inputs.tag || github.ref_name }}"
            ),
            3,
        )
        self.assertIn("if: ${{ !inputs.dry_run }}", self.release_verify)
        self.assertIn("if: ${{ !inputs.dry_run &&", self.release_release)
        self.assertIn("github.event_name == 'push'", self.release_release)
        self.assertIn("github.ref == 'refs/heads/main'", self.release_release)

    def test_release_publishes_a_rebuild_dispatched_from_its_own_tag(self):
        guard = (
            "if: ${{ !inputs.dry_run && (github.event_name == 'push' || "
            "github.ref == 'refs/heads/main' || "
            "github.ref == format('refs/tags/{0}', inputs.tag)) }}\n"
        )
        self.assertIn(guard, self.release_release)

    def test_release_publish_is_serialized_per_tag(self):
        self.assertIn(
            "    concurrency:\n"
            "      group: release-publish-${{ inputs.tag || github.ref_name }}\n"
            "      cancel-in-progress: false\n",
            self.release_release,
        )

    def test_release_checker_checkout_is_linux_only(self):
        self.assertRegex(
            self.release_build,
            r"- name: Checkout release floor checker\n        if: runner\.os == 'Linux'\n",
        )

    def test_nightly_dry_run_and_main_only_publish_guard(self):
        self.assertIn("dry_run:", self.nightly)
        self.assertIn("if: ${{ !inputs.dry_run && github.ref == 'refs/heads/main' }}", self.nightly_publish)
        self.assertIn("group: nightly-${{ github.ref }}-${{ inputs.dry_run && 'dry' || 'live' }}", self.nightly)

    def test_ci_scripts_job_runs_self_tests(self):
        scripts = job_block(self.ci, "scripts")
        self.assertIn("python3 -I scripts/test_check_linux_elf_floor.py", scripts)
        self.assertIn("python3 -I scripts/test_release_linux_floor.py", scripts)


if __name__ == "__main__":
    unittest.main()
