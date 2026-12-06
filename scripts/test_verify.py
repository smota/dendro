"""Exercise verification isolation and cleanup through real child processes."""
import json
import os
from pathlib import Path
import subprocess
import sys
import unittest


class VerifyIsolation(unittest.TestCase):
    def test_success_and_failure_remove_fixture_profile(self):
        runner = Path(__file__).with_name("verify.py")
        for code in (0, 7):
            with self.subTest(exit_code=code):
                child = (
                    "import json,os,pathlib,sys; "
                    "keys=['HOME','USERPROFILE','LOCALAPPDATA','APPDATA','XDG_DATA_HOME',"
                    "'XDG_CONFIG_HOME','XDG_CACHE_HOME','TMP','TEMP','TMPDIR']; "
                    "paths={k:os.environ[k] for k in keys}; "
                    "[(pathlib.Path(p)/'dendro-leftover').mkdir(exist_ok=True) for p in paths.values()]; "
                    "print(json.dumps(paths)); sys.exit(int(sys.argv[1]))"
                )
                result = subprocess.run([sys.executable, str(runner), "--", sys.executable,
                                         "-c", child, str(code)], capture_output=True, text=True)
                self.assertEqual(result.returncode, code, result.stderr)
                paths = json.loads(result.stdout.splitlines()[-1])
                self.assertNotEqual(paths["USERPROFILE"], os.environ.get("USERPROFILE"))
                self.assertNotEqual(paths["HOME"], str(Path.home()))
                scratch = Path(paths["HOME"]).parent
                for path in paths.values():
                    self.assertTrue(Path(path).is_relative_to(scratch))
                    self.assertFalse(Path(path).exists(), result.stderr)
                self.assertFalse(scratch.exists())


if __name__ == "__main__":
    unittest.main()
