"""FATE 结果必须能区分原生辅助程序、混合调用、缺失报告及真正通过的 CLI。"""
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
import fate


class FateTests(unittest.TestCase):
    def test_dispatch(self):
        for events, expected in [
            (set(), "native"), ({"native"}, "native"), ({"api"}, "api"),
            ({"cli", "api"}, "cli_api"), ({"cli", "api", "native"}, "mixed"),
            ({"cli", "native"}, "mixed"), ({"api", "native"}, "mixed")
        ]:
            kind = fate.classify(events)
            self.assertEqual(kind, expected)
            self.assertEqual(fate.passed(0, {"fate-a": ["internal", kind, "pass"]}, True),
                             bool(events) and "native" not in events)

    def test_public_client_never_falls_back(self):
        # 客户端自身能返回成功，但故意缺少 .o 文件。启用重链接时必须拒绝执行。
        with tempfile.TemporaryDirectory() as root:
            build = Path(root) / "original"
            src = build / "libavutil/tests/frame"
            src.parent.mkdir(parents=True)
            src.write_text("#!/bin/sh\necho original > fallback\n")
            src.chmod(0o755)
            build.joinpath("tests").mkdir()
            work = fate.prepare(build, Path(root) / "run", None, None).resolve()
            (work / "candidate").mkdir()
            cmd = ["sh", "dispatch.sh", "fate-frame", str(work / "libavutil/tests/frame")]
            disabled = dict(os.environ, FFRS_FATE_API="no")
            subprocess.run(cmd, cwd=work, env=disabled, check=True)
            marker = work / "fallback"
            self.assertEqual(marker.read_text(), "original\n")
            marker.unlink()
            enabled = dict(os.environ, FFRS_FATE_API="yes")
            result = subprocess.run(cmd, cwd=work, env=enabled, capture_output=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertFalse(marker.exists())
            self.assertEqual((work / "calls/fate-frame").read_text().splitlines(), ["native", "api"])

    def test_acceptance(self):
        cases = {"fate-a": ["external", "cli", "pass"]}
        self.assertTrue(fate.passed(0, cases, True))
        self.assertFalse(fate.passed(2, cases, True))
        self.assertFalse(fate.passed(0, {}, True))
        for kind in ("native", "mixed"):
            cases["fate-b"] = ["internal", kind, "pass"]
            self.assertTrue(fate.passed(0, cases, False))
            self.assertFalse(fate.passed(0, cases, True))
        for kind, result in [("cli", "fail"), ("unknown", "not_run")]:
            cases["fate-b"] = ["internal", kind, result]
            for candidate in (True, False):
                self.assertFalse(fate.passed(0, cases, candidate))

    def test_environment(self):
        with patch.dict("os.environ", {"MAKEFLAGS": "GEN=yes", "IGNORE_TESTS": "all",
                                       "FFMPEG_RS_NETWORK": "1", "TARGET_EXEC": "true"}):
            env = fate.environment()
            for key in ("MAKEFLAGS", "IGNORE_TESTS", "TARGET_EXEC"):
                self.assertNotIn(key, env)
            self.assertEqual(env["FFMPEG_RS_NETWORK"], "0")

    def test_deterministic_order(self):
        cases = {"fate-b": ["external", "unknown", "not_run"],
                 "fate-a": ["internal", "mixed", "fail"]}
        self.assertEqual(fate.report(cases),
                         "target\tsource\tprogram\tresult\n"
                         "fate-a\tinternal\tmixed\tfail\n"
                         "fate-b\texternal\tunknown\tnot_run\n")


if __name__ == "__main__":
    unittest.main()
