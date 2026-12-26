"""Test the result checks without running modules, browsers or network services."""

import contextlib
import io
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import check_all
import check_sdk
import common


class Checks(unittest.TestCase):
    def test_comparison_programs_have_distinct_output_names(self):
        # Cargo links each example into a directory shared by all crates.
        # A later build must not replace an unrelated comparison program.
        paths = list((common.ROOT / "crates").glob("*/examples/*.rs"))
        self.assertEqual(len(paths), len({p.stem for p in paths}), paths)

    def test_random_graphs_do_not_depend_on_set_iteration_order(self):
        generate = """
import json, random
from common import random_graph
rng = random.Random(11)
for _ in range(100):
    print(json.dumps(random_graph(rng)))
"""
        def graphs(seed):
            return subprocess.check_output(
                [sys.executable, "-B", "-c", generate], cwd=Path(__file__).resolve().parent,
                env={**os.environ, "PYTHONHASHSEED": str(seed)})

        self.assertEqual(graphs(0), graphs(1))

    def test_skips_among_successes_are_reported(self):
        for output, status in [
            ("SKIPPED no namespace\n", "skipped"),
            ("ok  other checks\nSKIPPED no browser\n", "partial"),
            ("SKIPPED no service manager\nok  process workers\n", "partial"),
        ]:
            result = subprocess.CompletedProcess([], 0, output, "")
            with patch.object(subprocess, "run", return_value=result), \
                    contextlib.redirect_stdout(io.StringIO()) as printed:
                self.assertTrue(check_all.run("example", []))
            self.assertIn(status, printed.getvalue())
            self.assertIn("SKIPPED", printed.getvalue())

    def test_a_skip_does_not_mask_a_failure(self):
        result = subprocess.CompletedProcess([], 1, "SKIPPED browser\nfailed\n", "")
        with patch.object(subprocess, "run", return_value=result), \
                contextlib.redirect_stdout(io.StringIO()) as printed:
            self.assertFalse(check_all.run("example", []))
        self.assertIn("FAILED", printed.getvalue())

    def test_case_names_and_exit_status_must_agree(self):
        def accepted(*cases, code=0):
            result = subprocess.CompletedProcess([], code, json.dumps(cases), "")
            with contextlib.redirect_stdout(io.StringIO()):
                return check_sdk.check_result(Path("module"), result, ["one", "two"])
        one, two = ({"case": name, "passed": True} for name in ("one", "two"))
        self.assertTrue(accepted(two, one))
        self.assertFalse(accepted())
        self.assertFalse(accepted(one))
        self.assertFalse(accepted(one, one))
        self.assertFalse(accepted(one, two, two))
        self.assertFalse(accepted(one, two, code=1))
        self.assertFalse(accepted(one, {**two, "passed": False}))
        self.assertFalse(accepted(one, {**two, "passed": "false"}))

    def test_existing_services_directory_is_preserved(self):
        with tempfile.TemporaryDirectory() as directory:
            parent = Path(directory) / "dolly-services"
            parent.mkdir()

            def location(path):
                return parent if path.endswith("/dolly-services") else Path(path)

            with patch.object(common, "Path", side_effect=location):
                with common.service_directory() as first, common.service_directory() as second:
                    self.assertNotEqual(first, second)
                    self.assertEqual(first.parent, parent)
                self.assertEqual(list(parent.iterdir()), [])


if __name__ == "__main__":
    unittest.main()
