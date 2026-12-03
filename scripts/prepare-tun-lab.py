"""Build a standalone Windows TUN verification kit without running its tests."""

import hashlib
import json
import re
import shutil
import subprocess
import tempfile
import zipfile
from pathlib import Path

from build import ROOT, environment


CASES = {
    "netpulse_core": (
        "wfp::tests::application_suffix_scopes_persistent_ipv4_rules",
        "wfp::tests::application_suffix_scopes_persistent_ipv6_rules",
        "wfp::tests::inbound_ipv4_policy_revokes_existing_udp_permission",
        "wfp::tests::inbound_ipv6_policy_revokes_existing_udp_permission",
    ),
    "wfp_persistence": (
        "ipv4_block_outlives_temporary_permission_and_can_be_removed",
        "ipv6_block_outlives_temporary_permission_and_can_be_removed",
    ),
    "protected_tun_lifecycle": (
        "strict_ipv4_only_tun_denies_ipv6_loopback_without_a_kill_switch_journal",
        "protected_service_keeps_the_block_during_replacement_and_after_stop",
    ),
}


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def build_test_binaries():
    env, _ = environment()
    env["CARGO_TARGET_DIR"] = str(ROOT / ".build/rust")
    cargo = shutil.which("cargo", path=env["PATH"])
    if cargo is None:
        raise RuntimeError("Cargo executable not found")
    command = [
        cargo, "test", "--locked", "-p", "netpulse-core", "--lib",
        "--test", "wfp_persistence", "--test", "protected_tun_lifecycle",
        "--no-run", "--message-format=json",
    ]
    result = subprocess.run(command, cwd=ROOT / "backend", env=env, encoding="utf-8",
                            stdout=subprocess.PIPE, check=True)
    binaries = {}
    for line in result.stdout.splitlines():
        event = json.loads(line)
        if event["reason"] != "compiler-artifact" or not event.get("executable"):
            continue
        name = event["target"]["name"]
        if name in CASES and event["profile"]["test"]:
            binaries[name] = Path(event["executable"])
    if binaries.keys() != CASES.keys():
        raise RuntimeError(f"Missing test executables: {CASES.keys() - binaries.keys()}")
    return binaries


def main():
    release = ROOT / "release"
    setup = release / "NetPulse-Setup.exe"
    payload = release / "NetPulse"
    marker = json.loads((release / "netpulse-qt-update-v1.json").read_bytes())
    verification = json.loads((release / "VERIFICATION.json").read_bytes())
    setup_hash = sha256(setup)
    version = marker["version"]
    if (not re.fullmatch(r"\d+\.\d+\.\d+", version)
            or marker["installer"] != setup.name or marker["sha256"] != setup_hash
            or verification["installer_sha256"] != setup_hash or verification["version"] != version
            or verification["result"] != "passed"):
        raise RuntimeError("The installer and verification report do not match")
    released_hashes = {name: checksum for checksum, name in (
        line.split("  ", 1) for line in (release / "checksums.sha256").read_text("ascii").splitlines()
    )}
    service_hash = sha256(payload / "NetPulseService.exe")
    if (released_hashes.get("NetPulse/NetPulseService.exe") != service_hash
            or released_hashes.get(setup.name) != setup_hash
            or released_hashes.get("VERIFICATION.json") != sha256(release / "VERIFICATION.json")):
        raise RuntimeError("Release asset checksums do not match")
    bundled_cores = {
        name: sha256(payload / "cores" / name) for name in ("sing-box.exe", "libcronet.dll", "xray.exe")
    }

    print("Compiling the native test executables without executing them", flush=True)
    binaries = build_test_binaries()
    files = {
        setup.name: setup,
        "LICENSE.txt": ROOT / "LICENSE.txt",
        "TUN-LAB.md": ROOT / "docs/TUN-LAB.md",
        "ru/TUN-LAB.md": ROOT / "docs/ru/TUN-LAB.md",
        "Run-NetPulseTunLab.ps1": ROOT / "scripts/run-tun-lab.ps1",
        **{f"bin/{target}.exe": executable for target, executable in binaries.items()},
    }
    inventory = ROOT / "licenses/backend-current.json"
    files[inventory.relative_to(ROOT).as_posix()] = inventory
    notices = (ROOT / "licenses/retained-backend").resolve()
    for dependency in json.loads(inventory.read_bytes()):
        relative = dependency["notices"]
        if relative is None:
            continue
        directory = (ROOT / relative.replace("\\", "/")).resolve()
        if not directory.is_relative_to(notices) or not directory.is_dir():
            raise RuntimeError(f"Missing dependency notices: {dependency['name']}")
        for path in directory.rglob("*"):
            if path.is_file():
                files[path.relative_to(ROOT).as_posix()] = path
    for runtime in sorted(payload.glob("*140*.dll")):
        files[f"bin/{runtime.name}"] = runtime
    manifest = {
        "schema": 1,
        "version": version,
        "files": {name: sha256(source) for name, source in files.items()},
        "installed_service_sha256": service_hash,
        "installed_core_sha256": bundled_cores,
        "cases": [
            {"binary": f"bin/{target}.exe", "name": name,
             "group": "tun" if target == "protected_tun_lifecycle" else "wfp"}
            for target, names in CASES.items() for name in names
        ],
    }

    output = ROOT / ".build/tun-lab"
    output.mkdir(parents=True, exist_ok=True)
    archive = output / f"NetPulse-TUN-Lab-{version}.zip"
    with tempfile.TemporaryDirectory(dir=output) as temp:
        pending = Path(temp) / archive.name
        with zipfile.ZipFile(pending, "w", zipfile.ZIP_DEFLATED, compresslevel=4, strict_timestamps=False) as bundle:
            for name, source in files.items():
                bundle.write(source, name)
            bundle.writestr("manifest.json", json.dumps(manifest, indent=2) + "\n")
        with zipfile.ZipFile(pending) as bundle:
            for name, expected in manifest["files"].items():
                with bundle.open(name) as stream:
                    if hashlib.file_digest(stream, "sha256").hexdigest() != expected:
                        raise RuntimeError(f"Archive entry failed verification: {name}")
        pending.replace(archive)
    archive.with_suffix(".zip.sha256").write_text(f"{sha256(archive)}  {archive.name}\n", "ascii")
    print(archive)


if __name__ == "__main__":
    main()
