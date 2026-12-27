#!/usr/bin/env python3
"""Manual Windows/WSL Docker integration gate; no model service is used."""

import argparse
import os
import re
import shutil
import subprocess
import sys
from pathlib import Path


class Blocked(Exception):
    pass


def prerequisite(command, description):
    try:
        result = subprocess.run(command, capture_output=True, timeout=30)
    except (OSError, subprocess.TimeoutExpired) as error:
        raise Blocked(f"{description}: {error}") from error
    if result.returncode:
        raise Blocked(f"{description}: exit {result.returncode}")
    return result.stdout


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--distro", required=True, help="existing WSL2 distribution")
    parser.add_argument("--image-id", required=True, help="locally installed sha256:<image-id>")
    parser.add_argument("--cargo", default="cargo", help="Cargo executable (default: PATH)")
    args = parser.parse_args()

    if os.name != "nt":
        raise Blocked("Windows is required")
    if not args.distro or args.distro.startswith("-") or any(ord(c) < 32 for c in args.distro):
        raise Blocked("invalid distribution name")
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", args.image_id):
        raise Blocked("--image-id must be sha256: followed by 64 lowercase hex digits")
    cargo = shutil.which(args.cargo)
    wsl = shutil.which("wsl.exe")
    if not cargo or not wsl:
        raise Blocked("Cargo and wsl.exe must be available")
    listing = prerequisite([wsl, "--list", "--verbose"], "WSL distribution list")
    text = listing.decode("utf-16-le", errors="replace").lstrip("\ufeff")
    row = re.compile(r"^\s*\*?\s*" + re.escape(args.distro) + r"\s+.+?\s+2\s*$", re.MULTILINE)
    if not row.search(text):
        raise Blocked("selected distribution was not found as WSL2")
    docker = [wsl, "--distribution", args.distro, "--exec", "/usr/bin/docker",
              "--host", "unix:///var/run/docker.sock"]
    prerequisite(docker + ["version", "--format", "{{.Server.Version}}"], "WSL Docker")
    prerequisite(docker + ["image", "inspect", args.image_id], "pinned image")
    prerequisite([cargo, "--version"], "Cargo toolchain")

    root = Path(__file__).resolve().parents[2]
    env = os.environ.copy()
    env.update(SKY_TEST_WSL_DISTRO=args.distro, SKY_TEST_WSL_IMAGE_ID=args.image_id,
               SKY_WSL_TEST_KEY="fixture-only", SKY_TELEMETRY="off")
    checks = [
        ("--bin", "sky-rs", "config::tests::wsl_setup_and_full_doctor_use_a_disposable_install"),
        ("--lib", None, "container_engine::capture_io::tests::wsl_binary_input_uses_the_oci_capture_path"),
    ]
    for target, name, test in checks:
        command = [cargo, "test", "--locked", "--offline", "--manifest-path",
                   str(root / "crates/sky/Cargo.toml"), "--features", "standalone-client", target]
        if name:
            command.append(name)
        command += [test, "--", "--ignored", "--exact", "--nocapture"]
        print(f"RUN {test}", flush=True)
        try:
            result = subprocess.run(command, cwd=root, env=env, capture_output=True,
                                    text=True, encoding="utf-8", errors="replace", timeout=900)
        except (OSError, subprocess.TimeoutExpired) as error:
            print(f"FAIL {test}: {error}", flush=True)
            return 1
        print(result.stdout, end="", flush=True)
        print(result.stderr, end="", file=sys.stderr, flush=True)
        if result.returncode and ("no matching package named" in result.stderr
                                  or "attempting to make an HTTP request, but --offline" in result.stderr
                                  or "failed to download" in result.stderr):
            raise Blocked("Cargo dependencies are unavailable offline")
        if result.returncode or not re.search(r"test result: ok\. 1 passed; 0 failed", result.stdout):
            print(f"FAIL {test}", flush=True)
            return 1
        print(f"PASS {test}", flush=True)
    print("PASS WSL Docker integration gate", flush=True)
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Blocked as error:
        print(f"BLOCKED {error}", file=sys.stderr, flush=True)
        sys.exit(2)
