#!/usr/bin/env python3
"""Run local checks with disposable fixture storage and one shared Cargo cache."""
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile


ROOT = Path(__file__).resolve().parent.parent
CHECKS = [
    [sys.executable, "scripts/test_verify.py"],
    ["cargo", "check", "--locked", "--workspace"],
    ["cargo", "test", "--locked", "--workspace"],
    ["cargo", "clippy", "--locked", "--workspace", "--", "-D", "warnings"],
    ["cargo", "fmt", "--check"],
]


def executable(name):
    path = shutil.which(name)
    # Resolve before replacing HOME, including /usr/local/bin symlinks to mise shims.
    mise = shutil.which("mise")
    if path and mise and not Path(name).is_absolute():
        resolved = subprocess.run([mise, "which", name], cwd=ROOT,
                                  capture_output=True, text=True)
        if resolved.returncode == 0:
            return resolved.stdout.strip()
    return path or name


def protect_windows_scratch(path):
    # Python 3.14's mkdir(mode=0o700) grants OWNER RIGHTS. The native policy
    # requires the actual user SID, SYSTEM and Administrators instead.
    script = """$ErrorActionPreference = 'Stop'
$user = [System.Security.Principal.WindowsIdentity]::GetCurrent().User
$acl = [System.Security.AccessControl.DirectorySecurity]::new()
$acl.SetOwner($user)
$acl.SetAccessRuleProtection($true, $false)
foreach ($sid in @($user.Value, 'S-1-5-18', 'S-1-5-32-544')) {
    $acl.AddAccessRule([System.Security.AccessControl.FileSystemAccessRule]::new(
        [System.Security.Principal.SecurityIdentifier]::new($sid),
        'FullControl', 'ContainerInherit,ObjectInherit', 'None', 'Allow'))
}
[System.IO.DirectoryInfo]::new($env:DENDRO_VERIFY_SCRATCH).SetAccessControl($acl)
"""
    powershell = Path(os.environ["SystemRoot"]) / "System32/WindowsPowerShell/v1.0/powershell.exe"
    subprocess.run([str(powershell), "-NoProfile", "-NonInteractive", "-Command", script],
                   env={**os.environ, "DENDRO_VERIFY_SCRATCH": str(path)}, check=True)


def main(args):
    # Keep toolchains and build output outside the disposable profile. Never
    # remove an existing home, target, or a fixture discovered by a name glob.
    home = Path.home()
    env = os.environ.copy()
    # Cargo can launch further mise shims after the profile override.
    if os.name == "nt":
        mise_data = Path(env.get("LOCALAPPDATA", home / "AppData/Local")) / "mise"
        mise_config = Path(env.get("APPDATA", home / "AppData/Roaming")) / "mise"
    else:
        mise_data = Path(env.get("XDG_DATA_HOME", home / ".local/share")) / "mise"
        mise_config = Path(env.get("XDG_CONFIG_HOME", home / ".config")) / "mise"
    env.setdefault("MISE_DATA_DIR", str(mise_data))
    env.setdefault("MISE_CONFIG_DIR", str(mise_config))
    env.setdefault("MISE_CACHE_DIR", str(Path(env.get("XDG_CACHE_HOME", home / ".cache")) / "mise"))
    for key, fallback in (("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")):
        env.setdefault(key, str(home / fallback))
    env.setdefault("CARGO_TARGET_DIR", str(home / ".cache/station-targets/dendro"))
    env.update(CARGO_INCREMENTAL="0", CARGO_PROFILE_DEV_DEBUG="0", CARGO_PROFILE_TEST_DEBUG="0")
    commands = [args[1:]] if args[:1] == ["--"] else CHECKS
    if args and (args[0] != "--" or len(args) == 1):
        raise SystemExit("usage: python scripts/verify.py [-- command args...]")
    commands = [[executable(command[0]), *command[1:]] for command in commands]
    # Allocate directly under the home: system temp and existing cache parents
    # can have broader ACLs that private-I/O admission must reject.
    # TemporaryDirectory removes only this newly allocated run's tree,
    # including fixtures left by failed tests and child-process crashes.
    with tempfile.TemporaryDirectory(prefix=".dendro-verify-", dir=home) as scratch:
        scratch = Path(scratch)
        if os.name == "nt":
            protect_windows_scratch(scratch)
        for folder in ("home", "tmp", "data", "config", "cache"):
            (scratch / folder).mkdir(mode=0o755 if os.name == "nt" else 0o700)
        env.update(HOME=str(scratch / "home"), USERPROFILE=str(scratch / "home"),
                   LOCALAPPDATA=str(scratch / "data"), APPDATA=str(scratch / "config"),
                   XDG_DATA_HOME=str(scratch / "data"), XDG_CONFIG_HOME=str(scratch / "config"),
                   XDG_CACHE_HOME=str(scratch / "cache"),
                   TMP=str(scratch / "tmp"), TEMP=str(scratch / "tmp"), TMPDIR=str(scratch / "tmp"))
        for command in commands:
            print("verify:", " ".join(command), flush=True)
            result = subprocess.run(command, cwd=ROOT, env=env)
            if result.returncode:
                return result.returncode
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
